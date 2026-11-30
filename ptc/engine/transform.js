// Turns one cell into the body of an async function whose top-level names outlive it, the way
// Node's own REPL does: declarations become assignments to globals, function declarations are
// also copied to globals, and a final expression statement becomes the return value.
import * as acorn from 'acorn'

export function transform(code) {
  const ast = acorn.parse(code, { ecmaVersion: 'latest', sourceType: 'script', allowAwaitOutsideFunction: true, allowReturnOutsideFunction: true, allowHashBang: true })
  const edits = [] // [start, end, text], applied back to front
  const hoisted = []
  const src = (node) => code.slice(node.start, node.end)
  const body = ast.body
  body.forEach((node, index) => {
    const last = index === body.length - 1
    if (node.type === 'VariableDeclaration') {
      const parts = node.declarations.map((d) => '(' + src(d.id) + ' = ' + (d.init ? src(d.init) : 'undefined') + ')')
      edits.push([node.start, node.end, 'void (' + parts.join(', ') + ');'])
    } else if (node.type === 'FunctionDeclaration') {
      hoisted.push('globalThis[' + JSON.stringify(node.id.name) + '] = ' + node.id.name + ';')
    } else if (node.type === 'ClassDeclaration') {
      edits.push([node.start, node.end, 'globalThis[' + JSON.stringify(node.id.name) + '] = ' + src(node) + ';'])
    } else if (last && node.type === 'ExpressionStatement') {
      edits.push([node.start, node.end, 'return (' + src(node.expression) + ');'])
    }
  })
  let out = code
  for (const [start, end, text] of edits.sort((a, b) => b[0] - a[0])) out = out.slice(0, start) + text + out.slice(end)
  // Kept on the first line so error line numbers match the model's code.
  return '(async () => {' + hoisted.join(' ') + out + '\n})()'
}
