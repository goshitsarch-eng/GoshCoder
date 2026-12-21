//! Child processes and the terminal GoshCoder draws on.
//!
//! On Windows a child started the ordinary way shares its parent's console,
//! whatever its standard streams are redirected to. A program that sets
//! console modes for itself (PowerShell does) then changes them for the
//! interface too: with virtual-terminal processing switched off, the colour
//! codes the interface writes appear as text. Two things keep that from
//! happening: children that only produce output get a console of their own,
//! without a window ([`detach_console`]), and the interface puts its own
//! console's output mode back when it finds it changed
//! ([`restore_console_output`]).

use std::process::Command;

/// `CREATE_NO_WINDOW`: the child gets a new console that has no window,
/// instead of this process's.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A command line for the platform's shell, as the user wrote it. `cmd.exe`
/// does not read the escapes `Command` puts before quotation marks, so there
/// the line is handed over as it is.
pub fn shell_command(line: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        let mut command = Command::new("cmd.exe");
        command
            .args(["/d", "/s", "/c"])
            .raw_arg(format!("\"{line}\""));
        command
    }
    #[cfg(not(windows))]
    {
        let mut command = Command::new("sh");
        command.args(["-c", line]);
        command
    }
}

/// Keeps a child whose output is captured off this process's console. A
/// no-op where consoles are not shared this way.
pub fn detach_console(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Turns virtual-terminal processing back on for this process's console
/// output, if something turned it off. Returns whether it had to, in which
/// case what is on the screen may be damaged and should be drawn again.
#[cfg(windows)]
pub fn restore_console_output() -> bool {
    use std::ffi::c_void;

    // `(DWORD)-11` and `(DWORD)-12`.
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;
    const ENABLE_PROCESSED_OUTPUT: u32 = 0x0001;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

    unsafe extern "system" {
        fn GetStdHandle(std_handle: u32) -> *mut c_void;
        fn GetConsoleMode(console: *mut c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(console: *mut c_void, mode: u32) -> i32;
    }

    let mut restored = false;
    for which in [STD_ERROR_HANDLE, STD_OUTPUT_HANDLE] {
        // SAFETY: Win32 calls on this process's own standard handles, with a
        // valid pointer to a local for the mode. A handle that is missing or
        // is not a console makes `GetConsoleMode` fail, which is checked
        // before anything is set.
        unsafe {
            let handle = GetStdHandle(which);
            if handle.is_null() || handle as isize == -1 {
                continue;
            }
            let mut mode = 0u32;
            if GetConsoleMode(handle, &mut mode) == 0 {
                continue;
            }
            let wanted = mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
            if wanted != mode && SetConsoleMode(handle, wanted) != 0 {
                restored = true;
            }
        }
    }
    restored
}

/// Elsewhere a child cannot change the modes of a terminal it was not given.
#[cfg(not(windows))]
pub const fn restore_console_output() -> bool {
    false
}

/// Isolates a child process in its own process group (on Unix) so cancellation
/// or timeout can terminate the entire descendant process tree without affecting
/// GoshCoder's own process group (N09, W01, R5-05).
pub fn isolate_process_group(command: &mut Command) -> &mut Command {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
}

/// RAII handle owning a spawned subprocess tree across its full lifetime (R5-05).
/// - On Windows: attaches the child to a Win32 Job Object configured with
///   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so `terminate_tree` and `Drop` kill
///   the entire descendant tree atomically in the kernel without spawning
///   `taskkill` or targeting a potentially reused PID.
/// - On Unix: tracks the isolated process group ID (`pgid = child.id()`) and
///   signals ONLY `-pgid` (NEVER `+pid` after reap, eliminating reused-PID risk).
pub struct ProcessTreeGuard {
    #[cfg(unix)]
    pgid: i32,
    #[cfg(windows)]
    job: *mut std::ffi::c_void,
    terminated: bool,
}

#[cfg(windows)]
unsafe impl Send for ProcessTreeGuard {}

impl ProcessTreeGuard {
    /// Spawns `cmd` with guaranteed pre-descendant process-tree containment (R6-19):
    /// - On Unix: configures an isolated process group (`setsid`/`setpgid`) before `exec`
    ///   and attaches `-pgid` cleanup.
    /// - On Windows: creates a `KILL_ON_JOB_CLOSE` Job Object FIRST, spawns the child
    ///   with `CREATE_SUSPENDED | CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP` so ZERO
    ///   user code or descendant processes can start prior to containment, assigns the
    ///   child to the Job Object, and resumes its primary thread — surfacing any
    ///   containment failure as `Err(...)` and killing the suspended child cleanly!
    pub fn spawn_contained(cmd: &mut Command) -> Result<(std::process::Child, Self), String> {
        #[cfg(unix)]
        {
            isolate_process_group(cmd);
            let child = cmd
                .spawn()
                .map_err(|e| format!("failed to spawn process: {e}"))?;
            let guard = Self::attach(&child);
            Ok((child, guard))
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const CREATE_SUSPENDED: u32 = 0x0000_0004;
            let job = create_kill_on_close_job().ok_or_else(|| {
                "failed to create Windows Job Object for process containment".to_owned()
            })?;
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED);
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    close_win_handle(job);
                    return Err(format!("failed to spawn contained process: {e}"));
                }
            };
            if !assign_child_to_job(job, &child) {
                let _ = child.kill();
                let _ = child.wait();
                close_win_handle(job);
                return Err("failed to assign spawned process to Windows Job Object".to_owned());
            }
            if !resume_suspended_process_threads(child.id()) {
                terminate_win_job(job);
                let _ = child.kill();
                let _ = child.wait();
                close_win_handle(job);
                return Err(
                    "failed to resume contained Windows process after Job assignment".to_owned(),
                );
            }
            Ok((
                child,
                Self {
                    job,
                    terminated: false,
                },
            ))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let child = cmd
                .spawn()
                .map_err(|e| format!("failed to spawn process: {e}"))?;
            Ok((child, Self { terminated: false }))
        }
    }

    pub fn attach(child: &std::process::Child) -> Self {
        #[cfg(unix)]
        {
            let pgid = i32::try_from(child.id()).unwrap_or(0);
            Self {
                pgid,
                terminated: false,
            }
        }
        #[cfg(windows)]
        {
            let job = create_and_assign_kill_on_close_job(child);
            Self {
                job,
                terminated: false,
            }
        }
    }

    /// Terminates any remaining descendant processes without signaling an individual
    /// potentially-reaped PID (R5-05).
    pub fn terminate_descendants(&mut self) {
        if self.terminated {
            return;
        }
        self.terminated = true;
        #[cfg(unix)]
        {
            if self.pgid > 0 {
                const SIGKILL: i32 = 9;
                unsafe extern "C" {
                    fn kill(pid: i32, signal: i32) -> i32;
                }
                // SAFETY: `self.pgid` is an isolated process group created by
                // `isolate_process_group`; signaling `-pgid` only reaches members
                // of that process group (never an unrelated reused individual PID).
                unsafe {
                    let _ = kill(-self.pgid, SIGKILL);
                }
            }
        }
        #[cfg(windows)]
        {
            if !self.job.is_null() {
                unsafe extern "system" {
                    fn TerminateJobObject(job: *mut std::ffi::c_void, exit_code: u32) -> i32;
                }
                unsafe {
                    let _ = TerminateJobObject(self.job, 1);
                }
            }
        }
    }

    /// Terminates the spawned child AND its entire descendant tree, then reaps the child.
    pub fn terminate_tree(&mut self, child: &mut std::process::Child) {
        self.terminate_descendants();
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Marks the child and its descendants as cleanly completed so `Drop` releases
    /// ownership without sending spurious kill signals.
    pub fn mark_clean_exit(&mut self) {
        self.terminated = true;
    }
}

impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        if !self.terminated {
            self.terminate_descendants();
        }
        #[cfg(windows)]
        {
            if !self.job.is_null() {
                unsafe extern "system" {
                    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
                }
                unsafe {
                    let _ = CloseHandle(self.job);
                }
                self.job = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(windows)]
fn close_win_handle(handle: *mut std::ffi::c_void) {
    if !handle.is_null() {
        unsafe extern "system" {
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }
        unsafe {
            let _ = CloseHandle(handle);
        }
    }
}

#[cfg(windows)]
fn terminate_win_job(job: *mut std::ffi::c_void) {
    if !job.is_null() {
        unsafe extern "system" {
            fn TerminateJobObject(job: *mut std::ffi::c_void, exit_code: u32) -> i32;
        }
        unsafe {
            let _ = TerminateJobObject(job, 1);
        }
    }
}

#[cfg(windows)]
fn create_kill_on_close_job() -> Option<*mut std::ffi::c_void> {
    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;

    unsafe extern "system" {
        fn CreateJobObjectW(
            attrs: *mut std::ffi::c_void,
            name: *const u16,
        ) -> *mut std::ffi::c_void;
        fn SetInformationJobObject(
            job: *mut std::ffi::c_void,
            info_class: u32,
            info: *const std::ffi::c_void,
            info_len: u32,
        ) -> i32;
    }

    unsafe {
        let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut info: JobObjectExtendedLimitInformation = std::mem::zeroed();
        info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok_set = SetInformationJobObject(
            job,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
            (&info as *const JobObjectExtendedLimitInformation).cast(),
            std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
        );
        if ok_set == 0 {
            close_win_handle(job);
            return None;
        }
        Some(job)
    }
}

#[cfg(windows)]
fn assign_child_to_job(job: *mut std::ffi::c_void, child: &std::process::Child) -> bool {
    use std::os::windows::io::AsRawHandle;
    unsafe extern "system" {
        fn AssignProcessToJobObject(
            job: *mut std::ffi::c_void,
            process: *mut std::ffi::c_void,
        ) -> i32;
    }
    unsafe { AssignProcessToJobObject(job, child.as_raw_handle().cast()) != 0 }
}

#[cfg(windows)]
fn resume_suspended_process_threads(pid: u32) -> bool {
    #[repr(C)]
    struct ThreadEntry32 {
        dw_size: u32,
        cnt_usage: u32,
        th32_thread_id: u32,
        th32_owner_process_id: u32,
        tp_base_pri: i32,
        tp_delta_pri: i32,
        dw_flags: u32,
    }
    const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
    const THREAD_SUSPEND_RESUME: u32 = 0x0002;
    const INVALID_HANDLE_VALUE: isize = -1;

    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> *mut std::ffi::c_void;
        fn Thread32First(snapshot: *mut std::ffi::c_void, lpte: *mut ThreadEntry32) -> i32;
        fn Thread32Next(snapshot: *mut std::ffi::c_void, lpte: *mut ThreadEntry32) -> i32;
        fn OpenThread(desired_access: u32, inherit: i32, thread_id: u32) -> *mut std::ffi::c_void;
        fn ResumeThread(thread: *mut std::ffi::c_void) -> u32;
    }

    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snap.is_null() || snap as isize == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut te: ThreadEntry32 = std::mem::zeroed();
        te.dw_size = std::mem::size_of::<ThreadEntry32>() as u32;
        let mut resumed_any = false;
        if Thread32First(snap, &mut te) != 0 {
            loop {
                if te.th32_owner_process_id == pid {
                    let h_thread = OpenThread(THREAD_SUSPEND_RESUME, 0, te.th32_thread_id);
                    if !h_thread.is_null() {
                        if ResumeThread(h_thread) != u32::MAX {
                            resumed_any = true;
                        }
                        close_win_handle(h_thread);
                    }
                }
                if Thread32Next(snap, &mut te) == 0 {
                    break;
                }
            }
        }
        close_win_handle(snap);
        resumed_any
    }
}

#[cfg(windows)]
fn create_and_assign_kill_on_close_job(child: &std::process::Child) -> *mut std::ffi::c_void {
    let Some(job) = create_kill_on_close_job() else {
        return std::ptr::null_mut();
    };
    if !assign_child_to_job(job, child) {
        close_win_handle(job);
        return std::ptr::null_mut();
    }
    job
}

/// Global supervisor pool for any background reader/probe worker thread that has
/// not yet exited when its caller's bounded wait expires, ensuring unfinished
/// handles are never silently detached without supervision (R7-22).
fn retiring_workers() -> &'static std::sync::Mutex<Vec<std::thread::JoinHandle<()>>> {
    static POOL: std::sync::OnceLock<std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>> =
        std::sync::OnceLock::new();
    POOL.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// Reaps all finished handles from the supervised retiring-worker pool and returns
/// how many workers are still running.
pub fn reap_retiring_workers() -> usize {
    let mut pool = retiring_workers().lock().unwrap_or_else(|e| e.into_inner());
    let mut still_running = Vec::new();
    for handle in pool.drain(..) {
        if handle.is_finished() {
            let _ = handle.join();
        } else {
            still_running.push(handle);
        }
    }
    let remaining = still_running.len();
    *pool = still_running;
    remaining
}

/// Parks an unfinished worker handle in the supervised retiring pool so it is
/// joined deterministically upon completion rather than dropped/detached untracked.
pub fn park_retiring_worker(handle: std::thread::JoinHandle<()>) {
    if handle.is_finished() {
        let _ = handle.join();
        return;
    }
    let _ = reap_retiring_workers();
    let mut pool = retiring_workers().lock().unwrap_or_else(|e| e.into_inner());
    pool.push(handle);
}

/// Waits up to `max_wait` for supervised retiring workers to exit and joins them.
/// Returns the number of workers still active when the wait elapses.
pub fn drain_retiring_workers(max_wait: std::time::Duration) -> usize {
    let deadline = std::time::Instant::now() + max_wait;
    loop {
        let remaining = reap_retiring_workers();
        if remaining == 0 || std::time::Instant::now() >= deadline {
            return remaining;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Interruptibly reads a child process pipe (`ChildStdout` / `ChildStderr`),
/// checking `cancel` periodically via OS readiness polling (`poll` on Unix,
/// `PeekNamedPipe` on Windows) so reader threads exit promptly on cancellation
/// even if a descendant kept the pipe open (R7-22).
///
/// When `error_on_overflow` is true, exceeding `max_bytes` returns an error;
/// otherwise output is cleanly capped at `max_bytes`.
#[cfg(unix)]
pub fn read_pipe_interruptible<R: std::io::Read + std::os::unix::io::AsRawFd>(
    mut pipe: R,
    max_bytes: usize,
    error_on_overflow: bool,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Vec<u8>, String> {
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    const POLLIN: i16 = 0x0001;

    unsafe extern "C" {
        fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
    }

    let fd = pipe.as_raw_fd();
    read_pipe_poll_loop(&mut pipe, max_bytes, error_on_overflow, cancel, || {
        let mut pfd = PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        let rc = unsafe { poll(&mut pfd as *mut PollFd, 1, 20) };
        if rc == 0 {
            return Ok(None);
        }
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                return Ok(None);
            }
            return Err(format!("pipe poll error: {err}"));
        }
        Ok(Some(pfd.revents))
    })
}

/// R9-16: Production Unix poll/read draining loop parameterized by `poll_next` so both
/// real `poll(2)` execution AND deterministic combined-event (`POLLIN | POLLERR`) reader-loop
/// injection tests exercise the exact same code path!
#[cfg(any(unix, test))]
pub(crate) fn read_pipe_poll_loop<R: std::io::Read>(
    pipe: &mut R,
    max_bytes: usize,
    error_on_overflow: bool,
    cancel: &std::sync::atomic::AtomicBool,
    mut poll_next: impl FnMut() -> Result<Option<i16>, String>,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    // R9-16: Latch POLLERR when paired with POLLIN so available bytes are drained cleanly
    // AND the error condition is STILL propagated once draining finishes (never returning Ok!).
    let mut saw_poll_err = false;
    loop {
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(buf);
        }
        let Some(revents) = poll_next()? else {
            continue;
        };
        if classify_unix_poll_revents(revents, &mut saw_poll_err)? {
            match pipe.read(&mut chunk) {
                Ok(0) => {
                    if saw_poll_err {
                        return Err("pipe poll reported POLLERR during read".to_owned());
                    }
                    break;
                }
                Ok(n) => {
                    if buf.len().saturating_add(n) > max_bytes {
                        if error_on_overflow {
                            return Err(format!(
                                "subprocess output exceeded {max_bytes}-byte safety cap"
                            ));
                        }
                        let take = max_bytes.saturating_sub(buf.len());
                        buf.extend_from_slice(&chunk[..take]);
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(format!("pipe read error: {err}")),
            }
        }
    }
    if saw_poll_err {
        return Err("pipe poll reported POLLERR during read".to_owned());
    }
    Ok(buf)
}

/// R9-16: Pure Unix `poll(2)` revents classifier shared by `read_pipe_interruptible` and
/// deterministic combined-event tests (`POLLERR | POLLIN`, `POLLNVAL`, `POLLERR` alone).
#[cfg(any(unix, test))]
pub(crate) fn classify_unix_poll_revents(
    revents: i16,
    saw_poll_err: &mut bool,
) -> Result<bool, String> {
    const POLLIN: i16 = 0x0001;
    const POLLERR: i16 = 0x0008;
    const POLLHUP: i16 = 0x0010;
    const POLLNVAL: i16 = 0x0020;

    if (revents & POLLNVAL) != 0 {
        return Err("pipe poll returned POLLNVAL (invalid file descriptor)".to_owned());
    }
    if (revents & POLLERR) != 0 {
        *saw_poll_err = true;
        if (revents & POLLIN) == 0 {
            return Err("pipe poll returned POLLERR without readable data".to_owned());
        }
    }
    Ok((revents & (POLLIN | POLLHUP | POLLERR)) != 0)
}

/// Windows `PeekNamedPipe` error codes that mean the writer closed its end:
/// `ERROR_BROKEN_PIPE` (109) and `ERROR_PIPE_NOT_CONNECTED` (233) are normal EOF.
#[cfg(windows)]
fn is_windows_pipe_eof_code(raw_os_error: Option<i32>) -> bool {
    const ERROR_BROKEN_PIPE: i32 = 109;
    const ERROR_PIPE_NOT_CONNECTED: i32 = 233;
    matches!(
        raw_os_error,
        Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED)
    )
}

#[cfg(windows)]
pub fn read_pipe_interruptible<R: std::io::Read + std::os::windows::io::AsRawHandle>(
    mut pipe: R,
    max_bytes: usize,
    error_on_overflow: bool,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Vec<u8>, String> {
    use std::ffi::c_void;
    unsafe extern "system" {
        fn PeekNamedPipe(
            named_pipe: *mut c_void,
            buffer: *mut c_void,
            buffer_size: u32,
            bytes_read: *mut u32,
            total_bytes_avail: *mut u32,
            bytes_left_this_message: *mut u32,
        ) -> i32;
    }

    let handle = pipe.as_raw_handle();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(buf);
        }
        let mut avail: u32 = 0;
        let ok = unsafe {
            PeekNamedPipe(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut avail,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if is_windows_pipe_eof_code(err.raw_os_error()) {
                break;
            }
            return Err(format!("PeekNamedPipe error: {err}"));
        }
        if avail == 0 {
            std::thread::sleep(std::time::Duration::from_millis(15));
            continue;
        }
        let to_read = (avail as usize).min(chunk.len());
        match pipe.read(&mut chunk[..to_read]) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len().saturating_add(n) > max_bytes {
                    if error_on_overflow {
                        return Err(format!(
                            "subprocess output exceeded {max_bytes}-byte safety cap"
                        ));
                    }
                    let take = max_bytes.saturating_sub(buf.len());
                    buf.extend_from_slice(&chunk[..take]);
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("pipe read error: {err}")),
        }
    }
    Ok(buf)
}

/// Waits up to `max_wait` for a pair of subprocess pipe-reader threads (signaling via
/// channels) to finish and joins them cleanly, supervising any still-exiting handle
/// rather than detaching it untracked (R6-19, R7-22).
pub fn join_readers_bounded<T1, T2>(
    rx1: &std::sync::mpsc::Receiver<T1>,
    rx2: &std::sync::mpsc::Receiver<T2>,
    h1: std::thread::JoinHandle<()>,
    h2: std::thread::JoinHandle<()>,
    max_wait: std::time::Duration,
) -> (bool, bool) {
    let _ = reap_retiring_workers();
    let deadline = std::time::Instant::now() + max_wait;
    let mut done1 = false;
    let mut done2 = false;
    while (!done1 || !done2) && std::time::Instant::now() < deadline {
        if !done1 {
            match rx1.try_recv() {
                Ok(_) | Err(std::sync::mpsc::TryRecvError::Disconnected) => done1 = true,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
            if !done1 && h1.is_finished() {
                done1 = true;
            }
        }
        if !done2 {
            match rx2.try_recv() {
                Ok(_) | Err(std::sync::mpsc::TryRecvError::Disconnected) => done2 = true,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
            if !done2 && h2.is_finished() {
                done2 = true;
            }
        }
        if !done1 || !done2 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    if done1 {
        let _ = h1.join();
    } else {
        park_retiring_worker(h1);
    }
    if done2 {
        let _ = h2.join();
    } else {
        park_retiring_worker(h2);
    }
    (done1, done2)
}

/// Terminates a spawned child AND its entire descendant tree, then reaps the child.
pub fn kill_process_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        if let Ok(pgid) = i32::try_from(child.id())
            && pgid > 0
        {
            const SIGKILL: i32 = 9;
            unsafe extern "C" {
                fn kill(pid: i32, signal: i32) -> i32;
            }
            unsafe {
                let _ = kill(-pgid, SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Asks a child to stop what it is doing the way Ctrl+C would (`SIGINT`),
/// leaving it running. `false` where that cannot be asked of a process that
/// has no console of ours, as on Windows: the caller ends it instead.
pub fn interrupt(process_id: u32) -> bool {
    #[cfg(unix)]
    {
        const SIGINT: i32 = 2;
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        // SAFETY: kill(2) takes two plain integers and has no memory
        // preconditions; a stale pid only yields ESRCH.
        i32::try_from(process_id).is_ok_and(|pid| pid > 0 && unsafe { kill(pid, SIGINT) } == 0)
    }
    #[cfg(not(unix))]
    {
        let _ = process_id;
        false
    }
}
