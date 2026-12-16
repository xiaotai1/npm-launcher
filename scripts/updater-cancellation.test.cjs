const assert = require('node:assert/strict')
const fs = require('node:fs')
const test = require('node:test')
const vm = require('node:vm')
const ts = require('typescript')
const { computed, ref } = require('vue')

const source = fs.readFileSync('src/renderer/src/app/useAppUpdater.ts', 'utf8')

function createUpdater({ download, install, close, relaunch, prepare } = {}) {
  const calls = []
  let resolveDownload
  let rejectDownload
  const update = {
    currentVersion: '1.0.19', version: '1.0.20', body: '修复问题',
    download: download || (async () => {
      calls.push('download')
      await new Promise((resolve, reject) => { resolveDownload = resolve; rejectDownload = reject })
    }),
    install: install || (async () => { calls.push('install') }),
    close: close || (async () => { calls.push('close') }),
  }
  const modules = {
    '@tauri-apps/api/app': { getVersion: async () => '1.0.19' },
    '@tauri-apps/plugin-process': { relaunch: relaunch || (async () => { calls.push('relaunch') }) },
    './updateTransport': {
      checkAppUpdate: async () => update,
      prepareUpdateDownload: prepare || (async () => {}),
    },
    vue: { computed, ref },
    './updateHelpers': {
      calculateDownloadProgress: (downloaded, total) => total ? Math.min(100, Math.max(0, Math.floor(downloaded / total * 100))) : null,
      getUpdaterErrorMessage: error => error instanceof Error ? error.message : String(error),
    },
  }
  const compiled = ts.transpileModule(source.replace('import.meta.env.DEV', 'false'), {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  }).outputText
  const module = { exports: {} }
  vm.runInNewContext(compiled, {
    module, exports: module.exports, require: name => modules[name] ?? (() => { throw new Error(`Unexpected import: ${name}`) })(),
  })
  return {
    updater: module.exports.useAppUpdater(), update, calls,
    resolveDownload: () => resolveDownload(),
    rejectDownload: error => rejectDownload(error),
  }
}

async function beginDownload(fixture) {
  const result = await Promise.race([fixture.updater.checkForUpdates(), new Promise((_, reject) => setTimeout(() => reject(new Error('update check timed out')), 1000))])
  assert.equal(result, 'available')
  const operation = fixture.updater.installUpdate()
  await new Promise(resolve => setImmediate(resolve))
  return { operation }
}

test('Closing during download restores the old version and skips installation', async () => {
  const fixture = createUpdater()
  const { operation } = await beginDownload(fixture)

  assert.equal(fixture.updater.status.value, 'downloading')
  fixture.updater.closeDialog()
  assert.equal(fixture.updater.dialogVisible.value, false)
  fixture.resolveDownload()
  await operation

  assert.deepEqual(fixture.calls, ['download', 'close'])
  assert.equal(fixture.updater.status.value, 'idle')
  assert.equal(fixture.updater.updateAvailable.value, false)
  assert.equal(fixture.updater.downloadedBytes.value, 0)
})

test('A cancelled network failure is quiet and releases the update', async () => {
  const fixture = createUpdater()
  const { operation } = await beginDownload(fixture)
  fixture.updater.closeDialog()
  fixture.rejectDownload(new Error('request cancelled'))
  await operation

  assert.deepEqual(fixture.calls, ['download', 'close'])
  assert.equal(fixture.updater.status.value, 'idle')
  assert.equal(fixture.updater.errorMessage.value, '')
})

test('Installation starts only after a completed download', async () => {
  const fixture = createUpdater()
  const { operation } = await beginDownload(fixture)
  fixture.resolveDownload()
  await operation

  assert.deepEqual(fixture.calls, ['download', 'install', 'relaunch'])
  assert.equal(fixture.updater.status.value, 'installing')
})

test('The close action cannot cancel an installation already in progress', async () => {
  const fixture = createUpdater({ download: async () => {}, install: async () => new Promise(() => {}) })
  assert.equal(await fixture.updater.checkForUpdates(), 'available')
  const operation = fixture.updater.installUpdate()
  await new Promise(resolve => setImmediate(resolve))
  assert.equal(fixture.updater.status.value, 'installing')

  fixture.updater.closeDialog()
  assert.equal(fixture.updater.dialogVisible.value, true)
  assert.equal(fixture.updater.status.value, 'installing')
  void operation
})

test('Proxy preparation failure never starts the download or installation', async () => {
  const fixture = createUpdater({ prepare: async () => { throw new Error('PAC unavailable') } })
  await fixture.updater.checkForUpdates()
  await assert.rejects(fixture.updater.installUpdate(), /PAC unavailable/)
  assert.deepEqual(fixture.calls, [])
  assert.equal(fixture.updater.status.value, 'error')
})

test('Cancellation while resolving the proxy never starts the download', async () => {
  let completePreparation
  const fixture = createUpdater({ prepare: () => new Promise(resolve => { completePreparation = resolve }) })
  await fixture.updater.checkForUpdates()
  const operation = fixture.updater.installUpdate()
  fixture.updater.closeDialog()
  completePreparation()
  await operation
  assert.deepEqual(fixture.calls, ['close'])
  assert.equal(fixture.updater.status.value, 'idle')
})
