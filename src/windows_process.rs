//! Windows child processes with bounded capture and kill-on-close process trees.
use std::{
    ffi::{OsStr, c_void},
    fs::File,
    io::{self, ErrorKind},
    os::windows::{ffi::OsStrExt, io::{AsRawHandle, FromRawHandle}},
    path::Path,
    ptr::{null, null_mut},
    sync::{Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_INVALID_PARAMETER,
        ERROR_NO_DATA, ERROR_NO_MORE_FILES, FILETIME, HANDLE, HANDLE_FLAG_INHERIT,
        INVALID_HANDLE_VALUE, SetHandleInformation, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::SECURITY_ATTRIBUTES,
    Storage::FileSystem::ReadFile,
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        JobObjects::*,
        Pipes::{CreatePipe, PeekNamedPipe},
        Threading::*,
    },
};

const POLL: Duration = Duration::from_millis(10);
const CLEANUP: Duration = Duration::from_millis(250);
pub(crate) const WATCH_SERVICE_PARENT: &str = "--watch-service-parent";

struct ServiceParent {
    process: File,
    child_creation: Mutex<()>,
}

static SERVICE_PARENT: OnceLock<ServiceParent> = OnceLock::new();

pub(crate) fn watch_service_parent(pid: u32, started: u64) -> io::Result<()> {
    let current = unsafe { GetCurrentProcess() };
    if !in_job(current)? {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "服务辅助进程不在受控 Job 中"));
    }
    let parent = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if parent.is_null() {
        return Err(io::Error::last_os_error());
    }
    let parent = Handle(parent);
    if creation_time(parent.0)? != started {
        return Err(io::Error::new(ErrorKind::NotFound, "服务父进程已更换"));
    }
    check_parent_alive(parent.0)?;
    let child_started = creation_time(current)?;
    let parent = SERVICE_PARENT.get_or_init(|| ServiceParent {
        process: parent.into_file(),
        child_creation: Mutex::new(()),
    });
    thread::Builder::new().name("service-parent-watch".into()).spawn(move || {
        let _ = unsafe { WaitForSingleObject(parent.process.as_raw_handle(), u32::MAX) };
        // No new CIM child may be created after this point. A restricted host
        // Job can keep us alive after the service has exited.
        let _creation = parent.child_creation.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = reap_children(std::process::id(), child_started, Instant::now() + CLEANUP);
        unsafe { TerminateProcess(GetCurrentProcess(), 1) };
        std::process::exit(1);
    })?;
    Ok(())
}

fn check_parent_alive(process: HANDLE) -> io::Result<()> {
    match unsafe { WaitForSingleObject(process, 0) } {
        WAIT_TIMEOUT => Ok(()),
        WAIT_FAILED => Err(io::Error::last_os_error()),
        _ => Err(io::Error::new(ErrorKind::BrokenPipe, "服务父进程已退出")),
    }
}

pub(crate) fn check_service_parent() -> io::Result<()> {
    if let Some(parent) = SERVICE_PARENT.get() {
        check_parent_alive(parent.process.as_raw_handle())?;
    }
    Ok(())
}

struct Handle(HANDLE);
impl Handle {
    fn into_file(self) -> File {
        let handle = self.0;
        std::mem::forget(self);
        unsafe { File::from_raw_handle(handle) }
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn pipe(child_reads: bool) -> io::Result<(Handle, Handle)> {
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        bInheritHandle: 1,
        ..Default::default()
    };
    let (mut read, mut write) = (null_mut(), null_mut());
    check(unsafe { CreatePipe(&mut read, &mut write, &security, 0) })?;
    let (read, write) = (Handle(read), Handle(write));
    let (parent, child) = if child_reads {
        (write, read)
    } else {
        (read, write)
    };
    check(unsafe { SetHandleInformation(parent.0, HANDLE_FLAG_INHERIT, 0) })?;
    Ok((parent, child))
}

struct Attributes {
    // The native list borrows its storage, and requires pointer alignment.
    _storage: Vec<usize>,
    ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl Attributes {
    fn new(count: u32) -> io::Result<Self> {
        let mut size = 0;
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), count, 0, &mut size);
        }
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        let ptr = storage.as_mut_ptr().cast();
        check(unsafe { InitializeProcThreadAttributeList(ptr, count, 0, &mut size) })?;
        Ok(Self {
            _storage: storage,
            ptr,
        })
    }

    fn set(&self, key: u32, handles: &[HANDLE]) -> io::Result<()> {
        check(unsafe {
            UpdateProcThreadAttribute(
                self.ptr,
                0,
                key as usize,
                handles.as_ptr().cast(),
                size_of_val(handles),
                null_mut(),
                null(),
            )
        })
    }
}
impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.ptr);
        }
    }
}

fn quote(command: &mut Vec<u16>, arg: impl AsRef<OsStr>) -> io::Result<()> {
    // Windows argv rules double backslashes before quotes and at the end of a quoted argument.
    command.push(b'"' as u16);
    let mut slashes = 0;
    for unit in arg.as_ref().encode_wide() {
        match unit {
            0 => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "NUL in process argument",
                ));
            }
            92 => slashes += 1,
            _ => {
                let count = if unit == 34 { slashes * 2 + 1 } else { slashes };
                command.extend(std::iter::repeat_n(92, count));
                command.push(unit);
                slashes = 0;
            }
        }
    }
    command.extend(std::iter::repeat_n(92, slashes * 2));
    command.push(b'"' as u16);
    Ok(())
}

fn environment(overrides: &[(&str, String)]) -> Vec<u16> {
    let mut vars: Vec<_> = std::env::vars_os().collect();
    for (key, value) in overrides {
        vars.retain(|(name, _)| !name.eq_ignore_ascii_case(OsStr::new(key)));
        vars.push(((*key).into(), value.as_str().into()));
    }
    vars.sort_by_cached_key(|(name, _)| name.to_ascii_uppercase());
    let mut block = Vec::new();
    for (key, value) in vars {
        block.extend(
            key.encode_wide()
                .chain(Some(61))
                .chain(value.encode_wide())
                .chain(Some(0)),
        );
    }
    block.push(0);
    block
}

pub(crate) struct Process {
    job: Option<Handle>,
    process: Handle,
    pid: u32,
    cleanup_on_drop: bool,
    input: Option<File>,
    stdout: Handle,
    stderr: Handle,
}

pub(crate) struct Output {
    pub code: u32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Process {
    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    pub(crate) fn spawn(
        path: &Path,
        args: &[&str],
        env: &[(&str, String)],
        input: bool,
    ) -> io::Result<Self> {
        let job = if host_job_has_ui_limits() { None } else { Some(kill_on_close_job()?) };
        Self::spawn_with_job(path, args, env, input, job, false)
    }

    pub(crate) fn spawn_service_worker(path: &Path, args: &[&str], input: bool) -> io::Result<Self> {
        let job = if host_job_has_ui_limits() { None } else { Some(kill_on_close_job()?) };
        Self::spawn_with_job(path, args, &[], input, job, true)
    }

    fn spawn_with_job(
        path: &Path,
        args: &[&str],
        env: &[(&str, String)],
        input: bool,
        job: Option<Handle>,
        watch_parent_on_fallback: bool,
    ) -> io::Result<Self> {
        let _creation = SERVICE_PARENT.get().map(|parent|
            parent.child_creation.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        check_service_parent()?;
        let (stdin, child_in) = pipe(true)?;
        let (stdout, child_out) = pipe(false)?;
        let (stderr, child_err) = pipe(false)?;
        let handles = [child_in.0, child_out.0, child_err.0];
        let app: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut command = Vec::new();
        quote(&mut command, path)?;
        for arg in args {
            command.push(32);
            quote(&mut command, arg)?;
        }
        command.push(0);
        let env = (!env.is_empty()).then(|| environment(env));
        let create = |job: Option<&Handle>| {
            let watch_parent = watch_parent_on_fallback && job.is_none();
            let jobs = [job.map_or(null_mut(), |job| job.0)];
            let attributes = Attributes::new(1 + u32::from(job.is_some()))?;
            attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)?;
            if job.is_some() {
                attributes.set(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;
            }
            let mut startup = STARTUPINFOEXW::default();
            startup.StartupInfo.cb = size_of_val(&startup) as u32;
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.StartupInfo.hStdInput = child_in.0;
            startup.StartupInfo.hStdOutput = child_out.0;
            startup.StartupInfo.hStdError = child_err.0;
            startup.lpAttributeList = attributes.ptr;
            let mut process = PROCESS_INFORMATION::default();
            let mut command = command.clone(); // CreateProcessW can modify its input.
            if watch_parent {
                command.pop();
                command.push(32);
                quote(&mut command, WATCH_SERVICE_PARENT)?;
                command.push(0);
            }
            check(unsafe {
                CreateProcessW(
                    app.as_ptr(),
                    command.as_mut_ptr(),
                    null(),
                    null(),
                    1,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT
                        | if watch_parent { 0 } else { CREATE_SUSPENDED },
                    env.as_ref().map_or(null(), |block| block.as_ptr().cast::<c_void>()),
                    null(),
                    &startup.StartupInfo,
                    &mut process,
                )
            })?;
            Ok::<_, io::Error>(process)
        };
        let (process, private_job) = match create(job.as_ref()) {
            Ok(process) => (process, job),
            Err(error)
                if job.is_some()
                    && error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
                    && in_job(unsafe { GetCurrentProcess() })? =>
            {
                // A host Job can forbid nesting. Inherit it without requesting breakaway.
                (create(None)?, None)
            }
            Err(error) => return Err(error),
        };
        let primary = Handle(process.hThread);
        let process = Self {
            job: private_job,
            process: Handle(process.hProcess),
            pid: process.dwProcessId,
            cleanup_on_drop: true,
            input: input.then(|| stdin.into_file()),
            stdout,
            stderr,
        };
        if watch_parent_on_fallback && process.job.is_none() {
            // The worker checks Job membership and parent identity before any
            // operation. Starting it suspended here could leave it stuck if
            // the service dies before ResumeThread in the restricted Job case.
            return Ok(process);
        }
        // A host with silent breakaway must not leave this helper outside a Job.
        if process.job.is_none() && !in_job(process.process.0)? {
            return Err(io::Error::new(ErrorKind::PermissionDenied, "子进程未继承宿主 Job"));
        }
        if unsafe { ResumeThread(primary.0) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(process)
    }

    pub(crate) fn capture(self, deadline: Instant, limits: (usize, usize)) -> io::Result<Output> {
        self.wait(deadline, limits, || false, |_, _| Ok(()))
    }

    pub(crate) fn wait(
        mut self,
        deadline: Instant,
        limits: (usize, usize),
        cancelled: impl Fn() -> bool,
        mut on_output: impl FnMut(&[u8], &mut Option<File>) -> io::Result<()>,
    ) -> io::Result<Output> {
        let work_until = deadline.checked_sub(CLEANUP).unwrap_or(deadline);
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut code = None;
        let result = (|| loop {
            if cancelled() {
                return Err(io::Error::new(ErrorKind::Interrupted, "子进程已取消"));
            }
            if Instant::now() >= work_until {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "子进程运行或输出读取超时",
                ));
            }
            if code.is_none() {
                match unsafe { WaitForSingleObject(self.process.0, 0) } {
                    WAIT_FAILED => return Err(io::Error::last_os_error()),
                    WAIT_OBJECT_0 => {
                        let mut status = 0;
                        check(unsafe { GetExitCodeProcess(self.process.0, &mut status) })?;
                        code = Some(status);
                        self.input.take();
                        // A descendant can inherit the writers even after the direct child exits.
                        self.terminate_job()?;
                        if self.job.is_none() {
                            reap_children(self.pid, creation_time(self.process.0)?, deadline.min(Instant::now() + CLEANUP))?;
                        }
                    }
                    _ => {}
                }
            }
            let out = read_chunk(&self.stdout, &mut stdout, limits.0)?;
            let err = read_chunk(&self.stderr, &mut stderr, limits.1)?;
            on_output(&stdout, &mut self.input)?;
            // The final writers might have exited since the initial reads, so recheck the
            // pipes once the job is empty.
            if let Some(code) = code
                && out == 0
                && err == 0
                && self.active()? == 0
                && read_chunk(&self.stdout, &mut stdout, limits.0)? == 0
                && read_chunk(&self.stderr, &mut stderr, limits.1)? == 0
            {
                return Ok(Output {
                    code,
                    stdout,
                    stderr,
                });
            }
            if out == 0 && err == 0 {
                thread::sleep(POLL.min(work_until.saturating_duration_since(Instant::now())));
            }
        })();
        let result = match result {
            Ok(output) => Ok(output),
            Err(error) => {
                self.input.take();
                match self.terminate(deadline.min(Instant::now() + CLEANUP)) {
                    Ok(()) => Err(error),
                    Err(cleanup) => Err(io::Error::other(format!(
                        "{error}；回收进程树未完成：{cleanup}"
                    ))),
                }
            }
        };
        self.cleanup_on_drop = false;
        result
    }

    fn active(&self) -> io::Result<u32> {
        let Some(job) = &self.job else { return Ok(0) };
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        check(unsafe {
            QueryInformationJobObject(
                job.0,
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of_val(&info) as u32,
                null_mut(),
            )
        })?;
        Ok(info.ActiveProcesses)
    }

    fn terminate_job(&self) -> io::Result<()> {
        if let Some(job) = &self.job
            && self.active()? != 0
        {
            check(unsafe { TerminateJobObject(job.0, 1) })?;
        }
        Ok(())
    }

    fn terminate(&self, deadline: Instant) -> io::Result<()> {
        if self.job.is_none() {
            terminate_process(&self.process)?;
            // Let the worker finish exiting before taking the snapshot so it cannot
            // start a CIM query after we've taken it.
            wait_for_exit(&self.process, deadline)?;
            return reap_children(self.pid, creation_time(self.process.0)?, deadline);
        }
        self.terminate_job()?;
        loop {
            let root_exited = match unsafe { WaitForSingleObject(self.process.0, 0) } {
                WAIT_OBJECT_0 => true,
                WAIT_FAILED => return Err(io::Error::last_os_error()),
                _ => false,
            };
            if root_exited && self.active()? == 0 {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "Windows 尚未确认子进程退出",
                ));
            }
            thread::sleep(POLL.min(remaining));
        }
    }
}

fn reap_children(parent: u32, parent_created: u64, deadline: Instant) -> io::Result<()> {
    // The caller holds the worker's process handle or is the worker itself.
    let ids = child_ids(parent)?;
    if ids.is_empty() {
        return Ok(());
    }
    let mut children = Vec::new();
    for pid in ids {
        let child = unsafe {
            OpenProcess(
                PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            )
        };
        if child.is_null() {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                continue; // The child exited before we could open a handle.
            }
            return Err(error);
        }
        let child = Handle(child);
        if creation_time(child.0)? >= parent_created {
            children.push((pid, child));
        }
    }
    if children.is_empty() {
        return Ok(());
    }
    // Verify parentage with the child handles held, in case a PID was reused
    // between the first snapshot and OpenProcess.
    let confirmed = child_ids(parent)?;
    children.retain(|(pid, _)| confirmed.contains(pid));
    for (_, child) in &children {
        terminate_process(child)?;
    }
    for (_, child) in &children {
        wait_for_exit(child, deadline)?;
    }
    Ok(())
}

impl Drop for Process {
    fn drop(&mut self) {
        if self.job.is_none() && self.cleanup_on_drop {
            let _ = self.terminate(Instant::now() + CLEANUP);
        }
    }
}

fn child_ids(parent: u32) -> io::Result<Vec<u32>> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = Handle(snapshot);
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut children = Vec::new();
    let mut found = unsafe { Process32FirstW(snapshot.0, &mut entry) };
    while found != 0 {
        if entry.th32ParentProcessID == parent {
            children.push(entry.th32ProcessID);
        }
        found = unsafe { Process32NextW(snapshot.0, &mut entry) };
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
        return Err(error);
    }
    Ok(children)
}

fn creation_time(process: HANDLE) -> io::Result<u64> {
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    check(unsafe {
        GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user)
    })?;
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

fn terminate_process(process: &Handle) -> io::Result<()> {
    if unsafe { WaitForSingleObject(process.0, 0) } != WAIT_OBJECT_0 {
        let result = check(unsafe { TerminateProcess(process.0, 1) });
        if unsafe { WaitForSingleObject(process.0, 0) } != WAIT_OBJECT_0 {
            result?;
        }
    }
    Ok(())
}

fn wait_for_exit(process: &Handle, deadline: Instant) -> io::Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let millis = remaining
        .as_nanos()
        .div_ceil(1_000_000)
        .min(u128::from(u32::MAX - 1)) as u32;
    match unsafe { WaitForSingleObject(process.0, millis) } {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_FAILED => Err(io::Error::last_os_error()),
        WAIT_TIMEOUT => Err(io::Error::new(
            ErrorKind::TimedOut,
            "Windows 尚未确认子进程退出",
        )),
        _ => Err(io::Error::other("等待 Windows 子进程时返回了意外状态")),
    }
}

fn in_job(process: HANDLE) -> io::Result<bool> {
    let mut member = 0;
    check(unsafe { IsProcessInJob(process, null_mut(), &mut member) })?;
    Ok(member != 0)
}

fn host_job_has_ui_limits() -> bool {
    let mut limits = JOBOBJECT_BASIC_UI_RESTRICTIONS::default();
    let queried = unsafe {
        QueryInformationJobObject(
            null_mut(),
            JobObjectBasicUIRestrictions,
            (&raw mut limits).cast(),
            size_of_val(&limits) as u32,
            null_mut(),
        )
    };
    queried != 0 && limits.UIRestrictionsClass != 0
}

fn kill_on_close_job() -> io::Result<Handle> {
    let raw = unsafe { CreateJobObjectW(null(), null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    let job = Handle(raw);
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    check(unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        )
    })?;
    Ok(job)
}

fn read_chunk(pipe: &Handle, output: &mut Vec<u8>, limit: usize) -> io::Result<u32> {
    // The parent is the sole reader. Read only the bytes already available, never wait for EOF.
    let mut available = 0;
    let peek = unsafe {
        PeekNamedPipe(
            pipe.0,
            null_mut(),
            0,
            null_mut(),
            &mut available,
            null_mut(),
        )
    };
    if peek == 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA) => Ok(0),
            _ => Err(error),
        };
    }
    if available == 0 {
        return Ok(0);
    }
    let mut chunk = [0u8; 8192];
    let mut read = 0;
    check(unsafe {
        ReadFile(
            pipe.0,
            chunk.as_mut_ptr(),
            available.min(chunk.len() as u32),
            &mut read,
            null_mut(),
        )
    })?;
    output.extend_from_slice(&chunk[..(read as usize).min(limit.saturating_sub(output.len()))]);
    Ok(read)
}

pub(crate) fn powershell(
    script: &str,
    env: &[(&str, String)],
    deadline: Instant,
    limits: (usize, usize),
) -> io::Result<Output> {
    spawn_powershell(script, env)?.capture(deadline, limits)
}

fn spawn_powershell(script: &str, env: &[(&str, String)]) -> io::Result<Process> {
    use base64::Engine;
    let bytes: Vec<_> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    let path = crate::backend::system_dir()
        .map_err(io::Error::other)?
        .join("WindowsPowerShell/v1.0/powershell.exe");
    Process::spawn(
        &path,
        &[
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
            &encoded,
        ],
        env,
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_runs_inside_a_host_job_with_ui_limits() {
        const MARKER: &str = "STEAM_FRAME_RESTRICTED_JOB_TEST";
        const TEST: &str = "windows_process::tests::helper_runs_inside_a_host_job_with_ui_limits";
        const OWNER: &str = "STEAM_FRAME_RESTRICTED_JOB_OWNER";
        if let Ok(identity) = std::env::var(OWNER) {
            use std::io::Write as _;
            let (pid, started) = identity.split_once('-').unwrap();
            watch_service_parent(pid.parse().unwrap(), started.parse().unwrap()).unwrap();
            let cim = spawn_powershell("Start-Sleep -Seconds 60", &[]).unwrap();
            writeln!(std::io::stdout(), "watch-child={}", cim.pid()).unwrap();
            std::io::stdout().flush().unwrap();
            thread::sleep(Duration::from_secs(20));
            panic!("the service worker should have exited with its owner");
        }
        if std::env::var_os(MARKER).is_some() {
            assert!(in_job(unsafe { GetCurrentProcess() }).unwrap());
            assert!(host_job_has_ui_limits());
            let output = powershell("[Console]::Write('ran inside the job')", &[],
                Instant::now() + Duration::from_secs(10), (1024, 1024)).unwrap();
            assert_eq!(output.code, 0);
            assert_eq!(output.stdout, b"ran inside the job");

            let script = r#"$ErrorActionPreference='Stop'
$exe = Join-Path $PSHOME 'powershell.exe'
$child = Start-Process -FilePath $exe -ArgumentList '-NoProfile -NonInteractive -Command Start-Sleep -Seconds 60' -NoNewWindow -PassThru
[Console]::WriteLine($child.Id)
$child.WaitForExit()"#;
            let worker = spawn_powershell(script, &[]).unwrap();
            assert!(worker.job.is_none());
            let cancelled = std::cell::Cell::new(false);
            let mut child = None;
            let result = worker.wait(
                Instant::now() + Duration::from_secs(10),
                (64, 4096),
                || cancelled.get(),
                |stdout, _| {
                    if let Some(end) = stdout.iter().position(|&byte| byte == b'\n') {
                        let pid = String::from_utf8_lossy(&stdout[..end]).trim().parse().unwrap();
                        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
                        assert!(!handle.is_null(), "{}", io::Error::last_os_error());
                        child = Some(Handle(handle));
                        assert_eq!(unsafe { WaitForSingleObject(handle, 0) }, WAIT_TIMEOUT);
                        cancelled.set(true);
                    }
                    Ok(())
                },
            );
            assert_eq!(
                result.err().expect("operation should be cancelled").kind(),
                ErrorKind::Interrupted
            );
            assert_eq!(
                unsafe { WaitForSingleObject(child.unwrap().0, 0) },
                WAIT_OBJECT_0
            );

            let owner = spawn_powershell("Start-Sleep -Seconds 60", &[]).unwrap();
            let started = creation_time(owner.process.0).unwrap();
            let worker = Process::spawn_with_job(
                &std::env::current_exe().unwrap(), &["--exact", TEST, "--nocapture"],
                &[(OWNER, format!("{}-{started}", owner.pid()))], false, None, false,
            ).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut stdout = Vec::new();
            let cim = loop {
                assert!(Instant::now() < deadline, "watchdog test worker did not start");
                read_chunk(&worker.stdout, &mut stdout, 4096).unwrap();
                if let Some(pid) = String::from_utf8_lossy(&stdout).lines()
                    .find_map(|line| line.strip_prefix("watch-child=")?.parse().ok())
                {
                    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
                    assert!(!handle.is_null(), "{}", io::Error::last_os_error());
                    break Handle(handle);
                }
                thread::sleep(POLL);
            };
            terminate_process(&owner.process).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            // Check before Process::wait or Drop can clean either target.
            wait_for_exit(&worker.process, deadline).unwrap();
            wait_for_exit(&cim, deadline).unwrap();
            return;
        }
        if in_job(unsafe { GetCurrentProcess() }).unwrap() {
            // Windows forbids adding UI limits to a nested test Job.
            return;
        }
        let host_job = kill_on_close_job().unwrap();
        let limits = JOBOBJECT_BASIC_UI_RESTRICTIONS { UIRestrictionsClass: JOB_OBJECT_UILIMIT_HANDLES };
        check(unsafe {
            SetInformationJobObject(host_job.0, JobObjectBasicUIRestrictions,
                (&raw const limits).cast(), size_of_val(&limits) as u32)
        }).unwrap();
        let output = Process::spawn_with_job(
            &std::env::current_exe().unwrap(),
            &["--exact", TEST, "--nocapture"],
            &[(MARKER, "1".into())],
            false,
            Some(host_job),
            false,
        )
        .unwrap()
        .capture(Instant::now() + Duration::from_secs(40), (4096, 4096))
        .unwrap();
        assert_eq!(output.code, 0, "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    #[test]
    fn capture_drains_both_streams_after_retention_limit() {
        let output = powershell(
            "[Console]::Write('o' * 131072); [Console]::Error.Write('e' * 131072)",
            &[],
            Instant::now() + Duration::from_secs(10),
            (32, 16),
        )
        .expect("capture should finish");
        assert_eq!(output.code, 0);
        assert_eq!(output.stdout, vec![b'o'; 32]);
        assert_eq!(output.stderr, vec![b'e'; 16]);
    }

    #[test]
    fn parent_exit_reaps_the_descendant_with_inherited_pipes() {
        let script = r#"$ErrorActionPreference='Stop'
$exe = Join-Path $PSHOME 'powershell.exe'
$child = Start-Process -FilePath $exe -ArgumentList '-NoProfile -NonInteractive -Command Start-Sleep -Seconds 60' -NoNewWindow -PassThru
[Console]::WriteLine($child.Id)"#;
        let output = powershell(
            script,
            &[],
            Instant::now() + Duration::from_secs(10),
            (64, 4096),
        )
        .expect("capture should finish before the descendant's sleep ends");
        assert_eq!(
            output.code,
            0,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let pid: u32 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap();
        let child = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if child.is_null() {
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(87)); // PID already gone.
        } else {
            let child = Handle(child);
            assert_eq!(unsafe { WaitForSingleObject(child.0, 500) }, WAIT_OBJECT_0);
        }
    }

    #[test]
    fn timeout_does_not_wait_for_process_or_pipe_eof() {
        let deadline = Instant::now() + Duration::from_secs(2);
        let result = powershell("Start-Sleep -Seconds 60", &[], deadline, (32, 32));
        assert_eq!(
            result.err().expect("sleep should time out").kind(),
            ErrorKind::TimedOut
        );
        assert!(Instant::now() < deadline + Duration::from_secs(2));
    }
}
