//! Windows child processes with bounded capture and kill-on-close process trees.
use std::{
    ffi::{OsStr, c_void},
    fs::File,
    io::{self, ErrorKind},
    os::windows::{ffi::OsStrExt, io::FromRawHandle},
    path::Path,
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_BROKEN_PIPE, ERROR_NO_DATA, HANDLE, HANDLE_FLAG_INHERIT,
        SetHandleInformation, WAIT_FAILED, WAIT_OBJECT_0,
    },
    Security::SECURITY_ATTRIBUTES,
    Storage::FileSystem::ReadFile,
    System::{
        JobObjects::*,
        Pipes::{CreatePipe, PeekNamedPipe},
        Threading::*,
    },
};

const POLL: Duration = Duration::from_millis(10);
const CLEANUP: Duration = Duration::from_millis(250);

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
    fn new() -> io::Result<Self> {
        let mut size = 0;
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut size);
        }
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        let ptr = storage.as_mut_ptr().cast();
        check(unsafe { InitializeProcThreadAttributeList(ptr, 2, 0, &mut size) })?;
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
    job: Handle,
    process: Handle,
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
    pub(crate) fn spawn(
        path: &Path,
        args: &[&str],
        env: &[(&str, String)],
        input: bool,
    ) -> io::Result<Self> {
        let job = Handle(unsafe { CreateJobObjectW(null(), null()) });
        if job.0.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        check(unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of_val(&limits) as u32,
            )
        })?;

        let (stdin, child_in) = pipe(true)?;
        let (stdout, child_out) = pipe(false)?;
        let (stderr, child_err) = pipe(false)?;
        let jobs = [job.0];
        let handles = [child_in.0, child_out.0, child_err.0];
        let attributes = Attributes::new()?;
        attributes.set(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;
        attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)?;
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of_val(&startup) as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = child_in.0;
        startup.StartupInfo.hStdOutput = child_out.0;
        startup.StartupInfo.hStdError = child_err.0;
        startup.lpAttributeList = attributes.ptr;

        let app: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut command = Vec::new();
        quote(&mut command, path)?;
        for arg in args {
            command.push(32);
            quote(&mut command, arg)?;
        }
        command.push(0);
        let env = (!env.is_empty()).then(|| environment(env));
        let mut process = PROCESS_INFORMATION::default();
        check(unsafe {
            CreateProcessW(
                app.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
                env.as_ref()
                    .map_or(null(), |block| block.as_ptr().cast::<c_void>()),
                null(),
                &startup.StartupInfo,
                &mut process,
            )
        })?;
        drop(Handle(process.hThread));
        Ok(Self {
            job,
            process: Handle(process.hProcess),
            input: input.then(|| stdin.into_file()),
            stdout,
            stderr,
        })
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
                        // A descendant can inherit the writers even after the direct child exits.
                        if self.active()? != 0 {
                            check(unsafe { TerminateJobObject(self.job.0, 1) })?;
                        }
                    }
                    _ => {}
                }
            }
            let out = read_chunk(&self.stdout, &mut stdout, limits.0)?;
            let err = read_chunk(&self.stderr, &mut stderr, limits.1)?;
            on_output(&stdout, &mut self.input)?;
            if let Some(code) = code {
                if out == 0 && err == 0 && self.active()? == 0 {
                    // The final writers might have exited between the first peek and the job query.
                    if read_chunk(&self.stdout, &mut stdout, limits.0)? == 0
                        && read_chunk(&self.stderr, &mut stderr, limits.1)? == 0
                    {
                        return Ok(Output {
                            code,
                            stdout,
                            stderr,
                        });
                    }
                }
            }
            if out == 0 && err == 0 {
                thread::sleep(POLL.min(work_until.saturating_duration_since(Instant::now())));
            }
        })();
        match result {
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
        }
    }

    fn active(&self) -> io::Result<u32> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        check(unsafe {
            QueryInformationJobObject(
                self.job.0,
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of_val(&info) as u32,
                null_mut(),
            )
        })?;
        Ok(info.ActiveProcesses)
    }

    fn terminate(&self, deadline: Instant) -> io::Result<()> {
        if self.active()? != 0 {
            check(unsafe { TerminateJobObject(self.job.0, 1) })?;
        }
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
    )?
    .capture(deadline, limits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_drains_both_streams_after_retention_limit() {
        let output = powershell(
            "[Console]::Write('o' * 131072); [Console]::Error.Write('e' * 131072)",
            &[],
            Instant::now() + Duration::from_secs(10),
            (32, 16),
        )
        .ok()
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
