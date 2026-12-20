function(value) {
  if (!this.isConnected || this.matches(':disabled,[aria-disabled=true]') || this.readOnly) throw Error('Element is not editable')
  this.focus()
  if (this.type === 'checkbox' || this.type === 'radio' || this.matches('[role=switch],[role=checkbox],[role=radio]')) {
    if (!['true','false'].includes(value) || (this.type === 'radio' && value !== 'true')) throw Error('Invalid check state')
    const checked = () => this.checked ?? (this.getAttribute('aria-checked') === 'true')
    if (checked() !== (value === 'true')) this.click()
    if (checked() !== (value === 'true')) throw Error('Check state did not change')
    return
  }
  if (this.tagName === 'SELECT') {
    const option = Array.from(this.options).find(x => x.value === value || x.label === value)
    if (!option || option.disabled) throw Error('Option not available')
    this.value = option.value
  } else if (this.isContentEditable) {
    this.ownerDocument.getSelection().selectAllChildren(this)
    return 'insert'
  } else if (this.tagName === 'TEXTAREA' || (this.tagName === 'INPUT' && !['file','hidden','button','submit','reset'].includes(this.type))) {
    const proto = this.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype
    Object.getOwnPropertyDescriptor(proto,'value').set.call(this,value)
  } else throw Error('Not a form field')
  this.dispatchEvent(new Event('input',{bubbles:true,composed:true}))
  this.dispatchEvent(new Event('change',{bubbles:true}))
}
