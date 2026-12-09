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
