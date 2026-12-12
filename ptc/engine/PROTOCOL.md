# PTC engine protocol (version 2)

Start: `node engine/worker.mjs` with the task folder as the working directory and the environment the agent's commands should see. Node.js 22 or later.

The host writes one JSON object per line to stdin and reads one per line from stdout. stderr is diagnostic only.

The engine starts every line it writes with a newline as well, so a protocol line stays whole when a cell wrote to fd 1 past the engine's capture (`fs.writeSync(1, ...)`, a child started with `stdio: 'inherit'`). The host skips empty lines and treats any other line that is not a JSON object as such text (Agent Planet shows it in the cell's result). Lone surrogates in strings are sent as U+FFFD, since strict JSON parsers reject their escapes (a lone `\uD83D`).

| Direction | Message | Meaning |
|---|---|---|
| engine → host | `{"ready": true, "version": 2}` | once, at start |
| host → engine | `{"id": 1, "code": "...", "data": <any JSON>}` | run one cell; `data` optional |
| engine → host | `{"id": 1, "ok": true, "output": "...", "changes": [...], "ops": {"view": 2, "sh": 1}}` | the text to give the model; `ok` is false when the cell threw; `changes` (below) only when the cell changed files; `ops` (below) always |
| engine → host | `{"call": "sh", "callId": 1, "command": "...", "timeout": 300, "cwd": "<absolute>", "sandbox_permissions": "danger-full-access", "justification": "<reason>"}` | only with `PTC_ENGINE_SHELL_HOST=1`: a cell's `sh` asks the host to run the command; `sandbox_permissions` and `justification` (optional, passed on as the cell gave them) ask to run it in a wider mode, which the host does only after the user approves. Agent Planet's shell tool takes the same two arguments (`crates/ad-server/src/tasks/approval.rs`); ptc-zero's provisional `unsandboxed: "<reason>"` is gone |
| host → engine | `{"callId": 1, "output": "..."}` | the command's combined output, `[exit N]` appended on failure; may arrive while the cell runs |

`changes` lists the files the cell changed through `write`, `edit` and `editLines`, and through `fsp.writeFile` (also `fs.promises.writeFile`) and `fs.writeFileSync` of the cell (also when it threw afterwards), for a UI and not for the model: `{"path": "<absolute>", "diff": "@@ -3,7 +3,7 @@\n line\n-old\n+new\n...", "added": 1, "removed": 1}`, plus `"created": true` for a file that did not exist and `"truncated": true` when the diff was cut (`changes.js`: 400 lines or 40,000 characters a file, 100,000 a cell). The diff is unified with three lines of context and no `---`/`+++` header, lines counted as an editor does (CRLF read as LF); `added` and `removed` count the whole change even when the diff was cut. The text a file had is kept at the cell's first write to it and compared with the disk when the cell ends, so a file written back unchanged is not listed. Other fs calls (the callback `fs.writeFile`, `appendFile`, streams), files with a NUL (binary) and `sh` are not followed. A host that does not know the field ignores it.

`ops` counts the helper calls the cell made, by name: `sh`, `read`, `view`, `grep`, `find`, `edit`, `editLines`, `write`, and `fsRead`/`fsWrite` for the cell's `readFile`/`writeFile` (also `Sync`, through `fs`, `fsp`, `fs.promises` or `require('fs')`). Every call counts as it starts, also one that throws and one inside a function or a loop of the cell's own; a call that starts after the cell returned does not. Names with no call are left out, so a cell that called nothing has `{}`. Other fs calls and a dynamic `import('node:fs')` are not counted. For a UI, not for the model; a host that does not know the field ignores it. An "engine error" reply has none.

Cells run one at a time in arrival order. Names a cell declares at top level stay for later cells. What is printed between cells (a timer, an unhandled rejection, an uncaught exception, which the engine reports instead of exiting) comes at the start of the next cell's output.

A cell may return while its `sh` calls are still running. The host owes each of them a reply even so, or the cell's promise never settles: Agent Planet stops such commands and replies with their aborted result (`[aborted]`).

The host owns:
- the time limit: on timeout it ends the engine's process tree (see `proctree.js` on Windows), starts a new engine and tells the model its variables were lost;
- permissions: the engine itself has none. Read-only modes, sandboxes and approvals have to wrap it. Agent Planet's host (`crates/ad-ptc`) starts the engine inside the task's sandbox (`CommandRunner::spawn` of `crates/ad-sandbox`) and always sets `PTC_ENGINE_SHELL_HOST=1`, because a confined engine cannot capture a child's output itself; the host then runs each command through the same runner as the shell tool and ends it on timeout or when the cell is stopped (the runner's job takes the command's tree with it). ptc-zero's own host (`src/sandbox.js` there) did the same with dsh's Windows runner.

Environment: `PTC_ENGINE_SHELL_HOST` (`1`: `sh` goes to the host, above), `PTC_ENGINE_OUTPUT_LIMIT` (default 30000 characters, cut in the middle), `PTC_ZERO_SHELL` (the shell `sh` runs; Git Bash on Windows, /bin/bash elsewhere).
