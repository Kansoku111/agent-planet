//! The Windows pseudo console (ConPTY).
//!
//! Three threads per program: one reads the output, one writes the input, and
//! one waits for the program to end, closes the console and reports the end.
//!
//! The end is not left to the end of the output, which may never come: while it
//! creates a console, Windows makes the console's ends of the pipes inheritable,
//! so a program that another part of the app starts with pipes of its own at
//! that moment (Codex, an MCP server, a shell command) gets them too, and keeps
//! the output open for as long as it runs.

use std::ffi::c_void;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Console::{
    COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

use super::{PtyCommand, PtyProcess, PtySink, command_line, environment_block};

/// How long output must be quiet after the program ended before the console is
/// closed, and the longest this waits for that.
const DRAIN_QUIET: Duration = Duration::from_millis(100);
const DRAIN_MAX: Duration = Duration::from_secs(2);
/// How long the end of the output is waited for once the console is closed.
const END_WAIT: Duration = Duration::from_secs(1);
/// How long a killed program may take to leave before it is ended by force.
const KILL_GRACE_MS: u32 = 3_000;

struct Shared {
    /// The console, until it is closed. Held while resizing, so a resize never
    /// uses a closed handle.
    console: Mutex<Option<HPCON>>,
    process: OwnedHandle,
    pid: u32,
    ended: AtomicBool,
    /// Milliseconds since `born` of the last output.
    last_output: AtomicU64,
    born: Instant,
}

impl Shared {
    fn handle(&self) -> HANDLE {
        self.process.as_raw_handle() as HANDLE
    }

    fn close_console(&self) {
        let console = self
            .console
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(console) = console {
            // SAFETY: the handle came from CreatePseudoConsole and `take` lets
            // only one caller close it. The reader thread keeps draining the
            // output, which closing may wait for.
            unsafe { ClosePseudoConsole(console) };
        }
    }

    /// Whether the program ended within `ms`.
    fn wait(&self, ms: u32) -> bool {
        // SAFETY: the process handle lives as long as `self`.
        unsafe { WaitForSingleObject(self.handle(), ms) == WAIT_OBJECT_0 }
    }
}

struct ConPty {
    shared: Arc<Shared>,
    input: mpsc::Sender<Vec<u8>>,
    broken: Arc<AtomicBool>,
    killing: AtomicBool,
}

impl PtyProcess for ConPty {
    fn pid(&self) -> u32 {
        self.shared.pid
    }

    fn write(&self, bytes: &[u8]) -> io::Result<()> {
        let gone = || io::Error::new(io::ErrorKind::BrokenPipe, "the terminal is closed");
        if self.broken.load(Ordering::SeqCst) || self.shared.ended.load(Ordering::SeqCst) {
            return Err(gone());
        }
        self.input.send(bytes.to_vec()).map_err(|_| gone())
    }

    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let console = self
            .shared
            .console
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(console) = *console else {
            return Ok(());
        };
        // SAFETY: the lock keeps the console open during the call.
        let result = unsafe { ResizePseudoConsole(console, size(cols, rows)) };
        if result < 0 {
            return Err(io::Error::other(format!(
                "cannot resize the terminal (0x{result:08x})"
            )));
        }
        Ok(())
    }

    fn kill(&self) {
        if self.killing.swap(true, Ordering::SeqCst) {
            return;
        }
        let shared = self.shared.clone();
        thread::spawn(move || {
            // Closing the console tells every program in it to close. A
            // program started apart from the console (a browser, say) stays.
            // On a thread of its own: older Windows can hold the call for long.
            let closing = shared.clone();
            thread::spawn(move || closing.close_console());
            if !shared.wait(KILL_GRACE_MS) {
                // SAFETY: the process handle lives as long as `shared`.
                unsafe { TerminateProcess(shared.handle(), 1) };
            }
        });
    }
}

impl Drop for ConPty {
    fn drop(&mut self) {
        if !self.shared.ended.load(Ordering::SeqCst) {
            self.kill();
        }
    }
}

fn size(cols: u16, rows: u16) -> COORD {
    let clamp = |value: u16| i16::try_from(value.max(1)).unwrap_or(i16::MAX);
    COORD {
        X: clamp(cols),
        Y: clamp(rows),
    }
}

/// A pipe as (read end, write end).
fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut read: HANDLE = ptr::null_mut();
    let mut write: HANDLE = ptr::null_mut();
    // SAFETY: both pointers are valid for writes; the handles are not
    // inheritable (no security attributes).
    if unsafe { CreatePipe(&mut read, &mut write, ptr::null(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreatePipe returned two new handles that nothing else owns.
    unsafe {
        Ok((
            OwnedHandle::from_raw_handle(read as _),
            OwnedHandle::from_raw_handle(write as _),
        ))
    }
}

/// The attribute list that attaches the new process to the console.
struct Attributes {
    // `usize` keeps the buffer aligned as the list needs.
    buffer: Vec<usize>,
}

impl Attributes {
    fn new(console: HPCON) -> io::Result<Attributes> {
        let mut bytes = 0usize;
        // SAFETY: the first call only reports the size it needs.
        unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut bytes) };
        let mut buffer = vec![0usize; bytes.div_ceil(size_of::<usize>()).max(1)];
        let list = buffer.as_mut_ptr().cast();
        // SAFETY: `list` has at least `bytes` bytes.
        if unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut bytes) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut attributes = Attributes { buffer };
        // SAFETY: the list is initialized. The console attribute takes the
        // handle itself as the value pointer.
        let updated = unsafe {
            UpdateProcThreadAttribute(
                attributes.list(),
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                console as *const c_void,
                size_of::<HPCON>(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        if updated == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(attributes)
    }

    fn list(&mut self) -> *mut c_void {
        self.buffer.as_mut_ptr().cast()
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        let list = self.list();
        // SAFETY: initialized in `new` and deleted once.
        unsafe { DeleteProcThreadAttributeList(list) };
    }
}

fn wide(text: &std::ffi::OsStr) -> io::Result<Vec<u16>> {
    let mut units: Vec<u16> = text.encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a NUL character is not allowed",
        ));
    }
    units.push(0);
    Ok(units)
}

fn create_process(command: &PtyCommand, console: HPCON) -> io::Result<(OwnedHandle, u32)> {
    let program = wide(command.program.as_os_str())?;
    let line = command_line(&command.program.to_string_lossy(), &command.args);
    let mut line = wide(std::ffi::OsStr::new(&line))?;
    let cwd = wide(command.cwd.as_os_str())?;
    let environment = environment_block(&command.env);
    let mut attributes = Attributes::new(console)?;

    // SAFETY: STARTUPINFOEXW is plain data for which zero is a valid value.
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    // Without this the child would use the server's own standard handles when
    // those are redirected, and bypass the console.
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
    startup.lpAttributeList = attributes.list();

    // SAFETY: PROCESS_INFORMATION is plain data.
    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: every string is NUL ended and outlives the call; `line` is
    // writable as CreateProcessW requires; the startup structure is extended.
    let created = unsafe {
        CreateProcessW(
            program.as_ptr(),
            line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            environment.as_ptr().cast(),
            cwd.as_ptr(),
            ptr::from_ref(&startup).cast(),
            &mut info,
        )
    };
    if created == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both handles are new and owned only here.
    let process = unsafe {
        drop(OwnedHandle::from_raw_handle(info.hThread as _));
        OwnedHandle::from_raw_handle(info.hProcess as _)
    };
    Ok((process, info.dwProcessId))
}

/// Where the output and the end go, until the end was passed on.
type Out = Arc<Mutex<Option<Box<dyn PtySink>>>>;

pub(super) fn spawn(
    command: PtyCommand,
    sink: Box<dyn PtySink>,
) -> io::Result<Arc<dyn PtyProcess>> {
    let (input_read, input_write) = pipe()?;
    let (output_read, output_write) = pipe()?;
    let mut console: HPCON = 0;
    // SAFETY: both handles are open pipe ends; `console` receives the result.
    let result = unsafe {
        CreatePseudoConsole(
            size(command.cols, command.rows),
            input_read.as_raw_handle() as HANDLE,
            output_write.as_raw_handle() as HANDLE,
            0,
            &mut console,
        )
    };
    if result < 0 {
        return Err(io::Error::other(format!(
            "cannot create a terminal (0x{result:08x})"
        )));
    }
    // The console has its own copies of these ends. Keeping them open here
    // would keep the output from ending.
    drop(input_read);
    drop(output_write);

    let (process, pid) = match create_process(&command, console) {
        Ok(created) => created,
        Err(error) => {
            // Closing may wait for the output to be read, so read it meanwhile.
            let mut output = File::from(output_read);
            let drain = thread::spawn(move || {
                let _ = io::copy(&mut output, &mut io::sink());
            });
            // SAFETY: the console was just created and is closed only here.
            unsafe { ClosePseudoConsole(console) };
            let _ = drain.join();
            return Err(error);
        }
    };

    let shared = Arc::new(Shared {
        console: Mutex::new(Some(console)),
        process,
        pid,
        ended: AtomicBool::new(false),
        last_output: AtomicU64::new(0),
        born: Instant::now(),
    });
    let out: Out = Arc::new(Mutex::new(Some(sink)));
    // Disconnected once the output has ended.
    let (reading_done, output_ended) = mpsc::channel::<()>();

    let reading = shared.clone();
    let to = out.clone();
    thread::Builder::new()
        .name(format!("pty-read-{pid}"))
        .spawn(move || {
            let _done = reading_done;
            let mut output = File::from(output_read);
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                match output.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        let now = reading.born.elapsed().as_millis() as u64;
                        reading.last_output.store(now, Ordering::SeqCst);
                        // After the end was reported, what still comes is dropped. It is
                        // still read, so that nothing waits for it.
                        if let Some(sink) = to.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                            sink.data(&buffer[..count]);
                        }
                    }
                }
            }
        })?;

    let waiting = shared.clone();
    thread::Builder::new()
        .name(format!("pty-wait-{pid}"))
        .spawn(move || {
            waiting.wait(INFINITE);
            let mut code = 1u32;
            // SAFETY: the process handle lives as long as `waiting`.
            unsafe { GetExitCodeProcess(waiting.handle(), &mut code) };
            waiting.ended.store(true, Ordering::SeqCst);
            // Let the console pass on what the program wrote last.
            let ended = Instant::now();
            loop {
                let last = waiting.last_output.load(Ordering::SeqCst);
                let now = waiting.born.elapsed().as_millis() as u64;
                if now.saturating_sub(last) >= DRAIN_QUIET.as_millis() as u64
                    || ended.elapsed() >= DRAIN_MAX
                {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            let closing = waiting.clone();
            thread::spawn(move || closing.close_console());
            // See the top of this file: it may not end.
            let _ = output_ended.recv_timeout(END_WAIT);
            let sink = out.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(mut sink) = sink {
                sink.exited(code as i32);
            }
        })?;

    let (input, queued) = mpsc::channel::<Vec<u8>>();
    let broken = Arc::new(AtomicBool::new(false));
    let failed = broken.clone();
    thread::Builder::new()
        .name(format!("pty-write-{pid}"))
        .spawn(move || {
            let mut writer = File::from(input_write);
            for bytes in queued {
                if writer
                    .write_all(&bytes)
                    .and_then(|()| writer.flush())
                    .is_err()
                {
                    failed.store(true, Ordering::SeqCst);
                    break;
                }
            }
        })?;

    Ok(Arc::new(ConPty {
        shared,
        input,
        broken,
        killing: AtomicBool::new(false),
    }))
}
