// A stand-in for the agent-desktop CLI: one JSON envelope that says how it was run.
const argv = process.argv.slice(2)
const refused = argv.includes('--app=refuse')
const data = { argv, home: process.env.AGENT_DESKTOP_HOME }
const envelope = refused ? { ok: false, error: { code: 'APP_NOT_FOUND' } } : { ok: true, data }
console.log(JSON.stringify(envelope))
process.exitCode = refused ? 1 : 0
