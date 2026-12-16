use std::time::Duration;

use serde::Serialize;
use tauri::{Manager, ResourceId, Webview};
use tauri_plugin_updater::{Update, UpdaterExt};
use url::Url;

#[derive(Debug)]
enum ProxyRoute {
    Automatic,
    #[cfg(any(windows, target_os = "macos"))]
    Direct,
    #[cfg(any(windows, target_os = "macos"))]
    Proxy(Url),
}

#[cfg(all(test, any(windows, target_os = "macos")))]
mod transport_tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
        time::Instant,
    };

    fn download_fixture(through_proxy: bool) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let target = if through_proxy {
            "http://updater.invalid/update.bin".to_string()
        } else {
            format!("http://{address}/update.bin")
        };
        let expected = if through_proxy {
            format!("GET {target} HTTP/1.1\r\n")
        } else {
            "GET /update.bin HTTP/1.1\r\n".to_string()
        };
        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                        let mut request = [0; 2048];
                        let length = stream.read(&mut request).unwrap();
                        assert!(String::from_utf8_lossy(&request[..length]).starts_with(&expected));
                        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 14\r\nConnection: close\r\n\r\nupdate-fixture").unwrap();
                        return;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("download fixture failed: {error}"),
                }
            }
            panic!("download did not reach the selected route");
        });
        let body = tauri::async_runtime::block_on(async {
            // Ignore the test machine's settings; test both updater client modes.
            let mut client = reqwest::Client::builder().no_proxy();
            if through_proxy {
                client = client.proxy(reqwest::Proxy::all(format!("http://{address}")).unwrap());
            }
            client.timeout(Duration::from_secs(3)).build().unwrap()
                .get(target).send().await.unwrap()
                .error_for_status().unwrap().bytes().await.unwrap()
        });
        server.join().unwrap();
        assert_eq!(body.as_ref(), b"update-fixture");
    }

    #[test]
    fn downloads_direct_without_proxy() {
        download_fixture(false);
    }

    #[test]
    fn downloads_through_selected_proxy() {
        download_fixture(true);
    }
}

#[cfg(target_os = "macos")]
mod macos;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateMetadata {
    rid: ResourceId,
    current_version: String,
    version: String,
    body: Option<String>,
    raw_json: serde_json::Value,
}

#[tauri::command]
pub async fn check_app_update(webview: Webview) -> Result<Option<UpdateMetadata>, String> {
    let endpoint = webview
        .app_handle()
        .config()
        .plugins
        .0
        .get("updater")
        .and_then(|config| config.get("endpoints"))
        .and_then(|endpoints| endpoints.get(0))
        .and_then(|endpoint| endpoint.as_str())
        .ok_or_else(|| "未配置更新地址".to_string())?;
    let endpoint = Url::parse(endpoint).map_err(|_| "更新地址无效".to_string())?;
    let route = tauri::async_runtime::spawn_blocking(move || resolve_proxy(&endpoint))
        .await
        .map_err(|error| error.to_string())??;
    let mut builder = webview
        .updater_builder()
        .timeout(Duration::from_secs(15))
        .configure_client(|client| {
            client
                .connect_timeout(Duration::from_secs(15))
                .read_timeout(Duration::from_secs(60))
        });
    builder = match route {
        ProxyRoute::Automatic => builder,
        #[cfg(any(windows, target_os = "macos"))]
        ProxyRoute::Direct => builder.no_proxy(),
        #[cfg(any(windows, target_os = "macos"))]
        ProxyRoute::Proxy(proxy) => builder.proxy(proxy),
    };
    let update = builder
        .build()
        .map_err(|error| error.to_string())?
        .check()
        .await
        .map_err(|error| error.to_string())?;
    Ok(update.map(|update| {
        let current_version = update.current_version.clone();
        let version = update.version.clone();
        let body = update.body.clone();
        let raw_json = update.raw_json.clone();
        let rid = webview.resources_table().add(update);
        UpdateMetadata {
            rid,
            current_version,
            version,
            body,
            raw_json,
        }
    }))
}

// Re-read the current proxy before downloading: the user may enable it after checking.
// Update.download keeps the plugin's normal progress, signature verification and install APIs.
#[tauri::command]
pub async fn prepare_update_download(webview: Webview, rid: ResourceId) -> Result<(), String> {
    let original = webview
        .resources_table()
        .get::<Update>(rid)
        .map_err(|error| error.to_string())?;
    let mut update = (*original).clone();
    let target = update.download_url.clone();
    let route = tauri::async_runtime::spawn_blocking(move || resolve_proxy(&target))
        .await
        .map_err(|error| error.to_string())??;
    update.proxy = None;
    update.no_proxy = false;
    match route {
        ProxyRoute::Automatic => {}
        #[cfg(any(windows, target_os = "macos"))]
        ProxyRoute::Direct => update.no_proxy = true,
        #[cfg(any(windows, target_os = "macos"))]
        ProxyRoute::Proxy(proxy) => update.proxy = Some(proxy),
    }
    let mut resources = webview.resources_table();
    resources
        .get::<Update>(rid)
        .map_err(|error| error.to_string())?;
    resources.replace(rid, update);
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn resolve_proxy(_target: &Url) -> Result<ProxyRoute, String> {
    Ok(ProxyRoute::Automatic)
}

#[cfg(any(windows, target_os = "macos"))]
fn resolve_proxy(target: &Url) -> Result<ProxyRoute, String> {
    // Explicit environment settings retain reqwest's precedence and NO_PROXY handling.
    if ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .any(|name| std::env::var(name).is_ok_and(|value| !value.is_empty()))
    {
        return Ok(ProxyRoute::Automatic);
    }
    if let Some(host) = target.host_str() {
        let bypass = std::env::var("NO_PROXY")
            .or_else(|_| std::env::var("no_proxy"))
            .unwrap_or_default();
        if bypass.split(',').any(|entry| {
            let entry = entry.trim().trim_start_matches('.').to_ascii_lowercase();
            !entry.is_empty()
                && (entry == "*"
                    || host.eq_ignore_ascii_case(&entry)
                    || host.to_ascii_lowercase().ends_with(&format!(".{entry}")))
        }) {
            return Ok(ProxyRoute::Direct);
        }
    }
    #[cfg(windows)]
    {
        windows::resolve_pac(target)
    }
    #[cfg(target_os = "macos")]
    {
        macos::resolve(target)
    }
}

#[cfg(windows)]
mod windows {
    use super::{ProxyRoute, Url};
    use std::{ffi::c_void, ptr};
    use windows_sys::Win32::{
        Foundation::GlobalFree,
        Networking::WinHttp::{
            WinHttpCloseHandle, WinHttpGetIEProxyConfigForCurrentUser, WinHttpGetProxyForUrl,
            WinHttpOpen, WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_NO_PROXY,
            WINHTTP_AUTOPROXY_CONFIG_URL, WINHTTP_AUTOPROXY_OPTIONS,
            WINHTTP_CURRENT_USER_IE_PROXY_CONFIG, WINHTTP_PROXY_INFO,
        },
    };

    struct ProxyConfig(WINHTTP_CURRENT_USER_IE_PROXY_CONFIG);
    impl Drop for ProxyConfig {
        fn drop(&mut self) {
            unsafe {
                for value in [
                    self.0.lpszAutoConfigUrl,
                    self.0.lpszProxy,
                    self.0.lpszProxyBypass,
                ] {
                    if !value.is_null() {
                        GlobalFree(value.cast());
                    }
                }
            }
        }
    }
    struct ProxyInfo(WINHTTP_PROXY_INFO);
    impl Drop for ProxyInfo {
        fn drop(&mut self) {
            unsafe {
                for value in [self.0.lpszProxy, self.0.lpszProxyBypass] {
                    if !value.is_null() {
                        GlobalFree(value.cast());
                    }
                }
            }
        }
    }
    struct Session(*mut c_void);
    impl Drop for Session {
        fn drop(&mut self) {
            unsafe { WinHttpCloseHandle(self.0); }
        }
    }

    // WinHTTP, rather than a JS evaluator, executes the user's enabled PAC script.
    pub(super) fn resolve_pac(target: &Url) -> Result<ProxyRoute, String> {
        let mut config = ProxyConfig(WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default());
        if unsafe { WinHttpGetIEProxyConfigForCurrentUser(&mut config.0) } == 0 {
            return Ok(ProxyRoute::Automatic);
        }
        resolve_config(target, &config.0)
    }

    fn resolve_config(
        target: &Url,
        config: &WINHTTP_CURRENT_USER_IE_PROXY_CONFIG,
    ) -> Result<ProxyRoute, String> {
        // WinHTTP returns only enabled settings, so a stored but disabled proxy
        // must not prevent direct downloads after the user turns the proxy off.
        let fallback = if config.lpszProxy.is_null() || unsafe { *config.lpszProxy == 0 } {
            ProxyRoute::Direct
        } else {
            ProxyRoute::Automatic
        };
        if config.lpszAutoConfigUrl.is_null() {
            return Ok(fallback);
        }
        // Copy the PAC URL before freeing the WinHTTP configuration.
        let pac_url = unsafe {
            let mut length = 0;
            while *config.lpszAutoConfigUrl.add(length) != 0 {
                length += 1;
            }
            std::slice::from_raw_parts(config.lpszAutoConfigUrl, length + 1).to_vec()
        };
        if pac_url.len() == 1 {
            return Ok(fallback);
        }
        match resolve_pac_url(target, &pac_url) {
            Ok(route) => Ok(route),
            Err(error) => {
                // A stopped local PAC server must not disable otherwise working
                // downloads. Keep an enabled manual proxy, or try direct access.
                eprintln!("{error}；尝试使用系统手动代理或直连");
                Ok(fallback)
            }
        }
    }

    fn resolve_pac_url(target: &Url, pac_url: &[u16]) -> Result<ProxyRoute, String> {
        let agent: Vec<u16> = "NPM Launcher Updater\0".encode_utf16().collect();
        let handle = unsafe {
            WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_NO_PROXY, ptr::null(), ptr::null(), 0)
        };
        if handle.is_null() {
            return Err("无法初始化更新代理".to_string());
        }
        let session = Session(handle);
        unsafe { WinHttpSetTimeouts(session.0, 5_000, 5_000, 5_000, 5_000); }
        let target: Vec<u16> = target.as_str().encode_utf16().chain(Some(0)).collect();
        let mut options = WINHTTP_AUTOPROXY_OPTIONS {
            dwFlags: WINHTTP_AUTOPROXY_CONFIG_URL,
            lpszAutoConfigUrl: pac_url.as_ptr(),
            // Do not send Windows account credentials automatically.
            fAutoLogonIfChallenged: 0,
            ..Default::default()
        };
        let mut info = ProxyInfo(WINHTTP_PROXY_INFO::default());
        if unsafe { WinHttpGetProxyForUrl(session.0, target.as_ptr(), &mut options, &mut info.0) } == 0 {
            return Err(format!("读取自动代理规则失败，请检查代理软件：{}", std::io::Error::last_os_error()));
        }
        if info.0.dwAccessType == WINHTTP_ACCESS_TYPE_NO_PROXY {
            return Ok(ProxyRoute::Direct);
        }
        if info.0.lpszProxy.is_null() {
            return Err("自动代理未返回可用地址".to_string());
        }
        // WinHTTP owns a NUL-terminated UTF-16 string until ProxyInfo is dropped.
        let proxy = unsafe {
            let mut length = 0;
            while *info.0.lpszProxy.add(length) != 0 {
                length += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(info.0.lpszProxy, length))
        };
        parse_proxy(&proxy)
    }

    fn parse_proxy(value: &str) -> Result<ProxyRoute, String> {
        let entries: Vec<_> = value
            .split(';')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .collect();
        let value = entries
            .iter()
            .find_map(|entry| entry.strip_prefix("https="))
            .or_else(|| entries.iter().find_map(|entry| entry.strip_prefix("http=")))
            .or_else(|| entries.first().copied())
            .unwrap_or_default();
        if value.eq_ignore_ascii_case("DIRECT") {
            return Ok(ProxyRoute::Direct);
        }
        let (scheme, address) = match value.split_once(' ') {
            Some(("PROXY", address)) => ("http", address),
            Some(("HTTPS", address)) => ("https", address),
            Some(("SOCKS5", address)) => ("socks5h", address),
            Some(("SOCKS", address)) => ("socks4a", address),
            _ => ("http", value),
        };
        let value = if address.contains("://") {
            address.to_string()
        } else {
            format!("{scheme}://{address}")
        };
        let proxy = Url::parse(&value).map_err(|_| "自动代理返回了无效地址".to_string())?;
        if !matches!(
            proxy.scheme(),
            "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
        ) || proxy.host_str().is_none() {
            return Err("自动代理返回了不支持的协议".to_string());
        }
        Ok(ProxyRoute::Proxy(proxy))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn disabled_proxy_uses_direct_and_enabled_manual_proxy_is_preserved() {
            let target = Url::parse("https://github.com/update").unwrap();
            let mut config = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
            assert!(matches!(resolve_config(&target, &config).unwrap(), ProxyRoute::Direct));

            let mut manual: Vec<u16> = "127.0.0.1:7890\0".encode_utf16().collect();
            config.lpszProxy = manual.as_mut_ptr();
            assert!(matches!(resolve_config(&target, &config).unwrap(), ProxyRoute::Automatic));

            config.lpszProxy = ptr::null_mut();
            assert!(matches!(resolve_config(&target, &config).unwrap(), ProxyRoute::Direct));
        }

        #[test]
        fn unavailable_pac_falls_back_to_direct_or_enabled_manual_proxy() {
            // Use an unused local TCP port without changing system settings or
            // relying on the internet.
            use std::net::TcpListener;
            let target = Url::parse("https://github.com/update").unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            drop(listener);
            let mut pac_url: Vec<u16> = format!("http://{address}/stopped.pac")
                .encode_utf16().chain(Some(0)).collect();
            let mut config = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG {
                lpszAutoConfigUrl: pac_url.as_mut_ptr(),
                ..Default::default()
            };
            assert!(matches!(resolve_config(&target, &config).unwrap(), ProxyRoute::Direct));
            let mut manual: Vec<u16> = "127.0.0.1:7890\0".encode_utf16().collect();
            config.lpszProxy = manual.as_mut_ptr();
            assert!(matches!(resolve_config(&target, &config).unwrap(), ProxyRoute::Automatic));
        }

        #[test]
        fn executes_pac_rules_for_update_and_direct_hosts() {
            use std::{io::{Read, Write}, net::TcpListener, sync::{Arc, atomic::{AtomicBool, Ordering}}, thread, time::{Duration, Instant}};
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let server_stop = stop.clone();
            let server = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(12);
                while !server_stop.load(Ordering::Relaxed) && Instant::now() < deadline {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                            let mut request = [0; 2048];
                            let _ = stream.read(&mut request);
                            let pac = r#"function FindProxyForURL(url, host) { if (host === "github.com" || host === "release-assets.githubusercontent.com") return "PROXY 127.0.0.1:7890"; return "DIRECT"; }"#;
                            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/x-ns-proxy-autoconfig\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", pac.len(), pac);
                            let _ = stream.write_all(response.as_bytes());
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
                        Err(_) => break,
                    }
                }
            });
            let pac_url: Vec<u16> = format!("http://{address}/proxy.pac").encode_utf16().chain(Some(0)).collect();
            let results: Vec<_> = ["https://github.com/update", "https://release-assets.githubusercontent.com/package", "https://example.com/"]
                .iter().map(|target| resolve_pac_url(&Url::parse(target).unwrap(), &pac_url)).collect();
            stop.store(true, Ordering::Relaxed);
            server.join().unwrap();
            for result in &results[..2] {
                let Ok(ProxyRoute::Proxy(proxy)) = result else { panic!("PAC did not select a proxy: {:?}", result.as_ref().err()) };
                assert_eq!(proxy.as_str(), "http://127.0.0.1:7890/");
            }
            assert!(matches!(results[2], Ok(ProxyRoute::Direct)));
        }

        #[test]
        fn parses_http_and_socks_proxies() {
            for (input, expected) in [
                ("127.0.0.1:7890", "http://127.0.0.1:7890/"),
                ("PROXY 127.0.0.1:7890; DIRECT", "http://127.0.0.1:7890/"),
                ("http=127.0.0.1:8080;https=127.0.0.1:7890", "http://127.0.0.1:7890/"),
                ("socks5h://127.0.0.1:1080", "socks5h://127.0.0.1:1080"),
                ("SOCKS5 127.0.0.1:1080", "socks5h://127.0.0.1:1080"),
            ] {
                let ProxyRoute::Proxy(proxy) = parse_proxy(input).unwrap() else { panic!("expected proxy") };
                assert_eq!(proxy.as_str(), expected);
            }
            assert!(matches!(parse_proxy("DIRECT").unwrap(), ProxyRoute::Direct));
            assert!(parse_proxy("file:///tmp/proxy").is_err());
            assert!(parse_proxy("").is_err());
        }
    }
}
