// The mouse wheel over a select (web/src/selectWheel.ts), run on a stub of the DOM the module reads.
import assert from 'node:assert/strict'
import test from 'node:test'
import { installSelectWheel } from '../src/selectWheel.ts'

// The module reads Chrome's wheel constants off WheelEvent.
globalThis.WheelEvent = { DOM_DELTA_LINE: 1, DOM_DELTA_PAGE: 2 }

/** Installs the module on a document stub and returns its wheel listener. */
function listen() {
  let onWheel = null
  globalThis.document = { activeElement: null, addEventListener: (type, listener) => { if (type === 'wheel') onWheel = listener } }
  installSelectWheel()
  return onWheel
}

/** A select showing its first entry; `attributes` are the attribute names it has. */
function select(values, attributes = []) {
  return {
    options: values.map((value) => ({ value, disabled: false })),
    selectedIndex: 0,
    disabled: false,
    multiple: false,
    events: [],
    hasAttribute: (name) => attributes.includes(name),
    get value() { return this.options[this.selectedIndex].value },
    set value(next) { this.selectedIndex = this.options.findIndex((option) => option.value === next) },
    dispatchEvent(event) { this.events.push(event.type) },
  }
}

/** One wheel event over the select; deltaY 100 is one notch. */
function wheel(onWheel, el, deltaY = 100) {
  const event = {
    target: { closest: (selector) => (selector === 'select' ? el : null) },
    deltaX: 0, deltaY, deltaMode: 0, prevented: false,
    preventDefault() { this.prevented = true },
  }
  onWheel(event)
  return event
}

const PERMISSIONS = ['read-only', 'workspace-write', 'danger-full-access']

test('an unfocused select changes by one entry per notch, down to the next and up to the previous', () => {
  const onWheel = listen()
  const model = select(PERMISSIONS)
  const down = wheel(onWheel, model)
  assert.equal(model.value, 'workspace-write')
  assert.equal(down.prevented, true)
  assert.deepEqual(model.events, ['change'])
  wheel(onWheel, model, -100)
  assert.equal(model.value, 'read-only')
})

test('a select marked data-no-wheel leaves the wheel to the page, so scrolling past the permission choice changes nothing', () => {
  const onWheel = listen()
  const permission = select(PERMISSIONS, ['data-no-wheel'])
  for (let notch = 0; notch < 5; notch++) {
    assert.equal(wheel(onWheel, permission).prevented, false)
  }
  assert.equal(permission.value, 'read-only')
  assert.deepEqual(permission.events, [])
})

test('a focused select is left alone by the wheel', () => {
  const onWheel = listen()
  const model = select(PERMISSIONS)
  globalThis.document.activeElement = model
  assert.equal(wheel(onWheel, model).prevented, false)
  assert.equal(model.value, 'read-only')
})
