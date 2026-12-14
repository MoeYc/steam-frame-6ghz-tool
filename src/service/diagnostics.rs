use super::report_event;
use crate::{backend, logs};
use std::{
    backtrace::Backtrace,
    fs::File,
    io::Write,
    path::PathBuf,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
};
use windows_sys::Win32::{
    Foundation::FILETIME,
    System::Threading::{GetCurrentProcess, GetCurrentThreadId, GetProcessTimes},
};

#[repr(u8)]
#[derive(Clone, Copy)]
pub(crate) enum Stage {
    Startup,
    Enumerate,
    CheckDevice,
    AwaitPermit,
    PermitSent,
    DriverWrite,
    Readback,
    Recovery,
    Shutdown,
}

struct Context {
    dir: PathBuf,
    _directory: File,
    run_id: String,
    parent_pid: u32,
    role: &'static str,
}

static CONTEXT: OnceLock<Context> = OnceLock::new();
static STARTED: OnceLock<u64> = OnceLock::new();
static STAGE: AtomicU8 = AtomicU8::new(Stage::Startup as u8);
static RECORDED: AtomicBool = AtomicBool::new(false);

fn process_started() -> u64 {
    *STARTED.get_or_init(|| {
        let mut start = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        unsafe { GetProcessTimes(GetCurrentProcess(), &mut start, &mut exit, &mut kernel, &mut user) };
        u64::from(start.dwHighDateTime) << 32 | u64::from(start.dwLowDateTime)
    })
}

pub(super) fn run_id() -> String {
    format!("{}-{}", std::process::id(), process_started())
}

pub(super) fn set_context(dir: PathBuf, directory: File, run_id: String, parent_pid: u32, role: &'static str) {
    let _ = CONTEXT.set(Context { dir, _directory: directory, run_id, parent_pid, role });
}

pub(crate) fn stage(stage: Stage) {
    STAGE.store(stage as u8, Ordering::Relaxed);
}

fn current_stage() -> &'static str {
    match STAGE.load(Ordering::Relaxed) {
        1 => "enumerate",
        2 => "check-device",
        3 => "await-permit",
        4 => "permit-sent",
        5 => "driver-write",
        6 => "readback",
        7 => "recovery",
        8 => "shutdown",
        _ => "startup",
    }
}

pub(super) fn install_hook(role: &'static str) {
    let started = process_started();
    std::panic::set_hook(Box::new(move |panic| {
        if RECORDED.swap(true, Ordering::Relaxed) {
            return;
        }
        let context = CONTEXT.get();
        let thread = std::thread::current();
        let (file, line, column) = panic.location().map_or(("", 0, 0), |location|
            (location.file(), location.line(), location.column()));
        let message = panic.payload().downcast_ref::<&str>().copied()
            .or_else(|| panic.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("<non-string panic>");
        let message: String = message.chars().take(2048).collect();
        let record = format!(
            "[{}] panic role={} run={} pid={} started={started:#018x} parent_pid={} tid={} thread={:?} version={} commit={} stage={} at={file}:{line}:{column} message={message:?}",
            backend::timestamp(), context.map_or(role, |item| item.role),
            context.map_or("", |item| &item.run_id), std::process::id(),
            context.map_or(0, |item| item.parent_pid), unsafe { GetCurrentThreadId() }, thread.name(),
            env!("CARGO_PKG_VERSION"), option_env!("STEAM_FRAME_BUILD_COMMIT").unwrap_or("unknown"), current_stage(),
        );
        if let Some(mut output) = context.and_then(|item| logs::new_service_panic_file(&item.dir).ok())
            && writeln!(output, "{record}").and_then(|()| output.sync_data()).is_ok()
        {
            // The first record is durable even if symbol resolution cannot finish.
            let _ = writeln!(output, "{}", Backtrace::force_capture());
            let _ = output.sync_data();
        } else {
            report_event(&record);
        }
    }));
}
