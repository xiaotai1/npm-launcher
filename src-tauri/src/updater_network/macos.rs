//! Resolve macOS proxy settings with CFNetwork, including PAC and bypass rules.
//! This module only selects a route; signed downloads and installation stay in
//! tauri-plugin-updater. Native objects and the PAC run loop stay on one worker.

use super::{ProxyRoute, Url};
use std::{ffi::{c_char, c_void}, ptr, time::{Duration, Instant}};

type Cf = *const c_void;
const UTF8: u32 = 0x0800_0100;

#[repr(C)]
struct StreamContext {
    version: isize,
    info: *mut c_void,
    retain: Option<unsafe extern "C" fn(*mut c_void) -> *mut c_void>,
    release: Option<unsafe extern "C" fn(*mut c_void)>,
    copy_description: Option<unsafe extern "C" fn(*mut c_void) -> Cf>,
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(value: Cf);
    fn CFEqual(left: Cf, right: Cf) -> u8;
    fn CFGetTypeID(value: Cf) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
    #[cfg(test)]
    fn CFStringCreateWithBytes(allocator: Cf, bytes: *const u8, length: isize, encoding: u32, external: u8) -> Cf;
    fn CFStringGetLength(value: Cf) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(value: Cf, buffer: *mut c_char, size: isize, encoding: u32) -> u8;
    fn CFURLCreateWithBytes(allocator: Cf, bytes: *const u8, length: isize, encoding: u32, base: Cf) -> Cf;
    fn CFDictionaryGetValue(dictionary: Cf, key: Cf) -> Cf;
    fn CFNumberGetValue(number: Cf, kind: isize, value: *mut c_void) -> u8;
    fn CFArrayGetCount(array: Cf) -> isize;
    fn CFArrayGetValueAtIndex(array: Cf, index: isize) -> Cf;
    fn CFRunLoopGetCurrent() -> Cf;
    fn CFRunLoopAddSource(run_loop: Cf, source: Cf, mode: Cf);
    fn CFRunLoopRunInMode(mode: Cf, seconds: f64, return_after_source: u8) -> i32;
    fn CFRunLoopSourceInvalidate(source: Cf);
    static kCFRunLoopDefaultMode: Cf;
}

#[link(name = "CFNetwork", kind = "framework")]
extern "C" {
    fn CFNetworkCopySystemProxySettings() -> Cf;
    fn CFNetworkCopyProxiesForURL(target: Cf, settings: Cf) -> Cf;
    fn CFNetworkExecuteProxyAutoConfigurationURL(pac: Cf, target: Cf, callback: unsafe extern "C" fn(*mut c_void, Cf, Cf), context: *mut StreamContext) -> Cf;
    fn CFNetworkExecuteProxyAutoConfigurationScript(script: Cf, target: Cf, callback: unsafe extern "C" fn(*mut c_void, Cf, Cf), context: *mut StreamContext) -> Cf;
    static kCFProxyTypeKey: Cf;
    static kCFProxyTypeNone: Cf;
    static kCFProxyTypeHTTP: Cf;
    static kCFProxyTypeHTTPS: Cf;
    static kCFProxyTypeSOCKS: Cf;
    static kCFProxyTypeAutoConfigurationURL: Cf;
    static kCFProxyTypeAutoConfigurationJavaScript: Cf;
    static kCFProxyAutoConfigurationURLKey: Cf;
    static kCFProxyAutoConfigurationJavaScriptKey: Cf;
    static kCFProxyHostNameKey: Cf;
    static kCFProxyPortNumberKey: Cf;
    static kCFProxyUsernameKey: Cf;
    static kCFProxyPasswordKey: Cf;
}

// Only wrap values returned by Create/Copy; borrowed dictionary entries never
// enter this wrapper. Every owning reference is released on the same thread.
struct OwnedCf(Cf);
impl OwnedCf {
    fn new(value: Cf) -> Result<Self, String> {
        if value.is_null() {
            Err("无法读取 macOS 更新代理设置".to_string())
        } else {
            Ok(Self(value))
        }
    }
}
impl Drop for OwnedCf {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0); }
    }
}
struct PacSource(OwnedCf);
impl Drop for PacSource {
    fn drop(&mut self) {
        // Invalidate before releasing the callback context, including on timeout.
        unsafe { CFRunLoopSourceInvalidate(self.0.0); }
    }
}

#[cfg(test)]
fn cf_string(value: &str) -> Result<OwnedCf, String> {
    OwnedCf::new(unsafe { CFStringCreateWithBytes(ptr::null(), value.as_ptr(), value.len() as isize, UTF8, 0) })
}
fn cf_url(value: &str) -> Result<OwnedCf, String> {
    OwnedCf::new(unsafe { CFURLCreateWithBytes(ptr::null(), value.as_ptr(), value.len() as isize, UTF8, ptr::null()) })
}
unsafe fn is_type(value: Cf, expected: usize) -> bool {
    !value.is_null() && CFGetTypeID(value) == expected
}
unsafe fn string_value(value: Cf) -> Option<String> {
    if !is_type(value, CFStringGetTypeID()) { return None; }
    let size = CFStringGetMaximumSizeForEncoding(CFStringGetLength(value), UTF8).checked_add(1)?;
    if size <= 0 { return None; }
    let mut bytes = vec![0u8; size as usize];
    if CFStringGetCString(value, bytes.as_mut_ptr().cast(), size, UTF8) == 0 { return None; }
    let length = bytes.iter().position(|byte| *byte == 0)?;
    String::from_utf8(bytes[..length].to_vec()).ok()
}
unsafe fn number_value(value: Cf) -> Option<i32> {
    if !is_type(value, CFNumberGetTypeID()) { return None; }
    let mut number = 0i32;
    // kCFNumberSInt32Type = 3.
    (CFNumberGetValue(value, 3, (&mut number as *mut i32).cast()) != 0).then_some(number)
}

pub(super) fn resolve(target: &Url) -> Result<ProxyRoute, String> {
    let settings = match OwnedCf::new(unsafe { CFNetworkCopySystemProxySettings() }) {
        Ok(settings) => settings,
        Err(_) => return Ok(ProxyRoute::Automatic),
    };
    let target = cf_url(target.as_str())?;
    unsafe { resolve_settings(target.0, settings.0) }
}

unsafe fn resolve_settings(target: Cf, settings: Cf) -> Result<ProxyRoute, String> {
    let proxies = OwnedCf::new(CFNetworkCopyProxiesForURL(target, settings))?;
    select_route(proxies.0, target, true)
}

unsafe fn select_route(proxies: Cf, target: Cf, allow_pac: bool) -> Result<ProxyRoute, String> {
    if !is_type(proxies, CFArrayGetTypeID()) { return Err("macOS 代理列表无效".to_string()); }
    for index in 0..CFArrayGetCount(proxies) {
        let proxy = CFArrayGetValueAtIndex(proxies, index);
        if !is_type(proxy, CFDictionaryGetTypeID()) { continue; }
        let kind = CFDictionaryGetValue(proxy, kCFProxyTypeKey);
        if kind.is_null() { continue; }
        if CFEqual(kind, kCFProxyTypeNone) != 0 { return Ok(ProxyRoute::Direct); }
        if allow_pac && (CFEqual(kind, kCFProxyTypeAutoConfigurationURL) != 0 || CFEqual(kind, kCFProxyTypeAutoConfigurationJavaScript) != 0) {
            let script = CFEqual(kind, kCFProxyTypeAutoConfigurationJavaScript) != 0;
            let key = if script { kCFProxyAutoConfigurationJavaScriptKey } else { kCFProxyAutoConfigurationURLKey };
            let config = CFDictionaryGetValue(proxy, key);
            if config.is_null() { continue; }
            match execute_pac(config, target, script) {
                Ok(route) => return Ok(route),
                Err(error) => eprintln!("{error}；尝试下一个代理或直连"),
            }
            continue;
        }
        let scheme = if CFEqual(kind, kCFProxyTypeHTTP) != 0 || CFEqual(kind, kCFProxyTypeHTTPS) != 0 {
            // The system's HTTPS proxy is an HTTP CONNECT tunnel.
            "http"
        } else if CFEqual(kind, kCFProxyTypeSOCKS) != 0 {
            "socks5h"
        } else { continue; };
        let host = string_value(CFDictionaryGetValue(proxy, kCFProxyHostNameKey)).ok_or("macOS 代理地址无效")?;
        let port = number_value(CFDictionaryGetValue(proxy, kCFProxyPortNumberKey))
            .and_then(|port| u16::try_from(port).ok()).filter(|port| *port != 0).ok_or("macOS 代理端口无效")?;
        let mut url = Url::parse(&format!("{scheme}://localhost")).map_err(|error| error.to_string())?;
        if let Ok(address) = host.parse::<std::net::IpAddr>() {
            url.set_ip_host(address).map_err(|_| "macOS 代理地址无效")?;
        } else {
            url.set_host(Some(&host)).map_err(|error| error.to_string())?;
        }
        url.set_port(Some(port)).map_err(|_| "macOS 代理端口无效")?;
        if let Some(username) = string_value(CFDictionaryGetValue(proxy, kCFProxyUsernameKey)) {
            url.set_username(&username).map_err(|_| "macOS 代理用户名无效")?;
        }
        if let Some(password) = string_value(CFDictionaryGetValue(proxy, kCFProxyPasswordKey)) {
            url.set_password(Some(&password)).map_err(|_| "macOS 代理密码无效")?;
        }
        return Ok(ProxyRoute::Proxy(url));
    }
    // Includes disabled proxies and an unavailable PAC left by a stopped app.
    Ok(ProxyRoute::Direct)
}

unsafe extern "C" fn pac_completed(info: *mut c_void, proxies: Cf, error: Cf) {
    let result = &mut *(info as *mut Option<Result<ProxyRoute, String>>);
    *result = Some(if !error.is_null() || proxies.is_null() {
        Err("macOS 自动代理解析失败".to_string())
    } else {
        // CFNetwork guarantees the callback contains final proxy entries.
        select_route(proxies, ptr::null(), false)
    });
}

unsafe fn execute_pac(config: Cf, target: Cf, script: bool) -> Result<ProxyRoute, String> {
    let mut result: Box<Option<Result<ProxyRoute, String>>> = Box::new(None);
    let mut context = StreamContext {
        version: 0, info: (&mut *result as *mut Option<Result<ProxyRoute, String>>).cast(),
        retain: None, release: None, copy_description: None,
    };
    let source = PacSource(OwnedCf::new(if script {
        CFNetworkExecuteProxyAutoConfigurationScript(config, target, pac_completed, &mut context)
    } else {
        CFNetworkExecuteProxyAutoConfigurationURL(config, target, pac_completed, &mut context)
    })?);
    CFRunLoopAddSource(CFRunLoopGetCurrent(), source.0.0, kCFRunLoopDefaultMode);
    let deadline = Instant::now() + Duration::from_secs(5);
    while result.is_none() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() { break; }
        let exit = CFRunLoopRunInMode(kCFRunLoopDefaultMode, remaining.as_secs_f64(), 1);
        // Finished/stopped: do not spin if the run loop cannot service the PAC.
        if exit == 1 || exit == 2 { break; }
    }
    drop(source);
    result.take().unwrap_or_else(|| Err("macOS 自动代理解析超时".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFDictionaryCreate(allocator: Cf, keys: *const Cf, values: *const Cf, count: isize, key_callbacks: Cf, value_callbacks: Cf) -> Cf;
        fn CFNumberCreate(allocator: Cf, kind: isize, value: *const c_void) -> Cf;
        fn CFArrayCreate(allocator: Cf, values: *const Cf, count: isize, callbacks: Cf) -> Cf;
        // Opaque callback tables: only their addresses are passed to CF.
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        static kCFTypeArrayCallBacks: c_void;
    }

    // CFType callbacks retain values and compare string keys by value, as the
    // real system settings do. These dictionaries never change system settings.
    unsafe fn dictionary(entries: &[(Cf, Cf)]) -> OwnedCf {
        let keys: Vec<_> = entries.iter().map(|entry| entry.0).collect();
        let values: Vec<_> = entries.iter().map(|entry| entry.1).collect();
        OwnedCf::new(CFDictionaryCreate(ptr::null(), keys.as_ptr(), values.as_ptr(), keys.len() as isize, ptr::addr_of!(kCFTypeDictionaryKeyCallBacks), ptr::addr_of!(kCFTypeDictionaryValueCallBacks))).unwrap()
    }
    unsafe fn number(value: i32) -> OwnedCf {
        OwnedCf::new(CFNumberCreate(ptr::null(), 3, (&value as *const i32).cast())).unwrap()
    }

    #[test]
    fn no_proxy_and_disabled_proxy_use_direct() {
        unsafe {
            let target = cf_url("https://github.com/update").unwrap();
            let settings = dictionary(&[]);
            assert!(matches!(resolve_settings(target.0, settings.0).unwrap(), ProxyRoute::Direct));
            let enabled = cf_string("HTTPSEnable").unwrap();
            let host_key = cf_string("HTTPSProxy").unwrap();
            let host = cf_string("127.0.0.1").unwrap();
            let off = number(0);
            let settings = dictionary(&[(enabled.0, off.0), (host_key.0, host.0)]);
            assert!(matches!(resolve_settings(target.0, settings.0).unwrap(), ProxyRoute::Direct));
        }
    }

    #[test]
    fn system_https_and_socks_proxies_are_selected() {
        unsafe {
            let target = cf_url("https://github.com/update").unwrap();
            let on = number(1);
            let host = cf_string("127.0.0.1").unwrap();
            let port = number(7890);
            for (enabled, address, port_key, scheme) in [("HTTPSEnable", "HTTPSProxy", "HTTPSPort", "http"), ("SOCKSEnable", "SOCKSProxy", "SOCKSPort", "socks5h")] {
                let enabled = cf_string(enabled).unwrap();
                let address = cf_string(address).unwrap();
                let port_key = cf_string(port_key).unwrap();
                let settings = dictionary(&[(enabled.0, on.0), (address.0, host.0), (port_key.0, port.0)]);
                let ProxyRoute::Proxy(proxy) = resolve_settings(target.0, settings.0).unwrap() else { panic!("expected proxy") };
                assert_eq!(proxy.scheme(), scheme);
                assert_eq!(proxy.host_str(), Some("127.0.0.1"));
                assert_eq!(proxy.port(), Some(7890));
            }
        }
    }

    #[test]
    fn system_bypass_rule_uses_direct_even_with_proxy_enabled() {
        unsafe {
            let target = cf_url("https://github.com/update").unwrap();
            let on = number(1);
            let enabled = cf_string("HTTPSEnable").unwrap();
            let host_key = cf_string("HTTPSProxy").unwrap();
            let port_key = cf_string("HTTPSPort").unwrap();
            let host = cf_string("127.0.0.1").unwrap();
            let port = number(7890);
            let exceptions_key = cf_string("ExceptionsList").unwrap();
            let exception = cf_string("github.com").unwrap();
            let exceptions = OwnedCf::new(CFArrayCreate(ptr::null(), &exception.0, 1, ptr::addr_of!(kCFTypeArrayCallBacks))).unwrap();
            let settings = dictionary(&[(enabled.0, on.0), (host_key.0, host.0), (port_key.0, port.0), (exceptions_key.0, exceptions.0)]);
            assert!(matches!(resolve_settings(target.0, settings.0).unwrap(), ProxyRoute::Direct));
        }
    }

    #[test]
    fn unavailable_pac_url_falls_back_to_direct() {
        unsafe {
            let target = cf_url("https://github.com/update").unwrap();
            let enabled_key = cf_string("ProxyAutoConfigEnable").unwrap();
            let on = number(1);
            let url_key = cf_string("ProxyAutoConfigURLString").unwrap();
            let missing_url = cf_string("file:///nonexistent/npm-launcher-update.pac").unwrap();
            let settings = dictionary(&[(enabled_key.0, on.0), (url_key.0, missing_url.0)]);
            assert!(matches!(resolve_settings(target.0, settings.0).unwrap(), ProxyRoute::Direct));
        }
    }

    #[test]
    fn pac_rules_select_proxy_or_direct() {
        let script = cf_string(r#"function FindProxyForURL(url, host) { if (host === "github.com") return "PROXY 127.0.0.1:7890"; return "DIRECT"; }"#).unwrap();
        unsafe {
            let github = cf_url("https://github.com/update").unwrap();
            let ProxyRoute::Proxy(proxy) = execute_pac(script.0, github.0, true).unwrap() else { panic!("expected PAC proxy") };
            assert_eq!(proxy.as_str(), "http://127.0.0.1:7890/");
            let direct = cf_url("https://example.com/update").unwrap();
            assert!(matches!(execute_pac(script.0, direct.0, true).unwrap(), ProxyRoute::Direct));
        }
    }
}
