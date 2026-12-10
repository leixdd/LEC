// Windows: a GUI-subsystem exe, so double-clicking it opens no console window next to the app
// (and closing that console can no longer kill it). See `attach_parent_console` for the CLI.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    #[cfg(windows)]
    attach_parent_console();
    if std::env::args().any(|a| a == "--mcp") {
        return local_email_client::mcp::serve();
    }
    // Linux: the Wayland app_id / X11 WM_CLASS, matching local-email-client.desktop.
    #[cfg(target_os = "linux")]
    rune::set_app_id("local-email-client");
    local_email_client::app().run();
}

/// A GUI-subsystem process starts without a console, so `local-email-client --help` (or
/// `--scene ... --tree`, whose rune messages go to stdout and stderr) typed in a terminal would
/// print nothing. With arguments, and only while stdout and stderr are both unset, this attaches
/// to the console of the terminal that started it and points them at it. Pipes and files (an MCP
/// client, the tests, a redirect) are already set and stay as they are; a double-click has no
/// arguments and no parent console.
#[cfg(windows)]
fn attach_parent_console() {
    use std::os::windows::io::IntoRawHandle;
    type Handle = *mut std::ffi::c_void;
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    // Declared here rather than through windows-sys: its Console feature would rebuild rune.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(process: u32) -> i32;
        fn GetStdHandle(which: u32) -> Handle;
        fn SetStdHandle(which: u32, handle: Handle) -> i32;
    }
    if std::env::args_os().len() < 2 {
        return;
    }
    // INVALID_HANDLE_VALUE is -1.
    let unset = |h: Handle| h.is_null() || h as isize == -1;
    // SAFETY: GetStdHandle only reads this process's standard handles.
    let std_handle = |which| unsafe { GetStdHandle(which) };
    if !unset(std_handle(STD_OUTPUT_HANDLE)) || !unset(std_handle(STD_ERROR_HANDLE)) {
        return;
    }
    // SAFETY: plain Win32 call; it fails (and changes nothing) when there is no parent console.
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } == 0 {
        return;
    }
    let Ok(console) = std::fs::OpenOptions::new().read(true).write(true).open("CONOUT$") else { return };
    // Kept open for the rest of the process: both standard handles may point at it.
    let out = console.into_raw_handle();
    for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        if unset(std_handle(which)) {
            // SAFETY: `out` is a valid console handle that is never closed.
            unsafe { SetStdHandle(which, out) };
        }
    }
}
