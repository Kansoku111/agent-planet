// Derived from OpenAI Codex, codex-rs/windows-sandbox-rs/src/{process.rs,
// proc_thread_attr.rs, winutil.rs} and codex-rs/utils/pty (job object)
// (Apache-2.0, commit 065e18b04021008e2e7d504db8dc50275f589f73).
// Modified for Agent Desk Pi: one pipe for stdout and stderr, the same path
// for restricted and unrestricted commands. See THIRD_PARTY_NOTICES.md.

//! Starting a command in a job object with captured output.

use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::io::{PipeReader, PipeWriter};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr;

use anyhow::{Context, Result};
use windows_sys::Win32::Foundation::{
    HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_UILIMIT_DISPLAYSETTINGS, JOB_OBJECT_UILIMIT_EXITWINDOWS,
    JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicAccountingInformation, JobObjectBasicUIRestrictions,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
    CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

use super::{last_error, to_wide};
use crate::env::Environment;

/// Kills every process in it when closed, unless released first.
pub(super) struct Job(OwnedHandle);

impl Job {
    /// `restrict_ui` stops sandboxed commands from logging the user off or
    /// changing display and system settings, which need no file access.
    fn create(restrict_ui: bool) -> Result<Self> {
        // SAFETY: an unnamed job with default security.
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() {
            return Err(last_error("CreateJobObjectW"));
        }
        // SAFETY: a new handle that we own.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(handle) });
        job.set_kill_on_close(true)?;
        if restrict_ui {
            let limits = JOBOBJECT_BASIC_UI_RESTRICTIONS {
                UIRestrictionsClass: JOB_OBJECT_UILIMIT_EXITWINDOWS
                    | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
                    | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS,
            };
            job.set_information(JobObjectBasicUIRestrictions, &limits)?;
        }
        Ok(job)
    }

    fn set_information<T>(&self, class: i32, value: &T) -> Result<()> {
        // SAFETY: `value` is the structure that `class` expects.
        let ok = unsafe {
            SetInformationJobObject(
                self.0.as_raw_handle(),
                class,
                ptr::from_ref(value).cast(),
                size_of::<T>() as u32,
            )
        };
        if ok == 0 {
            return Err(last_error("SetInformationJobObject"));
        }
        Ok(())
    }

    fn set_kill_on_close(&self, kill: bool) -> Result<()> {
        // SAFETY: a plain-data structure for which all zeroes means no limits.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        if kill {
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        }
        self.set_information(JobObjectExtendedLimitInformation, &limits)
    }

    fn assign(&self, process: &OwnedHandle) -> Result<()> {
        // SAFETY: valid job and process handles.
        if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), process.as_raw_handle()) } == 0
        {
            return Err(last_error("AssignProcessToJobObject"));
        }
        Ok(())
    }

    /// Whether no process is left in the job. When in doubt, no.
    fn is_empty(&self) -> bool {
        // SAFETY: a plain-data structure that the call fills in.
        let mut counts: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid job handle and the structure that this class fills.
        let ok = unsafe {
            QueryInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                ptr::from_mut(&mut counts).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                ptr::null_mut(),
            )
        };
        ok != 0 && counts.ActiveProcesses == 0
    }

    fn terminate(&self) {
        // SAFETY: a valid job handle. Fails only if the job is already empty.
        unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) };
    }
}

/// The attribute list that limits which handles the child inherits.
struct Attributes {
    // u64 elements keep the opaque list aligned.
    buffer: Vec<u64>,
    handles: Box<[HANDLE]>,
}

impl Attributes {
    fn new(handles: Vec<HANDLE>) -> Result<Self> {
        let mut size = 0;
        // SAFETY: a size query.
        unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut size) };
        let mut attributes = Self {
            buffer: vec![0; size.div_ceil(8)],
            handles: handles.into_boxed_slice(),
        };
        // SAFETY: the buffer holds `size` bytes.
        if unsafe { InitializeProcThreadAttributeList(attributes.as_mut_ptr(), 1, 0, &mut size) }
            == 0
        {
            return Err(last_error("InitializeProcThreadAttributeList"));
        }
        let value = attributes.handles.as_ptr().cast::<c_void>();
        let length = size_of_val(&*attributes.handles);
        // SAFETY: the handles are boxed and live as long as the list.
        let ok = unsafe {
            UpdateProcThreadAttribute(
                attributes.as_mut_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                value,
                length,
                ptr::null_mut(),
                ptr::null(),
            )
        };
        if ok == 0 {
            return Err(last_error("UpdateProcThreadAttribute"));
        }
        Ok(attributes)
    }

    fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.buffer.as_mut_ptr().cast()
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        let list = self.as_mut_ptr();
        // SAFETY: initialized in `new`.
        unsafe { DeleteProcThreadAttributeList(list) };
    }
}

/// Quotes one argument for the CRT's command line parsing.
fn quote(arg: &str, out: &mut String) {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\r', '"']) {
        out.push_str(arg);
        return;
    }
    out.push('"');
    let mut backslashes = 0;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(ch);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
}

pub(super) fn command_line(argv: &[String]) -> String {
    let mut line = String::new();
    for (index, arg) in argv.iter().enumerate() {
        if index > 0 {
            line.push(' ');
        }
        quote(arg, &mut line);
    }
    line
}

fn environment_block(env: &Environment) -> Vec<u16> {
    let mut block = Vec::new();
    for (name, value) in env.iter() {
        let mut entry = OsString::from(name);
        entry.push(OsStr::new("="));
        entry.push(value);
        block.extend(entry.encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}

/// A started command. Dropping it kills the whole process tree unless
/// [`Child::release`] was called.
pub(super) struct Child {
    process: OwnedHandle,
    job: Job,
}

impl Child {
    /// Blocks until the shell itself exits.
    pub(super) fn wait(&self) -> Result<i32> {
        // SAFETY: a valid process handle.
        if unsafe { WaitForSingleObject(self.process.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
            return Err(last_error("WaitForSingleObject"));
        }
        let mut code = 0;
        // SAFETY: the process has exited.
        if unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) } == 0 {
            return Err(last_error("GetExitCodeProcess"));
        }
        Ok(code as i32)
    }

    pub(super) fn kill(&self) {
        self.job.terminate();
    }

    /// Whether the shell and everything it started have ended.
    pub(super) fn tree_exited(&self) -> bool {
        self.job.is_empty()
    }

    /// Lets processes the command started keep running.
    pub(super) fn release(&self) {
        let _ = self.job.set_kill_on_close(false);
    }
}

/// Starts `argv` with `token` (or the current user's own token) and returns it
/// with the reading end of the pipe that receives stdout and stderr.
pub(super) fn spawn(
    token: Option<&OwnedHandle>,
    program: &Path,
    argv: &[String],
    cwd: &Path,
    env: &Environment,
) -> Result<(Child, PipeReader)> {
    let (output_read, output_write) = std::io::pipe().context("create the output pipe")?;
    // The command sees an empty stdin: the writing end is dropped right away.
    let (input_read, input_write) = std::io::pipe().context("create the input pipe")?;
    drop(input_write);
    let output = File::from(OwnedHandle::from(output_write));
    let input = File::from(OwnedHandle::from(input_read));
    let child = start(token, program, argv, cwd, env, &input, &output, &output)?;
    // Our copies of the child's ends close here, so reading ends at EOF once
    // every process holding them has exited. Those can include one that is not
    // the command's: see `Reader` in run.rs.
    Ok((child, output_read))
}

/// The host's ends of a long-running program's three pipes.
pub(crate) struct Pipes {
    pub(crate) stdin: PipeWriter,
    pub(crate) stdout: PipeReader,
    pub(crate) stderr: PipeReader,
}

/// Like [`spawn`], but the program keeps its stdin open and writes stdout and stderr to
/// separate pipes (the PTC engine speaks a protocol on stdout).
pub(super) fn spawn_piped(
    token: Option<&OwnedHandle>,
    program: &Path,
    argv: &[String],
    cwd: &Path,
    env: &Environment,
) -> Result<(Child, Pipes)> {
    let (stdin_read, stdin_write) = std::io::pipe().context("create the input pipe")?;
    let (stdout_read, stdout_write) = std::io::pipe().context("create the output pipe")?;
    let (stderr_read, stderr_write) = std::io::pipe().context("create the error pipe")?;
    let input = File::from(OwnedHandle::from(stdin_read));
    let output = File::from(OwnedHandle::from(stdout_write));
    let errors = File::from(OwnedHandle::from(stderr_write));
    let child = start(token, program, argv, cwd, env, &input, &output, &errors)?;
    Ok((
        child,
        Pipes {
            stdin: stdin_write,
            stdout: stdout_read,
            stderr: stderr_read,
        },
    ))
}

/// Starts the process with the child's ends of its standard streams; the caller drops them
/// afterwards. The handles to inherit are named explicitly, so the child gets nothing else.
#[allow(clippy::too_many_arguments)]
fn start(
    token: Option<&OwnedHandle>,
    program: &Path,
    argv: &[String],
    cwd: &Path,
    env: &Environment,
    input: &File,
    output: &File,
    errors: &File,
) -> Result<Child> {
    let mut inherited = vec![input.as_raw_handle(), output.as_raw_handle()];
    if errors.as_raw_handle() != output.as_raw_handle() {
        inherited.push(errors.as_raw_handle());
    }
    for &handle in &inherited {
        // SAFETY: valid handles owned by the caller.
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
            return Err(last_error("SetHandleInformation"));
        }
    }

    let job = Job::create(token.is_some())?;
    let mut attributes = Attributes::new(inherited)?;
    // Without an explicit desktop, PowerShell can fail to start under a
    // restricted token (STATUS_DLL_INIT_FAILED).
    let mut desktop = to_wide(r"winsta0\default");
    // SAFETY: plain data; zero is the documented empty value.
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.lpDesktop = desktop.as_mut_ptr();
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = input.as_raw_handle();
    startup.StartupInfo.hStdOutput = output.as_raw_handle();
    startup.StartupInfo.hStdError = errors.as_raw_handle();
    startup.lpAttributeList = attributes.as_mut_ptr();

    let application = to_wide(program);
    let mut line = to_wide(command_line(argv));
    let environment = environment_block(env);
    let directory = to_wide(cwd);
    // Suspended until it is in the job. Naming the job at creation instead
    // (PROC_THREAD_ATTRIBUTE_JOB_LIST) is refused with "access denied" for the
    // Microsoft Store build of PowerShell, depending on what else is running.
    let flags = CREATE_SUSPENDED
        | CREATE_NO_WINDOW
        | CREATE_UNICODE_ENVIRONMENT
        | EXTENDED_STARTUPINFO_PRESENT;
    // SAFETY: plain data filled in by the call.
    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: all strings are NUL-terminated and, like the attribute list and
    // the handles it names, live until the call returns.
    let ok = unsafe {
        match token {
            Some(token) => CreateProcessAsUserW(
                token.as_raw_handle(),
                application.as_ptr(),
                line.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                1,
                flags,
                environment.as_ptr().cast(),
                directory.as_ptr(),
                &startup.StartupInfo,
                &mut info,
            ),
            None => CreateProcessW(
                application.as_ptr(),
                line.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                1,
                flags,
                environment.as_ptr().cast(),
                directory.as_ptr(),
                &startup.StartupInfo,
                &mut info,
            ),
        }
    };
    if ok == 0 {
        let error = std::io::Error::last_os_error();
        let sandbox = if token.is_some() {
            "サンドボックス内で"
        } else {
            ""
        };
        return Err(anyhow::anyhow!(
            "{sandbox}シェルを起動できませんでした: {} (cwd: {}): {error}",
            program.display(),
            cwd.display()
        ));
    }
    // SAFETY: CreateProcess returned two new handles that we own.
    let (process, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(info.hProcess),
            OwnedHandle::from_raw_handle(info.hThread),
        )
    };
    // A command that cannot be contained must not run at all.
    let contained = job.assign(&process).and_then(|()| {
        // SAFETY: the suspended main thread of the new process.
        if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
            return Err(last_error("ResumeThread"));
        }
        Ok(())
    });
    if let Err(error) = contained {
        // SAFETY: our new process, which has not run any code.
        unsafe { TerminateProcess(process.as_raw_handle(), 1) };
        return Err(error);
    }
    Ok(Child { process, job })
}

#[cfg(test)]
mod tests {
    use super::command_line;

    #[test]
    fn command_line_quotes_like_the_crt() {
        let argv = [
            "sh.exe",
            "plain",
            "two words",
            r#"say "hi""#,
            r"trail\ slash\",
            "",
        ]
        .map(String::from);
        assert_eq!(
            command_line(&argv),
            r#"sh.exe plain "two words" "say \"hi\"" "trail\ slash\\" """#
        );
    }
}
