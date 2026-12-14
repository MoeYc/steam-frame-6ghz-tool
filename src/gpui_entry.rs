#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod diagnostics;
mod frame;
mod gpui_frame;
mod gpui_log;
mod gpui_state;
mod logs;
mod paths;
mod protocol;
mod service;
mod ssh_credentials;
mod ui_log;
mod windows_process;

use std::{os::windows::ffi::OsStrExt, ptr::{null, null_mut}, thread, time::{Duration, Instant}};
use windows_sys::core::{PCWSTR, w};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, ERROR_CANCELLED, GetLastError, HANDLE},
    System::Threading::CreateMutexW,
    UI::{Shell::{IsUserAnAdmin, ShellExecuteW},
        WindowsAndMessaging::{FindWindowW, FlashWindowEx, IsIconic, SetForegroundWindow, ShowWindow,
            FLASHWINFO, FLASHW_TRAY, SW_RESTORE, SW_SHOWNORMAL}},
};

const APP_NAME: &str = env!("CARGO_PKG_DESCRIPTION");
const GUI_MUTEX: &str = "Local\\SteamFrame6GHzToolGuiV1";
const DEMO_GUI_MUTEX: &str = "Local\\SteamFrame6GHzToolGuiDemoV1";

fn window_title(demo: bool) -> &'static str {
    GuiOptions { demo, portable_logs: false }.window_titles()[0]
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct GuiOptions {
    demo: bool,
    portable_logs: bool,
}

impl GuiOptions {
    fn parse(args: &[String]) -> Option<Self> {
        let mut options = Self::default();
        for arg in args {
            match arg.as_str() {
                "--demo" if !options.demo => options.demo = true,
                "--portable-logs" if !options.portable_logs => options.portable_logs = true,
                _ => return None,
            }
        }
        Some(options)
    }

    fn window_titles(self) -> [&'static str; 2] {
        // Earlier builds use the same mutex and can still own the running window.
        match (self.demo, self.portable_logs) {
            (false, false) => [APP_NAME, "Steam Frame 6GHz Tool"],
            (true, false) => [
                concat!(env!("CARGO_PKG_DESCRIPTION"), " (Demo)"),
                "Steam Frame 6GHz Tool (Demo)",
            ],
            (false, true) => [
                concat!(env!("CARGO_PKG_DESCRIPTION"), " (Portable Logs)"),
                "Steam Frame 6GHz Tool (Portable Logs)",
            ],
            (true, true) => [
                concat!(env!("CARGO_PKG_DESCRIPTION"), " (Demo, Portable Logs)"),
                "Steam Frame 6GHz Tool (Demo, Portable Logs)",
            ],
        }
    }

    fn elevation_parameters(self) -> PCWSTR {
        match (self.demo, self.portable_logs) {
            (false, false) => null(),
            (true, false) => w!("--demo"),
            (false, true) => w!("--portable-logs"),
            (true, true) => w!("--demo --portable-logs"),
        }
    }
}

struct GuiInstance(HANDLE);
impl GuiInstance {
    fn enter(name: &str) -> Result<Option<Self>, String> {
        let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        if handle.is_null() { return Err(format!("CreateMutexW: {}", unsafe { GetLastError() })); }
        let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        if exists {
            unsafe { CloseHandle(handle); }
            Ok(None)
        } else {
            Ok(Some(Self(handle)))
        }
    }
}
impl Drop for GuiInstance {
    fn drop(&mut self) { unsafe { CloseHandle(self.0); } }
}

fn activate_existing(options: GuiOptions, wait: bool) -> bool {
    let titles = options.window_titles().map(|title| {
        title.encode_utf16().chain(Some(0)).collect::<Vec<_>>()
    });
    let deadline = Instant::now() + if wait { Duration::from_secs(5) } else { Duration::ZERO };
    loop {
        let window = titles.iter()
            .map(|title| unsafe { FindWindowW(null(), title.as_ptr()) })
            .find(|window| !window.is_null());
        if let Some(window) = window {
            unsafe {
                if IsIconic(window) != 0 { ShowWindow(window, SW_RESTORE); }
                if SetForegroundWindow(window) == 0 {
                    let flash = FLASHWINFO { cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
                        hwnd: window, dwFlags: FLASHW_TRAY, uCount: 3, dwTimeout: 0 };
                    FlashWindowEx(&flash);
                }
            }
            return true;
        }
        if Instant::now() >= deadline { return false; }
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(not(test))]
fn worker_executable() -> std::io::Result<std::path::PathBuf> {
    std::env::current_exe()
}

#[cfg(test)]
fn worker_executable() -> std::io::Result<std::path::PathBuf> {
    use std::{io, path::PathBuf};

    let path = std::env::var_os("STEAM_FRAME_TEST_EXE")
        .map(PathBuf::from)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "Build the application with cargo build and set STEAM_FRAME_TEST_EXE to its .exe path",
            )
        })?;
    let path = path.canonicalize()?;
    if !path.is_file() || path == std::env::current_exe()?.canonicalize()? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "STEAM_FRAME_TEST_EXE must point to the built application",
        ));
    }
    Ok(path)
}

fn request_administrator(options: GuiOptions) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let path: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let parameters = options.elevation_parameters();
    let result = unsafe { ShellExecuteW(null_mut(), verb.as_ptr(), path.as_ptr(), parameters, null(), SW_SHOWNORMAL) };
    if result as isize > 32 { return Ok(()); }
    let error = unsafe { GetLastError() };
    if error == ERROR_CANCELLED { return Ok(()); }
    Err(format!("ShellExecuteW: {error}"))
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let [mode, rest @ ..] = args.as_slice()
        && mode == "--service-driver-worker"
    {
        if let Err(error) = service::driver_worker(rest) {
            use std::io::Write as _;
            let _ = writeln!(std::io::stderr(), "{error}");
            std::process::exit(1);
        }
        return;
    }
    if let [mode, rest @ ..] = args.as_slice() {
        let result = match mode.as_str() {
            "--driver-worker" => Some(backend::worker(rest)),
            "--frame-resolver" => Some(frame::resolver_worker(rest)),
            _ => None,
        };
        if let Some(result) = result {
            if let Err(error) = result {
                eprintln!("{error}");
                std::process::exit(1);
            }
            return;
        }
    }
    if args == ["--service"] {
        if service::dispatch().is_err() { std::process::exit(1); }
        return;
    }
    if args == ["--list"] {
        match backend::enumerate() {
            Ok(items) => for adapter in items {
                println!("{} | {} | {} | {:?}", adapter.id, adapter.name, adapter.pnp, adapter.compatibility);
            },
            Err(error) => { eprintln!("{error}"); std::process::exit(1); }
        }
        return;
    }
    let Some(options) = GuiOptions::parse(&args) else {
        rfd::MessageDialog::new().set_title("参数错误")
            .set_description("支持无参数启动、--demo 演示、--portable-logs 将桌面日志写到 exe 旁、--list 只读枚举。--service 由 Windows 服务管理器调用。")
            .show();
        return;
    };
    let [title, _] = options.window_titles();
    if unsafe { IsUserAnAdmin() } == 0 {
        if activate_existing(options, false) { return; }
        if let Err(error) = request_administrator(options) {
            rfd::MessageDialog::new().set_title(title)
                .set_description(format!("无法申请管理员权限: {error}"))
                .show();
        }
        return;
    }
    let _instance = match GuiInstance::enter(if options.demo { DEMO_GUI_MUTEX } else { GUI_MUTEX }) {
        Ok(Some(instance)) => instance,
        Ok(None) => {
            let other = GuiOptions { portable_logs: !options.portable_logs, ..options };
            if activate_existing(options, false) {
                return;
            }
            if activate_existing(other, false) {
                rfd::MessageDialog::new().set_title(title)
                    .set_description("请先关闭当前窗口，再切换日志存放模式。")
                    .show();
            } else if !activate_existing(options, true) {
                rfd::MessageDialog::new().set_title(title)
                    .set_description("程序已在运行，但未找到它的窗口。")
                    .show();
            }
            return;
        }
        Err(error) => {
            rfd::MessageDialog::new().set_title(title)
                .set_description(format!("无法检查程序是否已在运行: {error}"))
                .show();
            return;
        }
    };
    gpui_state::open(options.demo, options.portable_logs, title);
}

#[cfg(test)]
mod startup_tests {
    use super::{GuiInstance, GuiOptions};

    #[test]
    fn portable_logging_is_opt_in_and_can_be_combined_with_demo() {
        let parse = |args: &[&str]| GuiOptions::parse(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>());
        assert_eq!(parse(&[]), Some(GuiOptions::default()));
        assert_eq!(parse(&["--portable-logs"]), Some(GuiOptions { demo: false, portable_logs: true }));
        assert_eq!(parse(&["--portable-logs", "--demo"]), Some(GuiOptions { demo: true, portable_logs: true }));
        assert!(parse(&["--portable-logs", "--service"]).is_none());
        assert!(parse(&["--portable-logs", "--portable-logs"]).is_none());
    }

    #[test]
    fn only_one_gui_instance_can_hold_the_name() {
        let name = format!("Local\\SteamFrameGuiTest{}", std::process::id());
        let first = GuiInstance::enter(&name).unwrap().expect("first instance");
        assert!(GuiInstance::enter(&name).unwrap().is_none());
        drop(first);
        assert!(GuiInstance::enter(&name).unwrap().is_some());
    }
}
