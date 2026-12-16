const assert = require('node:assert/strict')
const fs = require('node:fs')
const test = require('node:test')
const vm = require('node:vm')
const ts = require('typescript')
const vue = require('vue')
const { parse, compileScript, compileTemplate } = require('@vue/compiler-sfc')

const filename = 'src/renderer/src/features/terminal/components/LogConsole.vue'
const { descriptor } = parse(fs.readFileSync(filename, 'utf8'), { filename })
const script = compileScript(descriptor, { id: 'log-console-test' })
const template = compileTemplate({
  source: descriptor.template.content,
  filename,
  id: 'log-console-test',
  compilerOptions: { bindingMetadata: script.bindings },
})

function evaluate(source, imports, globals = {}) {
  const module = { exports: {} }
  const { outputText } = ts.transpileModule(source, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  })
  vm.runInNewContext(outputText, {
    module, exports: module.exports, require: name => {
      if (!(name in imports)) throw new Error(`Unexpected import: ${name}`)
      return imports[name]
    },
    ...globals,
  })
  return module.exports
}

function mountLogConsole(platform = 'win32', writeClipboardText) {
  const writes = []
  const emitted = []
  const errors = []
  let terminal
  class TestTerminal {
    selection = ''
    constructor(options) { this.options = options; terminal = this }
    loadAddon() {}
    open() {}
    clear() {}
    clearSelection() { this.selection = '' }
    getSelection() { return this.selection }
    attachCustomKeyEventHandler(handler) { this.handleKey = handler }
  }
  class Observer { observe() {} }
  const component = evaluate(script.content, {
    vue: {
      ...vue,
      onMounted() {}, onBeforeUnmount() {}, watch() {},
      nextTick(callback) { callback?.(); return Promise.resolve() },
    },
    '@xterm/xterm': { Terminal: TestTerminal },
    '@xterm/addon-fit': { FitAddon: class { fit() {} } },
    '@xterm/xterm/css/xterm.css': {},
    '../model/sessionLogs': { getSessionLogs: () => [] },
    '../model/logView': {},
    '../terminalTheme': { currentTerminalTheme: () => ({}) },
    '../terminalDragState': { installTerminalDragRecovery: () => () => {} },
    '../../../shared/ui/CustomSelect.vue': {},
  }, {
    window: { desktopAPI: {
      platform,
      writeClipboardText: writeClipboardText || (text => { writes.push(text); return Promise.resolve() }),
    } },
    MutationObserver: Observer, ResizeObserver: Observer,
    console: { error: (...args) => errors.push(args) },
  }).default
  const props = { projectId: 'project-1', visible: true, isRunning: true, hasError: false, hasLogs: false }
  const setup = component.setup(props, { expose() {}, emit: (...args) => emitted.push(args) })
  setup.terminalContainer.value = {}
  setup.initTerminal()
  return { terminal, writes, emitted, errors, props, setup }
}

function keyEvent(overrides = {}) {
  return {
    type: 'keydown', key: 'c', ctrlKey: true, metaKey: false, altKey: false, shiftKey: false,
    defaultPrevented: false,
    preventDefault() { this.defaultPrevented = true },
    ...overrides,
  }
}

test('Windows Ctrl+C copies the selected logs and keeps the selection and readonly mode', () => {
  const { terminal, writes } = mountLogConsole()
  terminal.selection = '[10:14:37] 启动成功\r\n第二行日志'
  const event = keyEvent()
  assert.equal(terminal.handleKey(event), false)
  assert.equal(event.defaultPrevented, true)
  assert.deepEqual(writes, [terminal.selection])
  assert.equal(terminal.options.disableStdin, true)
})

test('Other keys, modifiers and empty selections keep their existing behavior', () => {
  const { terminal, writes } = mountLogConsole()
  assert.equal(terminal.handleKey(keyEvent()), true)
  terminal.selection = 'selected log'
  for (const overrides of [
    { type: 'keyup' }, { key: 'v' }, { ctrlKey: false },
    { altKey: true }, { shiftKey: true }, { metaKey: true },
  ]) {
    const event = keyEvent(overrides)
    assert.equal(terminal.handleKey(event), true)
    assert.equal(event.defaultPrevented, false)
  }
  assert.deepEqual(writes, [])
})

test('macOS uses Command+C for copying selected logs', () => {
  const { terminal, writes } = mountLogConsole('darwin')
  terminal.selection = 'selected log'
  assert.equal(terminal.handleKey(keyEvent()), true)
  assert.equal(terminal.handleKey(keyEvent({ ctrlKey: false, metaKey: true, key: 'C' })), false)
  assert.deepEqual(writes, ['selected log'])
})

test('Clipboard failures report an error without losing the selection', async () => {
  const failure = new Error('clipboard unavailable')
  const { terminal, emitted, errors } = mountLogConsole('win32', () => Promise.reject(failure))
  terminal.selection = 'selected log'
  assert.equal(terminal.handleKey(keyEvent()), false)
  await Promise.resolve()
  assert.equal(terminal.selection, 'selected log')
  assert.equal(errors[0][1], failure)
  assert.deepEqual(emitted, [['export-result', false, '复制日志内容失败，请重试']])
})

test('The first context menu bypasses the global guard while preserving the native menu', () => {
  const { props, setup } = mountLogConsole()
  const { render } = evaluate(template.code, { vue })
  const root = render({}, [], props, vue.proxyRefs(setup), {}, {})
  function findContextMenu(node) {
    if (node?.props?.onContextmenu) return node.props.onContextmenu
    for (const child of Array.isArray(node?.children) ? node.children : []) {
      const found = findContextMenu(child)
      if (found) return found
    }
  }
  const handler = findContextMenu(root)
  assert.equal(typeof handler, 'function')
  const event = {
    propagationStopped: false, defaultPrevented: false,
    stopPropagation() { this.propagationStopped = true },
    preventDefault() { this.defaultPrevented = true },
  }
  handler(event)
  assert.equal(event.propagationStopped, true)
  assert.equal(event.defaultPrevented, false)
})
