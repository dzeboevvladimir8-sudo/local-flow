//! Local Flow: voice dictation for Windows. Tap Ctrl+Win twice to start, once to finish.
#![windows_subsystem = "windows"]
mod app;
mod audio;
mod context;
mod flow;
mod homework;
mod schedule;
mod stt;

use std::{io::Write, path::PathBuf};
use windows::{core::w, Win32::{Foundation::*, System::Threading::CreateMutexW, UI::{HiDpi::*, Shell::SetCurrentProcessExplicitAppUserModelID}}};

// shortcut: data lives in the source checkout (same folder the Python version used); move to
// %APPDATA% if the exe is ever shipped on its own
pub fn data_dir() -> PathBuf { PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data") }

/// No console in a windows-subsystem app: messages go to data/log.txt.
pub fn log(msg: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(data_dir().join("log.txt")) {
        let _ = writeln!(f, "{} {msg}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
    }
}

fn main() {
    std::panic::set_hook(Box::new(|p| log(&format!("Crash: {p}"))));
    unsafe {
        // the mutex name matches the Python version, so the two never run side by side (two hooks paste twice)
        let _mutex = CreateMutexW(None, false, w!("LocalFlowSingleInstance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // already running (usually hidden in the tray): a shortcut click should show that window
            // shortcut: EnumWindows, not FindWindowW, which misses this window on Windows 11 26300 (seen 2026-12-14)
            use windows::Win32::UI::WindowsAndMessaging::*;
            unsafe extern "system" fn show(w: HWND, _: LPARAM) -> BOOL {
                let mut buf = [0u16; 32];
                let n = GetClassNameW(w, &mut buf) as usize;
                if String::from_utf16_lossy(&buf[..n]) != "LocalFlow" { return TRUE; }
                let _ = ShowWindow(w, SW_SHOW);
                let _ = ShowWindow(w, SW_RESTORE);
                let _ = SetForegroundWindow(w);
                FALSE
            }
            let _ = EnumWindows(Some(show), LPARAM(0));
            return;
        }
        // own taskbar identity; not the Python version's "LocalFlow.App", which Explorer had cached with a generic icon.
        // Must match System.AppUserModel.ID on the Start Menu shortcut, where the taskbar takes the icon from.
        let _ = SetCurrentProcessExplicitAppUserModelID(w!("LocalFlow.Rust"));
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        std::fs::create_dir_all(data_dir().join("notes")).ok();
        app::run(!std::env::args().any(|a| a == "--hidden"));
    }
}
