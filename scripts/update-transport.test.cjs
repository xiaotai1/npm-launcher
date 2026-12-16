const assert = require('node:assert/strict')
const fs = require('node:fs')
const test = require('node:test')
const vm = require('node:vm')
const ts = require('typescript')

function transport(metadata) {
  const calls = []
  const source = fs.readFileSync('src/renderer/src/app/updateTransport.ts', 'utf8')
  const module = { exports: {} }
  const imports = {
    '@tauri-apps/api/core': { invoke: async (command, args) => { calls.push([command, args]); return command === 'check_app_update' ? metadata : undefined } },
    '@tauri-apps/plugin-updater': { Update: class { constructor(data) { Object.assign(this, data) } } },
  }
  const code = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS } }).outputText
  vm.runInNewContext(code, { module, exports: module.exports, require: name => imports[name] })
  return { ...module.exports, calls }
}

test('Native check creates the same plugin Update resource used for signed downloads', async () => {
  const api = transport({ rid: 42, currentVersion: '1.0.20', version: '1.0.21', body: 'notes', rawJson: {} })
  const update = await api.checkAppUpdate()
  assert.equal(update.rid, 42)
  assert.equal(update.version, '1.0.21')
  await api.prepareUpdateDownload(update)
  assert.equal(api.calls[0][0], 'check_app_update')
  assert.equal(api.calls[1][0], 'prepare_update_download')
  assert.equal(api.calls[1][1].rid, 42)
})

test('A current version does not create an update resource', async () => {
  assert.equal(await transport(null).checkAppUpdate(), null)
})
