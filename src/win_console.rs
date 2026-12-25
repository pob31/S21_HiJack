//! A console for the command-line modes on Windows.
//!
//! Release builds are marked as a GUI program (see `main.rs`), and Windows
//! gives those no console: `--help`, `--dump-session` and errors printed to
//! nowhere, and a headless daemon never got Ctrl+C (audit x-gaps-8). Not for
//! the GUI: attached to the terminal it was started from, it would be closed by
//! a Ctrl+C typed there or by closing that terminal.

use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_UNKNOWN, GetFileType};
use windows_sys::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AllocConsole, AttachConsole, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
    GetConsoleMode, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    SetConsoleMode, SetStdHandle,
};

/// Use the console of the terminal this was started from. When there is none
/// (a shortcut, Explorer) and `open_own`, open a window. A debug build has its
/// console already, and both calls then change nothing.
pub fn attach(open_own: bool) {
    const STREAMS: [u32; 3] = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];
    // SAFETY: plain Win32 calls on this process's own standard handles; every
    // failure (null or invalid handle, no parent console) is a return value.
    unsafe {
        // Output redirected to a file or pipe stays redirected.
        let redirected = STREAMS.map(|stream| {
            let handle = GetStdHandle(stream);
            (GetFileType(handle) != FILE_TYPE_UNKNOWN).then_some(handle)
        });
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 && open_own {
            AllocConsole();
        }
        for (stream, handle) in STREAMS.into_iter().zip(redirected) {
            if let Some(handle) = handle {
                SetStdHandle(stream, handle);
            }
        }
        // The log lines are coloured with escape codes.
        let out = GetStdHandle(STD_OUTPUT_HANDLE);
        let mut mode = 0;
        if GetConsoleMode(out, &mut mode) != 0 {
            SetConsoleMode(out, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
        }
    }
}
