// Turns one cell into the body of an async function whose top-level names outlive it, the way
// Node's own REPL does: declarations become assignments to globals, function declarations are
// also copied to globals, and a final expression statement becomes the return value.
import * as acorn from 'acorn'

// The names a binding pattern declares (const {a, b: [c, ...d] = []} = x declares a, c and d).
function names(pattern, out = []) {
  switch (pattern?.type) {
    case 'Identifier': out.push(pattern.name); break
    case 'ObjectPattern': for (const p of pattern.properties) names(p.type === 'RestElement' ? p.argument : p.value, out); break
    case 'ArrayPattern': for (const p of pattern.elements) names(p, out); break
    case 'RestElement': names(pattern.argument, out); break
    case 'AssignmentPattern': names(pattern.left, out); break
  }
  return out
}

export function transform(code) {
  const ast = acorn.parse(code, { ecmaVersion: 'latest', sourceType: 'script', allowAwaitOutsideFunction: true, allowReturnOutsideFunction: true, allowHashBang: true })
  const edits = [] // [start, end, text], applied back to front
  const declared = []
  const src = (node) => code.slice(node.start, node.end)
  const body = ast.body
  // Functions are copied to globals first, so that code before their declaration sees them as in a
  // script, and again at the end, so that `function f() {} f = other` keeps the new value.
  const copy = body.filter((node) => node.type === 'FunctionDeclaration').map((node) => 'globalThis[' + JSON.stringify(node.id.name) + '] = ' + node.id.name + ';').join(' ')
  body.forEach((node, index) => {
    const last = index === body.length - 1
    if (node.type === 'VariableDeclaration') {
      // The initializer is an argument of __ptcDeclare, so it is evaluated before the names are
      // made plain properties (const crypto = globalThis.crypto ?? ... still sees the old one), and
      // it keeps its own parentheses: acorn's range of `(1, 2)` leaves them out.
      const parts = node.declarations.map((d) => '(' + src(d.id) + ' = __ptcDeclare(' + JSON.stringify(names(d.id)) + ', (' + (d.init ? src(d.init) : 'undefined') + ')))')
      edits.push([node.start, node.end, 'void (' + parts.join(', ') + ');'])
    } else if (node.type === 'FunctionDeclaration') {
      declared.push(node.id.name)
    } else if (node.type === 'ClassDeclaration') {
      declared.push(node.id.name)
      edits.push([node.start, node.end, 'globalThis[' + JSON.stringify(node.id.name) + '] = ' + src(node) + ';'])
    } else if (last && node.type === 'ExpressionStatement') {
      const value = '(' + src(node.expression) + ')'
      edits.push([node.start, node.end, copy ? 'const __ptcResult = ' + value + '; ' + copy + ' return __ptcResult;' : 'return ' + value + ';'])
    }
  })
  let out = code
  for (const [start, end, text] of edits.sort((a, b) => b[0] - a[0])) out = out.slice(0, start) + text + out.slice(end)
  const head = (declared.length ? '__ptcDeclare(' + JSON.stringify(declared) + '); ' : '') + copy
  // Kept on the first line so error line numbers match the model's code.
  return '(async () => {' + head + out + '\n' + copy + '})()'
}
