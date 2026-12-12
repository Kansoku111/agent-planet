//! The `js` tool's description and the instructions of a PTC task. The wording started from
//! ptc-zero's (docs/ptc.md, appendix), whose short text and single tool were what made it cheaper
//! than dsh's PTC; the helpers it adds are declared in TypeScript with what they return.

use std::path::Path;

use ad_core::PermissionMode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellFlavor {
    PowerShell,
    Bash,
}

/// Whose habits the texts are written for. PTC stays one tool mode (`ptc`); the profile follows
/// the model of each turn, so a team whose leader and children run different models gives each its
/// own texts. The engine and its helpers are the same for all of them: a task that changes its
/// model keeps its variables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// Local LLMs: the wording worked out on qwen4 (docs/ptc.md, from 2026-12-07).
    Local,
    /// Every other model. It has no texts of its own yet and gets the local ones until they are
    /// written from runs on a hosted model (docs/ptc.md, 「プロファイル」).
    Hosted,
}

/// What the texts depend on.
#[derive(Clone, Debug)]
pub struct PromptInfo<'a> {
    pub profile: Profile,
    pub mode: PermissionMode,
    pub shell: ShellFlavor,
    /// What `sh` runs, as users know it: "Windows PowerShell 5.1", "PowerShell 7", "bash".
    pub shell_name: &'a str,
    pub node_version: &'a str,
    /// Whether the user can be asked for a wider mode (not in a subagent or side chat).
    pub escalation: bool,
}

impl PromptInfo<'_> {
    fn sandboxed(&self) -> bool {
        self.mode != PermissionMode::FullAccess
    }

    fn sh_line(&self) -> String {
        let syntax = match (self.shell, self.shell_name) {
            (ShellFlavor::PowerShell, "Windows PowerShell 5.1") => {
                "PowerShell syntax, not bash: no && or ||, use ; and if ($?)"
            }
            (ShellFlavor::PowerShell, _) => "PowerShell syntax, not bash",
            (ShellFlavor::Bash, _) => "bash syntax",
        };
        // A Node process under the Windows sandbox cannot open the pipes of a child's output
        // (docs/ptc.md, limits); without saying so models retry spawn errors blindly.
        let piped = if cfg!(windows) && self.sandboxed() {
            ", but a Node program cannot start child processes with piped output: spawn EPERM"
        } else {
            ""
        };
        format!(
            "/** Runs a {} command ({syntax}; git, node and npm work{piped}) and resolves to its combined stdout+stderr, with \"[exit N]\" at the end after a non-zero exit; never throws. Await it in the same call: a command still running when the call returns is stopped. */\n\
             declare function sh(command: string, opts?: {{ timeout?: number /* seconds, 300 */; cwd?: string }}): Promise<string>",
            self.shell_name
        )
    }
}

/// The description of the `js` tool.
pub fn tool_description(info: &PromptInfo) -> String {
    match info.profile {
        Profile::Local | Profile::Hosted => local_description(info),
    }
}

/// The base system prompt of a PTC task, instead of the one native tasks get.
pub fn instructions(info: &PromptInfo, cwd: &Path) -> String {
    match info.profile {
        Profile::Local | Profile::Hosted => local_instructions(info, cwd),
    }
}

fn local_description(info: &PromptInfo) -> String {
    // "Put everything into one call: the edits together, the tests with them" (ptc-zero's wording, for
    // frontier models) made a local 35B model plan whole batches in its head: from call 30 on it
    // thought to its 6k budget eleven times, averaging 1.8k thinking tokens a call against 190 without
    // PTC (2026-12-07). The texts now say what may share a call and leave the size to the model.
    // Ordered by use: a local 35B model reached for find and grep once they came first and wrote
    // absolute Windows paths in 90% of its calls (once mistyping 場 as 场: ENOENT) while every helper
    // resolves relative ones (2026-12-07).
    // TypeScript declarations with the shapes the helpers return, as dsh, Codex's code mode and
    // Cloudflare's Code Mode show their tools: writing out return shapes raised the success of
    // 3-4B-active models in code mode by 23-40 points ("Beyond Plain MCP", arXiv 2611.19123), and
    // smolagents tells models they can chain calls whose output shape they know. Listed as prose,
    // the helpers lost to fs: qwen4 read 420 times through fsp.readFile, numbering lines by hand, and
    // never called view (Q24, 2026-12-08). fs and fsp are no longer named; they are still there.
    let mut text = format!(
        "Run JavaScript in a persistent Node.js REPL. Its working directory is the task folder: give paths relative to it ('src/app.ts'), as find and grep return them.\n\
         Top-level await works. Names you declare (const, let, function, class) stay defined for later calls, so keep file contents and results in variables instead of reading them again.\n\
         You get back what console.log printed, then the value of the last expression (strings raw, other values through util.inspect). Output over 30000 characters is cut in the middle.\n\
         Globals, in TypeScript. They return plain values, so one call can pass a result on to the next helper:\n\
         type Match = {{ file: string; line: number; text: string; before?: string[]; after?: string[] }} // before and after with context\n\
         /** Files matching glob, sorted; node_modules, .git, dist, build, target and similar folders are skipped unless all. At most max; .total counts all. */\n\
         declare function find(glob?: string, opts?: {{ path?: string; all?: boolean; max?: number /* 150 */ }}): Promise<string[] & {{ total: number }}>\n\
         /** Lines matching pattern (a regex string or a RegExp), each printed as file:line: text. Skips the same folders as find unless all. At most max; .total counts all. */\n\
         declare function grep(pattern: string | RegExp, opts?: {{ path?: string; glob?: string; ignoreCase?: boolean; context?: number; max?: number /* 100 */; all?: boolean }}): Promise<Match[] & {{ total: number }}>\n\
         /** Numbered lines: view('src/turn.ts', 95, 40) gives \"src/turn.ts (lines 95-134 of 300)\\n95: ...\\n96: ...\" */\n\
         declare function view(file: string, fromLine?: number, lineCount?: number): Promise<string>\n\
         /** Replaces lines fromLine..toLine with newText; toLine = fromLine - 1 inserts before fromLine. */\n\
         declare function editLines(file: string, fromLine: number, toLine: number, newText: string): Promise<string>\n\
         /** The text, without line numbers. */\n\
         declare function read(file: string, fromLine?: number, lineCount?: number): Promise<string>\n\
         /** Replaces exactly one occurrence of oldText (each one with all); throws if it is ambiguous, or missing (with the closest lines). */\n\
         declare function edit(file: string, oldText: string, newText: string, opts?: {{ all?: boolean }}): Promise<string>\n\
         /** Creates or replaces a file. */\n\
         declare function write(file: string, text: string): Promise<string>\n\
         {}\n\
         /** This call's data argument, as parsed JSON. */\n\
         declare const data: any\n\
         read, view and grep give \\r\\n as \\n; write, edit and editLines keep a file's \\r\\n. path, require and the other Node.js globals are there too.\n\
         Steps you already know can share one call, for example:\n\
         const [hit] = await grep('function applyCondemn', {{path: 'src'}}); console.log(await view(hit.file, hit.line, 40))\n\
         const [top, rest] = await Promise.all([view('src/turn.ts', 95, 40), view('src/rules.ts', 1, 60)])\n\
         A thrown error ends the call; the variables set before it stay. Start other processes only through sh.",
        info.sh_line()
    );
    if info.mode == PermissionMode::ReadOnly {
        text.push_str(" This task is read-only: write, edit, editLines and fs writes fail, and so do commands that change files.");
    }
    if info.sandboxed() && info.escalation {
        // dsh's escalation arguments (crates/ad-server/src/tasks/approval.rs), so that models
        // keep one habit for the shell tool and for sh.
        text.push_str(
            " When the sandbox blocks a command the task needs (npm install writes a cache outside the folder; jest starts workers), run it with sh(command, {sandbox_permissions: 'workspace-write' or 'danger-full-access' (the narrowest that suffices), justification: 'one sentence for the user, in the language of their request'}): the user is asked to approve that one command. write, edit and fs have no such option; use sh for a write the mode blocks.",
        );
    }
    text
}

// The batching paragraph used to say only what may share a call ("steps you already know can share a
// call"). Told plainly what to put in one call (the files a search found, the edits and the tests),
// qwen4 finished the lab's seven small tasks about 30% faster with fewer calls, and thought no longer
// per call (F:\ptc-lab, 2026-12-09; docs/ptc.md). Once it then fixed a reported loophole after three
// minutes without trying the case, so the paragraph also says batching does not replace checking.
fn local_instructions(info: &PromptInfo, cwd: &Path) -> String {
    let platform = match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        other => other,
    };
    let date = chrono::Local::now().format("%Y-%m-%d");
    let place = match info.mode {
        PermissionMode::ReadOnly => {
            "This task is read-only: writing or deleting files fails everywhere except os.tmpdir(), so inspect and report instead of changing files."
        }
        PermissionMode::WorkspaceWrite => {
            "Work only inside the task folder; writes outside it are blocked."
        }
        PermissionMode::FullAccess => {
            "Nothing is sandboxed: be careful with anything destructive or irreversible, and work inside the task folder unless the user asks otherwise."
        }
    };
    format!(
        "You are a coding agent in Agent Planet, working on the user's machine ({platform}, Node.js {}, {}). The task folder is {}; the js tool runs there, so files in it are named by relative paths. {place} Today's date: {date}. Reply in the language of the user's latest message.\n\
         \n\
         You act mainly through the js tool. Each call costs a round trip while work inside a call is cheap. When you already know what you will read next (the files a search found, the other places a change has to go), read them in the same call, for example with Promise.all over view calls; when you know the edits, make them together and run the tests in that call too. Only a step that depends on output you have not seen yet needs a new call. Batching saves calls, not checking: before you change code, still find out what is really wrong, and try the case you were told about. Print only what you need to read; to inspect large data, compute summaries in code.\n\
         \n\
         Put file contents and edit texts in the data argument rather than in JavaScript literals, e.g. code \"await write('src/a.js', data.a); await edit('src/b.js', data.old, data.new)\" with data {{\"a\": \"...\", \"old\": \"...\", \"new\": \"...\"}}: inside code, a template literal breaks on backticks and ${{, and a quoted string needs every backslash doubled. When a call fails, fix only the failing step; the variables from earlier calls are still there. Prefer edit for local changes and write for new files or full rewrites.\n\
         \n\
         Finish the whole task the user asked for before you answer: implement, run the relevant tests or checks, fix what fails. Do not stop to ask for confirmation, except before anything destructive or hard to undo. Your final answer is a short plain-text summary of what you did and how you verified it.",
        info.node_version,
        info.shell_name,
        cwd.display(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(mode: PermissionMode, shell_name: &str, escalation: bool) -> PromptInfo<'_> {
        PromptInfo {
            profile: Profile::Local,
            mode,
            shell: ShellFlavor::PowerShell,
            shell_name,
            node_version: "24.1.0",
            escalation,
        }
    }

    #[test]
    fn the_texts_follow_the_mode_and_the_shell() {
        let legacy = tool_description(&info(
            PermissionMode::WorkspaceWrite,
            "Windows PowerShell 5.1",
            true,
        ));
        assert!(legacy.contains(
            "Runs a Windows PowerShell 5.1 command (PowerShell syntax, not bash: no && or ||"
        ));
        assert!(legacy.contains("sandbox_permissions"));
        assert!(!legacy.contains("unsandboxed"));
        let full = tool_description(&info(PermissionMode::FullAccess, "PowerShell 7", true));
        assert!(full.contains("Runs a PowerShell 7 command (PowerShell syntax, not bash;"));
        assert!(!full.contains("sandbox_permissions"));
        assert!(!full.contains("EPERM"));
        let quiet = tool_description(&info(PermissionMode::ReadOnly, "PowerShell 7", false));
        assert!(quiet.contains("read-only"));
        // Every helper is declared with what it returns (2026-12-08).
        for name in [
            "declare function find(",
            "declare function grep(",
            "declare function view(",
            "declare function editLines(",
            "declare function read(",
            "declare function edit(",
            "declare function write(",
            "declare function sh(",
        ] {
            let line = full.lines().find(|l| l.starts_with(name));
            assert!(line.is_some_and(|l| l.contains("): Promise<")), "{name}");
        }
        assert!(full.contains("declare const data: any"));
        assert!(full.contains(r"read, view and grep give \r\n as \n"));
        // fs and fsp are still globals, but the description no longer offers them.
        assert!(!full.contains("fsp"));
        assert!(!quiet.contains("sandbox_permissions"));

        let text = instructions(
            &info(PermissionMode::WorkspaceWrite, "PowerShell 7", true),
            Path::new("C:/work"),
        );
        assert!(text.contains("Node.js 24.1.0, PowerShell 7"));
        assert!(text.contains("The task folder is C:/work; the js tool runs there"));
        assert!(text.contains("Work only inside the task folder"));
        assert!(text.contains("${, and a quoted string"));
    }

    #[test]
    fn hosted_models_keep_the_local_texts_until_they_have_their_own() {
        let local = info(PermissionMode::WorkspaceWrite, "PowerShell 7", true);
        let hosted = PromptInfo {
            profile: Profile::Hosted,
            ..local.clone()
        };
        assert_eq!(tool_description(&hosted), tool_description(&local));
        let cwd = Path::new("C:/work");
        assert_eq!(instructions(&hosted, cwd), instructions(&local, cwd));
    }
}
