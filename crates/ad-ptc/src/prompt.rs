//! The `js` tool's description and the instructions of a PTC task. The wording is ptc-zero's
//! (docs/ptc.md, appendix), whose short text and single tool were what made it cheaper than
//! dsh's PTC; only the parts that depend on the shell, the permission mode and Agent Planet are
//! changed.

use std::path::Path;

use ad_core::PermissionMode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellFlavor {
    PowerShell,
    Bash,
}

/// What the texts depend on.
#[derive(Clone, Debug)]
pub struct PromptInfo<'a> {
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
            "- await sh(command, {{timeout?: seconds = 300, cwd?}}) runs a {} command ({syntax}; git, node and npm work{piped}) and resolves to its combined stdout+stderr; a non-zero exit adds \"[exit N]\" at the end; it never throws. Await it in the same call: a command still running when the call returns is stopped.",
            self.shell_name
        )
    }
}

/// The description of the `js` tool.
pub fn tool_description(info: &PromptInfo) -> String {
    let mut text = format!(
        "Run JavaScript in a persistent Node.js REPL whose working directory is the task folder.\n\
         Top-level await works. Names you declare (const, let, function, class) stay defined for later calls, so keep file contents and results in variables instead of reading them again.\n\
         What you get back: everything console.log printed, then the value of the last expression statement. Strings are shown raw, other values with util.inspect. Output over 30000 characters is cut in the middle.\n\
         Globals:\n\
         {}\n\
         - await read(file, fromLine?, lineCount?) returns the file's text (lines from fromLine, 1-based).\n\
         - await write(file, text) creates or replaces a file (folders are created).\n\
         - await edit(file, oldText, newText, {{all?}}) replaces exactly one occurrence of oldText (or every one with all: true); it throws if oldText is missing or ambiguous.\n\
         - await find(glob?, {{path?, all?, max?}}) lists files as paths relative to the task folder (node_modules, .git, dist, build, target and similar folders are skipped unless all: true; at most max = 150 are returned, .total counts all).\n\
         - await grep(pattern, {{path?, glob?, ignoreCase?, context?, max?}}) searches file contents (a regex string or a RegExp) and returns the matches as {{file, line, text}}, shown as file:line: text (at most max = 100; .total counts all).\n\
         - await view(file, fromLine?, lineCount?) returns the lines with their numbers (read returns the plain text); await editLines(file, fromLine, toLine, newText) replaces those lines (toLine = fromLine - 1 inserts before fromLine).\n\
         - data: the optional data argument of this call, as parsed JSON (undefined when not given; replaced on every call, so keep your own values under other names).\n\
         - fs, fsp (fs/promises), path, require, and every Node.js global.\n\
         Several independent steps belong in one call (Promise.all for parallel work), for example:\n\
         const [hits, cards, turn] = await Promise.all([grep('ATTACK', {{path: 'src'}}), view('src/cards.ts', 95, 140), view('src/turn.ts', 255, 190)])\n\
         hits\n\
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

/// The base system prompt of a PTC task, instead of the one native tasks get.
pub fn instructions(info: &PromptInfo, cwd: &Path) -> String {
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
        "You are a coding agent in Agent Planet, working on the user's machine ({platform}, Node.js {}, {}). The task folder is {}. {place} Today's date: {date}. Reply in the language of the user's latest message.\n\
         \n\
         You act mainly through the js tool, a persistent JavaScript REPL. Each call costs a full round trip, while work inside a call is cheap, so put everything a decision can depend on into one call: read every file you will need together, apply all the edits a step needs together, and run the tests in the same call as the edits when you already know what to change. Keep what you learn in variables and print only what you need to read; to inspect large data, compute summaries in code rather than printing it.\n\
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
            "runs a Windows PowerShell 5.1 command (PowerShell syntax, not bash: no && or ||"
        ));
        assert!(legacy.contains("sandbox_permissions"));
        assert!(!legacy.contains("unsandboxed"));
        let full = tool_description(&info(PermissionMode::FullAccess, "PowerShell 7", true));
        assert!(full.contains("runs a PowerShell 7 command (PowerShell syntax, not bash;"));
        assert!(!full.contains("sandbox_permissions"));
        assert!(!full.contains("EPERM"));
        let quiet = tool_description(&info(PermissionMode::ReadOnly, "PowerShell 7", false));
        assert!(quiet.contains("read-only"));
        // The navigation helpers are part of every description (2026-12-07).
        for name in [
            "await find(",
            "await grep(",
            "await view(",
            "await editLines(",
        ] {
            assert!(full.contains(name), "{name}");
        }
        assert!(!quiet.contains("sandbox_permissions"));

        let text = instructions(
            &info(PermissionMode::WorkspaceWrite, "PowerShell 7", true),
            Path::new("C:/work"),
        );
        assert!(text.contains("Node.js 24.1.0, PowerShell 7"));
        assert!(text.contains("The task folder is C:/work. Work only inside the task folder"));
        assert!(text.contains("${, and a quoted string"));
    }
}
