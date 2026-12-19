//! Optional, device-triggered service. No installation or writes on normal UI startup.
mod diagnostics;
mod journal;

use crate::{backend::{self, Outcome, Recovery}, logs, protocol::{Result, SettingOutcome}};
pub(crate) use diagnostics::{Stage as WorkerStage, stage as worker_stage};
pub(crate) use journal::Stage as RecoveryStage;
use sha2::{Digest, Sha256};
use std::{
    cell::Cell,
    ffi::{OsStr, OsString, c_void},
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{Mutex, atomic::{AtomicPtr, Ordering}},
    thread,
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::*,
        NetworkManagement::Ndis::GUID_NDIS_LAN_CLASS,
        Security::{
            ACCESS_ALLOWED_ACE, ACE_HEADER, Authorization::*, CONTAINER_INHERIT_ACE,
            DACL_SECURITY_INFORMATION, GetAce, GetSecurityDescriptorControl, IsWellKnownSid,
            OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION,
            PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, WinBuiltinAdministratorsSid,
            WinBuiltinUsersSid, WinLocalSystemSid,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, DELETE, DeleteFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_BASIC_INFO, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_SHARE_DELETE,
            FILE_RENAME_INFO, FILE_SHARE_READ, FILE_SHARE_WRITE, FileBasicInfo, FileDispositionInfo, FileRenameInfo,
            GetFileInformationByHandle, GetFileInformationByHandleEx, MOVEFILE_REPLACE_EXISTING,
            MOVEFILE_COPY_ALLOWED, MOVEFILE_WRITE_THROUGH, MoveFileExW, SetFileInformationByHandle,
        },
        System::{
            Com::CoTaskMemFree,
            EventLog::{DeregisterEventSource, EVENTLOG_ERROR_TYPE, RegisterEventSourceW, ReportEventW},
            Services::*, SystemInformation::GetTickCount64, SystemServices::ACCESS_ALLOWED_ACE_TYPE,
            Threading::{CreateMutexW, ReleaseMutex},
        },
        UI::Shell::{FOLDERID_ProgramData, FOLDERID_ProgramFiles, SHGetKnownFolderPath},
    },
    core::{PCWSTR, PWSTR, w},
};

const NAME: windows_sys::core::PCWSTR = w!("SteamFrame6GHzAutoApply");
const START_AFTER_INSTALL: PCWSTR = w!("steam-frame-start-after-install");
const START_AFTER_UPDATE: PCWSTR = w!("steam-frame-start-after-update");
const START_UPDATE_RETRY: PCWSTR = w!("steam-frame-start-update-retry");
// The extra NUL terminates the dependency list passed to CreateServiceW.
const WLAN_SERVICE: windows_sys::core::PCWSTR = w!("WlanSvc\0");
const STARTUP_FAILURE: u32 = 1;
const EXE: &str = "steam-frame-6ghz-tool.exe";
const UPDATE_STAGING: &str = "service-update.tmp";
const UPDATE_START_PENDING: &str = "service-update.start-pending";
#[cfg(test)]
const LOG: &str = "auto-apply.log";
const PAUSED: &str = "auto-apply.paused";
const LOG_CONFIG: &str = "log-directory.json";
const LOG_ARCHIVE_DIR: &str = "Steam Frame 6 GHz Tool Archives";
const LEGACY_ARCHIVE_PREFIX: &str = "Steam Frame 6 GHz Tool.logs-";
const STATE_FILES: [&str; 3] = [UPDATE_START_PENDING, PAUSED, journal::STAGING];
const INSTALL_FILES: [&str; 5] = [
    EXE,
    UPDATE_STAGING,
    UPDATE_START_PENDING,
    PAUSED,
    LOG_CONFIG,
];
const READY_TIMEOUT: Duration = Duration::from_secs(60);
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(30);

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}
fn win_error(context: &str) -> String {
    describe_error(context, std::io::Error::last_os_error())
}
fn describe_error(context: &str, error: std::io::Error) -> String {
    if matches!(error.raw_os_error(), Some(5 | 1314)) {
        format!("权限不足：请关闭程序，右键选择“以管理员身份运行”，再重试。\n{context}：{error}")
    } else {
        format!("{context}：{error}")
    }
}
fn check(ok: i32, context: &str) -> Result<()> {
    if ok == 0 {
        Err(win_error(context))
    } else {
        Ok(())
    }
}

struct Sc(SC_HANDLE);
impl Sc {
    fn manager(access: u32) -> Result<Self> {
        let h = unsafe { OpenSCManagerW(null(), null(), access) };
        if h.is_null() {
            Err(win_error("访问服务管理器"))
        } else {
            Ok(Self(h))
        }
    }
    fn open(&self, access: u32) -> Result<Option<Self>> {
        self.open_named(NAME, access)
    }
    fn open_named(&self, name: windows_sys::core::PCWSTR, access: u32) -> Result<Option<Self>> {
        let h = unsafe { OpenServiceW(self.0, name, access) };
        if !h.is_null() {
            return Ok(Some(Self(h)));
        }
        match unsafe { GetLastError() } {
            ERROR_SERVICE_DOES_NOT_EXIST => Ok(None),
            ERROR_SERVICE_MARKED_FOR_DELETE => Err("服务已标记删除，等待其他程序关闭服务句柄".into()),
            _ => Err(win_error("读取自动应用服务")),
        }
    }

    fn service_removed(&self) -> bool {
        let handle = unsafe { OpenServiceW(self.0, NAME, SERVICE_QUERY_STATUS) };
        if !handle.is_null() {
            drop(Sc(handle));
            return false;
        }
        unsafe { GetLastError() == ERROR_SERVICE_DOES_NOT_EXIST }
    }
}
impl Drop for Sc {
    fn drop(&mut self) {
        unsafe {
            CloseServiceHandle(self.0);
        }
    }
}

// Serialize service changes across GUI sessions.
struct InstallLock(HANDLE);

impl InstallLock {
    fn acquire() -> Result<Self> {
        let handle = unsafe { CreateMutexW(null(), 1, w!("Global\\SteamFrame6GHzToolInstallV1")) };
        if handle.is_null() {
            return Err(win_error("锁定服务安装"));
        }
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe { CloseHandle(handle) };
            return Err("另一窗口正在修改自动应用服务，请稍后重试".into());
        }
        Ok(Self(handle))
    }
}

impl Drop for InstallLock {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

struct KnownFolderPath(windows_sys::core::PWSTR);

impl Drop for KnownFolderPath {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(self.0.cast()) };
    }
}

pub fn directory() -> Result<PathBuf> {
    service_folder(&FOLDERID_ProgramFiles, "Program Files")
}

fn data_directory() -> Result<PathBuf> {
    service_folder(&FOLDERID_ProgramData, "ProgramData")
}

fn service_folder(folder: &windows_sys::core::GUID, name: &str) -> Result<PathBuf> {
    let mut path = KnownFolderPath(null_mut());
    let hr = unsafe { SHGetKnownFolderPath(folder, 0, null_mut(), &mut path.0) };
    if hr < 0 || path.0.is_null() {
        return Err(format!("读取 {name} 失败：{hr:#x}"));
    }
    let value = unsafe {
        let mut len = 0;
        while *path.0.add(len) != 0 {
            len += 1;
        }
        OsString::from_wide(std::slice::from_raw_parts(path.0, len))
    };
    Ok(PathBuf::from(value).join("Steam Frame 6 GHz Tool"))
}

fn command(dir: &Path) -> String {
    format!("\"{}\" --service", dir.join(EXE).display())
}

fn read_log_location(dir: &Path) -> Result<PathBuf> {
    let bytes = fs::read(dir.join(LOG_CONFIG))
        .map_err(|e| format!("读取日志位置失败，请重新安装自动服务：{e}"))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("日志位置配置无效：{e}"))
}
pub fn log_directory() -> Result<PathBuf> {
    let data = data_directory()?;
    if data.try_exists().map_err(|e| e.to_string())? {
        return Ok(data);
    }
    // Allow the GUI to read the old location until the installed copy is upgraded.
    let installed = directory()?;
    if check_install_file(&installed.join(LOG_CONFIG))? {
        logs::from_service_config(read_log_location(&installed)?)
    } else {
        Ok(data)
    }
}

// Use the same ordered sources for diagnostics and full exports. Keep lookup
// failures alongside readable directories so a partial export stays visible.
pub struct LogDirectories {
    pub previous: Vec<Result<PathBuf>>,
    pub current: Result<PathBuf>,
}

impl LogDirectories {
    pub fn resolve() -> Self {
        Self::from_locations(log_directory(), legacy_log_directories(), archived_log_directories())
    }

    fn from_locations(
        current: Result<PathBuf>, legacy: Result<Vec<PathBuf>>, archives: Result<Vec<PathBuf>>,
    ) -> Self {
        let mut previous = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for source in [legacy.map_err(|e| format!("无法定位旧版日志：{e}")), archives] {
            match source {
                Ok(dirs) => for dir in dirs {
                    if current.as_ref().ok() != Some(&dir) && seen.insert(dir.clone()) {
                        previous.push(Ok(dir));
                    }
                },
                Err(error) => previous.push(Err(error)),
            }
        }
        Self { previous, current }
    }

    pub fn export(self, output: &mut impl Write) -> Result<bool> {
        let mut complete = true;
        for dir in self.previous.into_iter().chain([self.current]) {
            complete &= logs::stream_service(dir, output)?;
        }
        Ok(complete)
    }
}

fn legacy_log_directories() -> Result<Vec<PathBuf>> {
    let installed = directory()?;
    let mut dirs = Vec::new();
    if check_install_file(&installed.join(LOG_CONFIG))? {
        let configured = logs::validate_service_config(read_log_location(&installed)?)?;
        let cache = logs::from_service_config(configured.clone())?;
        dirs.extend([configured, cache]);
    }
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    if let Some(parent) = exe.parent() {
        dirs.push(parent.join("logs"));
    }
    dirs.extend([logs::beside(&exe)?, installed]);
    Ok(dirs)
}

fn archived_log_directories() -> Result<Vec<PathBuf>> {
    archived_log_directories_for(&data_directory()?)
}

fn archived_log_directories_for(data: &Path) -> Result<Vec<PathBuf>> {
    let parent = data.parent().ok_or("无法确定 ProgramData 路径")?;
    let mut archives = find_log_archives(parent, |name| {
        name.strip_prefix(LEGACY_ARCHIVE_PREFIX)
            .is_some_and(|stamp| stamp.len() == 20 && stamp.bytes().all(|b| b.is_ascii_digit()))
    })?;
    let root = parent.join(LOG_ARCHIVE_DIR);
    if let Some(_root) = open_log_archive_root(&root)? {
        archives.extend(find_log_archives(&root, |_| true)?);
    }
    Ok(archives)
}

fn find_log_archives(dir: &Path, include: impl Fn(&str) -> bool) -> Result<Vec<PathBuf>> {
    let mut archives = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| describe_error("列出服务日志归档", e))? {
        let entry = entry.map_err(|e| describe_error("读取服务日志归档", e))?;
        if !entry.file_name().to_str().is_some_and(&include) {
            continue;
        }
        let path = entry.path();
        if let Ok(Some(handle)) = open_directory(&path, FILE_GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE)
            && matches!(directory_acl(&handle, false), Ok(DirectoryAcl::Recoverable | DirectoryAcl::Protected))
        {
            archives.push(path);
        }
    }
    archives.sort_unstable();
    Ok(archives)
}

struct Run {
    state_dir: PathBuf,
    logs: Option<logs::Session>,
    log_failed: Cell<bool>,
    id: String,
}

impl Run {
    fn new(state_dir: PathBuf, log_dir: &Path) -> Self {
        let id = diagnostics::run_id();
        let logs = match logs::Session::new(log_dir) {
            Ok(logs) => Some(logs),
            Err(error) => {
                report_event(&format!("run={id} 创建服务日志（{}）失败：{error}", log_dir.display()));
                None
            }
        };
        Self { state_dir, logs, log_failed: Cell::new(false), id }
    }
}

fn query_service_config<'a>(service: &Sc, storage: &'a mut [usize]) -> Result<&'a QUERY_SERVICE_CONFIGW> {
    let mut needed = 0;
    check(
        unsafe {
            QueryServiceConfigW(
                service.0,
                storage.as_mut_ptr().cast(),
                size_of_val(storage) as u32,
                &mut needed,
            )
        },
        "读取服务配置",
    )?;
    Ok(unsafe { &*storage.as_ptr().cast::<QUERY_SERVICE_CONFIGW>() })
}

// Refuse to operate on another service that happens to use our name.
fn verify_service(service: &Sc, dir: &Path) -> Result<bool> {
    let mut storage = [0usize; 1024]; // Aligned, 8 KiB QueryServiceConfig buffer.
    let config = query_service_config(service, &mut storage)?;
    let actual = unsafe {
        let mut len = 0;
        while *config.lpBinaryPathName.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(config.lpBinaryPathName, len))
    };
    if actual != command(dir) || config.dwServiceType != SERVICE_WIN32_OWN_PROCESS {
        return Err("同名服务不是本工具安装的配置，未修改".into());
    }
    Ok(config.dwStartType != SERVICE_DISABLED)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub installed: bool,
    pub paused: bool,
    pub running: bool,
    pub starting: bool,
    pub startup_failure: Option<StartupFailure>,
    pub enabled: bool,
    pub exit_code: u32,
    pub needs_update: bool,
    pub needs_repair: bool,
    pub needs_start: bool,
    pub needs_cleanup: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupFailure {
    Initialization,
    Scm(u32),
    WlanDisabled,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BinaryStamp {
    volume: u32,
    index: (u32, u32),
    size: u64,
    created: i64,
    written: i64,
    changed: i64,
}

impl BinaryStamp {
    fn read(file: &File) -> io::Result<Self> {
        let handle = file.as_raw_handle();
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        let mut times = FILE_BASIC_INFO::default();
        if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0
            || unsafe {
                GetFileInformationByHandleEx(
                    handle, FileBasicInfo, (&mut times as *mut FILE_BASIC_INFO).cast(),
                    size_of::<FILE_BASIC_INFO>() as u32,
                )
            } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            volume: info.dwVolumeSerialNumber,
            index: (info.nFileIndexHigh, info.nFileIndexLow),
            size: (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow),
            created: times.CreationTime,
            written: times.LastWriteTime,
            changed: times.ChangeTime,
        })
    }
}

type CopyCache = Option<((BinaryStamp, BinaryStamp), bool)>;

fn sha256(mut input: impl Read) -> io::Result<[u8; 32]> {
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        match input.read(&mut buffer) {
            Ok(0) => return Ok(hash.finalize().into()),
            Ok(n) => hash.update(&buffer[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn copy_state(
    installed: io::Result<File>,
    current: &File,
    cache: &mut CopyCache,
) -> Result<(bool, bool)> {
    let installed = match installed {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            *cache = None;
            return Ok((false, true));
        }
        Err(e) => return Err(format!("读取服务程序副本失败：{e}")),
    };
    let read_stamps = || -> Result<_> {
        Ok((
            BinaryStamp::read(&installed).map_err(|e| format!("读取服务程序副本失败：{e}"))?,
            BinaryStamp::read(current).map_err(|e| format!("读取当前程序失败：{e}"))?,
        ))
    };
    let stamps = read_stamps()?;
    if let Some((cached, different)) = *cache
        && cached == stamps
    {
        return Ok((different, false));
    }
    *cache = None;
    let different = stamps.0.size != stamps.1.size
        || sha256(&installed).map_err(|e| format!("读取服务程序副本失败：{e}"))?
            != sha256(current).map_err(|e| format!("读取当前程序失败：{e}"))?;
    if read_stamps()? != stamps {
        return Err("比对时程序文件发生变化，请重试".into());
    }
    *cache = Some((stamps, different));
    Ok((different, false))
}

pub fn state() -> Result<State> {
    state_with_cache(&mut None)
}

pub fn poll_state() -> Result<State> {
    static CACHE: Mutex<CopyCache> = Mutex::new(None);
    state_with_cache(&mut CACHE.lock().unwrap_or_else(|error| error.into_inner()))
}

fn state_with_cache(cache: &mut CopyCache) -> Result<State> {
    let manager = Sc::manager(SC_MANAGER_CONNECT)?;
    let Some(service) = manager.open(SERVICE_QUERY_CONFIG | SERVICE_QUERY_STATUS)? else {
        *cache = None;
        let needs_cleanup = match open_install_directory(&directory()?, false)? {
            Some(dir) => is_owned_install_directory(&dir)?,
            None => false,
        } || has_runtime_state(&data_directory()?)?;
        return Ok(State { needs_cleanup, ..State::default() });
    };
    let dir = directory()?;
    let enabled = verify_service(&service, &dir)?;
    let status = query_service_status(&service)?;
    let running = status.dwCurrentState != SERVICE_STOPPED;
    let data = data_directory()?;
    let paused = !running && service_paused(&dir, &data)?;
    let current = File::open(std::env::current_exe().map_err(|e| e.to_string())?)
        .map_err(|e| format!("读取当前程序失败：{e}"))?;
    let (needs_update, needs_repair) = copy_state(File::open(dir.join(EXE)), &current, cache)?;
    let needs_start = enabled && !running && !paused && !needs_update && !needs_repair
        && (check_install_file(&data.join(UPDATE_START_PENDING))?
            || check_install_file(&dir.join(UPDATE_START_PENDING))?);
    let mut startup_failure = startup_failure(&status);
    if enabled && !running && !paused && !needs_repair && startup_failure.is_none() {
        // SCM can reject a trigger at its dependency check before the service reports status.
        startup_failure = wlan_startup_failure(&manager).ok().flatten();
    }
    Ok(State {
        installed: true,
        paused,
        running,
        starting: status.dwCurrentState == SERVICE_START_PENDING,
        startup_failure,
        enabled,
        exit_code: status.dwWin32ExitCode,
        needs_update,
        needs_repair,
        needs_start,
        needs_cleanup: false,
    })
}

fn startup_failure(status: &SERVICE_STATUS) -> Option<StartupFailure> {
    if status.dwCurrentState != SERVICE_STOPPED {
        return None;
    }
    match status.dwWin32ExitCode {
        NO_ERROR | ERROR_SERVICE_NEVER_STARTED | ERROR_GEN_FAILURE => None,
        ERROR_SERVICE_SPECIFIC_ERROR if status.dwServiceSpecificExitCode == STARTUP_FAILURE => {
            Some(StartupFailure::Initialization)
        }
        code => Some(StartupFailure::Scm(code)),
    }
}

fn wlan_startup_failure(manager: &Sc) -> Result<Option<StartupFailure>> {
    let Some(wlan) = manager.open_named(WLAN_SERVICE, SERVICE_QUERY_CONFIG)? else {
        return Ok(Some(StartupFailure::Scm(ERROR_SERVICE_DEPENDENCY_DELETED)));
    };
    let mut storage = [0usize; 1024];
    let config = query_service_config(&wlan, &mut storage)?;
    Ok((config.dwStartType == SERVICE_DISABLED).then_some(StartupFailure::WlanDisabled))
}

fn query_service_status(service: &Sc) -> Result<SERVICE_STATUS> {
    let mut status = SERVICE_STATUS::default();
    check(
        unsafe { QueryServiceStatus(service.0, &mut status) },
        "读取服务运行状态",
    )?;
    Ok(status)
}

fn service_paused(installed: &Path, data: &Path) -> Result<bool> {
    Ok(check_install_file(&data.join(PAUSED))? || check_install_file(&installed.join(PAUSED))?)
}

pub(crate) fn ensure_diagnostics_allowed() -> Result<()> {
    if service_paused(&directory()?, &data_directory()?)? {
        return Err("自动应用有待核验的写入，已阻止新的驱动诊断。请查看服务日志。".into());
    }
    Ok(())
}

fn ensure_service_idle(service: &Sc, dir: &Path, data: &Path) -> Result<()> {
    if query_service_status(service)?.dwCurrentState != SERVICE_STOPPED
        || service_paused(dir, data)?
    {
        return Err("服务正在处理或已暂停；先查看日志并人工复查，暂不更新".into());
    }
    Ok(())
}

fn start_service(service: &Sc, source: PCWSTR, context: &str) -> Result<()> {
    let args = [NAME, source];
    if unsafe { StartServiceW(service.0, args.len() as u32, args.as_ptr()) } != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_SERVICE_ALREADY_RUNNING as i32) {
        return Ok(());
    }
    let error = describe_error(context, error);
    report_startup_failure(&error);
    Err(error)
}

pub fn update() -> Result<String> {
    let _lock = InstallLock::acquire()?;
    let manager = Sc::manager(SC_MANAGER_CONNECT)?;
    let Some(service) = manager.open(SERVICE_QUERY_CONFIG | SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_CHANGE_CONFIG)?
    else {
        return Err("自动应用未安装".into());
    };
    let dir = directory()?;
    let enabled = verify_service(&service, &dir)?;
    let data = data_directory()?;
    ensure_service_idle(&service, &dir, &data)?;
    if enabled {
        configure_recovery(&service, true);
    }
    let install_dir = match open_install_directory(&dir, false)? {
        Some(handle) => handle,
        None => {
            secure_directory(&dir)?;
            open_install_directory(&dir, false)?.ok_or("服务安装目录已不存在，请重试")?
        }
    };
    if !is_owned_install_directory(&install_dir)? {
        return Err(format!("无法核验服务安装目录归属，已保留：{}", dir.display()));
    }
    let target = dir.join(EXE);
    check_install_file(&target)?;
    let source = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut current = File::open(&source).map_err(|e| describe_error("读取当前程序", e))?;
    let (needs_update, needs_repair) = copy_state(File::open(&target), &current, &mut None)?;
    let replace_copy = needs_update || needs_repair;
    let pending = data.join(UPDATE_START_PENDING);
    let start_pending = enabled && check_install_file(&pending)?;
    let legacy_start_pending = enabled && check_install_file(&dir.join(UPDATE_START_PENDING))?;
    if !replace_copy && !start_pending && !legacy_start_pending {
        return Ok("服务副本已是当前版本，无需更新".into());
    }
    let _data = prepare_data_directory(&data)?;
    if replace_copy {
        current.rewind().map_err(|e| describe_error("读取当前程序", e))?;
        let mut pending_marker = None;
        replace_install_file(&dir, EXE, &mut current, || {
            ensure_service_idle(&service, &dir, &data)?;
            // Record the pending start before replacing the executable so an interrupted update can resume.
            // Deny deletion if the new copy is triggered before replacement finishes.
            if enabled {
                let mut marker = OpenOptions::new();
                marker.read(true).share_mode(FILE_SHARE_READ);
                if !start_pending {
                    marker.write(true).create_new(true);
                }
                let file = marker.open(&pending).map_err(|e| describe_error("记录待启动状态", e))?;
                if !start_pending {
                    file.sync_all().map_err(|e| describe_error("记录待启动状态", e))?;
                }
                pending_marker = Some(file);
            }
            ensure_service_idle(&service, &dir, &data)
        })?;
        drop(pending_marker);
    } else {
        ensure_service_idle(&service, &dir, &data)?;
    }
    // Keep the existing SCM registration and its trigger. Apply to connected devices too.
    if enabled {
        let (source, context) = if replace_copy {
            (START_AFTER_UPDATE, "服务副本已更新，但本次启动失败，可重试启动")
        } else {
            (START_UPDATE_RETRY, "重试启动服务失败")
        };
        start_service(&service, source, context)?;
    }
    Ok(if replace_copy {
        "自动应用服务副本已更新，原有配置和日志已保留。"
    } else {
        "已请求启动自动应用服务，执行结果见服务日志。"
    }.into())
}

fn replace_install_file(
    dir: &Path,
    name: &str,
    mut source: impl Read,
    before_replace: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let staged = dir.join(UPDATE_STAGING);
    if check_install_file(&staged)? {
        fs::remove_file(&staged).map_err(|e| describe_error("删除上次更新的临时副本", e))?;
    }
    let mut copy = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged)
        .map_err(|e| describe_error("创建服务更新临时文件", e))?;
    let written = io::copy(&mut source, &mut copy).and_then(|_| copy.sync_all());
    drop(copy);
    let result = written
        .map_err(|e| describe_error("写入服务更新临时文件", e))
        .and_then(|()| {
            before_replace()?;
            // A same-directory rename keeps the old copy in place if the destination is busy.
            check(
                unsafe {
                    MoveFileExW(
                        wide(&staged).as_ptr(),
                        wide(dir.join(name)).as_ptr(),
                        MOVEFILE_REPLACE_EXISTING,
                    )
                },
                "替换服务安装文件",
            )
        });
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    result
}

fn clear_empty_install_directory(dir: &Path) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("检查服务安装目录失败：{e}")),
        Ok(metadata) => {
            if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(format!("服务安装目录已存在且不是普通目录：{}；未接管", dir.display()));
            }
            // Remove only an empty orphan, then create it atomically with our protected ACL.
            fs::remove_dir(dir).map_err(|e| format!("服务安装目录已存在且无法安全清理：{}：{e}", dir.display()))
        }
    }
}

struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

fn open_install_directory(dir: &Path, cleanup: bool) -> Result<Option<File>> {
    // During cleanup, keep the validated directory pinned and open it for deletion by handle.
    let (access, share) = if cleanup {
        (FILE_GENERIC_READ | DELETE, FILE_SHARE_READ | FILE_SHARE_WRITE)
    } else {
        (FILE_GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
    };
    open_directory(dir, access, share)
}

fn open_directory(dir: &Path, access: u32, share: u32) -> Result<Option<File>> {
    match OpenOptions::new()
        .access_mode(access)
        .share_mode(share)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir)
    {
        Ok(handle) => Ok(Some(handle)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(describe_error(&format!("打开服务目录 {}", dir.display()), e)),
    }
}

fn is_owned_install_directory(dir: &File) -> Result<bool> {
    Ok(directory_acl(dir, true)? == DirectoryAcl::Protected)
}

#[derive(PartialEq, Eq)]
enum DirectoryAcl {
    Protected,
    Recoverable,
    Unrecognized,
}

fn directory_acl(dir: &File, allow_user_read: bool) -> Result<DirectoryAcl> {
    let metadata = dir.metadata().map_err(|e| describe_error("读取服务安装目录属性", e))?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Ok(DirectoryAcl::Unrecognized);
    }
    let mut descriptor = SecurityDescriptor(null_mut());
    let mut owner = null_mut();
    let mut acl = null_mut();
    let code = unsafe {
        GetSecurityInfo(
            dir.as_raw_handle(), SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner, null_mut(), &mut acl, null_mut(), &mut descriptor.0,
        )
    };
    if code != ERROR_SUCCESS {
        return Err(describe_error("读取服务安装目录权限", io::Error::from_raw_os_error(code as i32)));
    }
    let mut control = 0;
    let mut revision = 0;
    check(
        unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) },
        "核验服务安装目录权限",
    )?;
    if owner.is_null() || acl.is_null() || control & SE_DACL_PROTECTED == 0
        || unsafe { IsWellKnownSid(owner, WinBuiltinAdministratorsSid) } == 0
    {
        return Ok(DirectoryAcl::Unrecognized);
    }

    // Match the principals in the installer's protected DACL. Windows may map generic
    // access bits to file rights, so accept both forms of the read/execute permissions.
    let read_execute = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE | GENERIC_READ | GENERIC_EXECUTE;
    let inherit = (OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE) as u8;
    let mut admins_full = false;
    let mut system_full = false;
    let mut extra_grant = false;
    for index in 0..unsafe { (*acl).AceCount } {
        let mut entry = null_mut();
        check(unsafe { GetAce(acl, index.into(), &mut entry) }, "核验安装目录访问权限")?;
        let header = unsafe { &*entry.cast::<ACE_HEADER>() };
        if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE {
            return Ok(DirectoryAcl::Unrecognized);
        }
        let ace = unsafe { &*entry.cast::<ACCESS_ALLOWED_ACE>() };
        let sid = (&raw const ace.SidStart).cast_mut().cast();
        let full = matches!(ace.Mask, FILE_ALL_ACCESS | GENERIC_ALL);
        if unsafe { IsWellKnownSid(sid, WinBuiltinAdministratorsSid) } != 0 {
            admins_full |= full && header.AceFlags == inherit;
            continue;
        }
        if unsafe { IsWellKnownSid(sid, WinLocalSystemSid) } != 0 {
            system_full |= full && header.AceFlags == inherit;
            continue;
        }
        let read_only = ace.Mask & !read_execute == 0;
        if allow_user_read && read_only && unsafe { IsWellKnownSid(sid, WinBuiltinUsersSid) } != 0 {
            continue;
        }
        // Explorer can add an allow entry for the account with read/execute or full control.
        if allow_user_read || !(full || read_only) {
            return Ok(DirectoryAcl::Unrecognized);
        }
        extra_grant = true;
    }
    Ok(if !extra_grant {
        DirectoryAcl::Protected
    } else if admins_full && system_full {
        DirectoryAcl::Recoverable
    } else {
        DirectoryAcl::Unrecognized
    })
}

fn secure_directory(dir: &Path) -> Result<()> {
    create_secure_directory(dir, w!("O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;GRGX;;;BU)"))
}

fn create_secure_directory(dir: &Path, acl: windows_sys::core::PCWSTR) -> Result<()> {
    // Create the directory and its protected DACL atomically.
    let mut descriptor = SecurityDescriptor(null_mut());
    check(
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                acl,
                SDDL_REVISION_1,
                &mut descriptor.0,
                null_mut(),
            )
        },
        "创建安装目录权限",
    )?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    check(
        unsafe { CreateDirectoryW(wide(dir).as_ptr(), &attributes) },
        "创建受保护目录（已有目录不会覆盖）",
    )
}

fn open_data_directory(data: &Path) -> Result<Option<File>> {
    // Deny renames while privileged callers use the verified data path.
    let Some(handle) = open_directory(data, FILE_GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE)?
    else {
        return Ok(None);
    };
    if directory_acl(&handle, false)? != DirectoryAcl::Protected {
        return Err(format!("无法核验服务数据目录归属和 ACL：{}", data.display()));
    }
    Ok(Some(handle))
}

const DATA_ACL: PCWSTR = w!("O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");

fn prepare_data_directory(data: &Path) -> Result<File> {
    if let Some(handle) = open_data_directory(data)? {
        return Ok(handle);
    }
    create_secure_directory(data, DATA_ACL)?;
    open_data_directory(data)?.ok_or_else(|| format!("服务数据目录已不存在：{}", data.display()))
}

fn open_log_archive_root(root: &Path) -> Result<Option<File>> {
    let Some(handle) = open_directory(root, FILE_GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE)?
    else {
        return Ok(None);
    };
    if !is_owned_install_directory(&handle)? {
        return Err(format!("无法核验服务日志归档目录归属和 ACL：{}", root.display()));
    }
    Ok(Some(handle))
}

fn prepare_log_archive_root(root: &Path) -> Result<File> {
    if let Some(handle) = open_log_archive_root(root)? {
        return Ok(handle);
    }
    // Allow browsing the archive folder. Each subdirectory keeps its own ACL.
    create_secure_directory(root, w!("O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;;GRGX;;;BU)"))?;
    open_log_archive_root(root)?.ok_or_else(|| "服务日志归档目录已不存在，请重试".into())
}

// Only call with the install lock held and no registered service. Archive the whole
// directory because Explorer can change the ACL of existing files as well.
fn archive_data_directory_if_needed(data: &Path) -> Result<Option<PathBuf>> {
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
    let Some(handle) = open_directory(data, FILE_GENERIC_READ, share)? else {
        return Ok(None);
    };
    if directory_acl(&handle, false)? != DirectoryAcl::Recoverable {
        return Ok(None);
    }
    drop(handle);
    let Some(handle) = open_directory(data, FILE_GENERIC_READ | DELETE, share)? else {
        return Ok(None);
    };
    // Recheck the same handle used for the rename, which never follows the directory's contents.
    if directory_acl(&handle, false)? != DirectoryAcl::Recoverable {
        return Ok(None);
    }
    let root = data.with_file_name(LOG_ARCHIVE_DIR);
    let _root = prepare_log_archive_root(&root)?;
    let archive = root.join(backend::timestamp().replace(':', "-"));
    rename_directory(&handle, &archive)?;
    Ok(Some(archive))
}

fn rename_directory(handle: &File, target: &Path) -> Result<()> {
    let name = wide(target);
    let name_offset = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let name_bytes = size_of_val(name.as_slice());
    let size = name_offset + name_bytes;
    // FILE_RENAME_INFO ends in a variable-length UTF-16 name. Use aligned, zeroed
    // storage so RootDirectory is null and ReplaceIfExists is false.
    let mut buffer = vec![0usize; size.max(size_of::<FILE_RENAME_INFO>()).div_ceil(size_of::<usize>())];
    unsafe {
        let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        (*info).FileNameLength = (name_bytes - size_of::<u16>()) as u32;
        let name_target = buffer.as_mut_ptr().cast::<u8>().add(name_offset).cast::<u16>();
        std::ptr::copy_nonoverlapping(name.as_ptr(), name_target, name.len());
    }
    check(
        unsafe {
            SetFileInformationByHandle(handle.as_raw_handle(), FileRenameInfo, buffer.as_ptr().cast(), size as u32)
        },
        "归档旧服务日志目录",
    )
}

fn set_trigger(service: &Sc) -> Result<()> {
    let mut id = wide("USB\\VID_28DE&PID_2432");
    let mut data = SERVICE_TRIGGER_SPECIFIC_DATA_ITEM {
        dwDataType: SERVICE_TRIGGER_DATA_TYPE_STRING,
        cbData: (id.len() * 2) as u32,
        pData: id.as_mut_ptr().cast(),
    };
    let mut class = GUID_NDIS_LAN_CLASS;
    let mut trigger = SERVICE_TRIGGER {
        dwTriggerType: SERVICE_TRIGGER_TYPE_DEVICE_INTERFACE_ARRIVAL,
        dwAction: SERVICE_TRIGGER_ACTION_SERVICE_START,
        pTriggerSubtype: &mut class,
        cDataItems: 1,
        pDataItems: &mut data,
    };
    let info = SERVICE_TRIGGER_INFO {
        cTriggers: 1,
        pTriggers: &mut trigger,
        pReserved: null_mut(),
    };
    check(
        unsafe {
            ChangeServiceConfig2W(
                service.0,
                SERVICE_CONFIG_TRIGGER_INFO,
                (&info as *const SERVICE_TRIGGER_INFO).cast(),
            )
        },
        "设置设备到达触发器",
    )
}

fn configure_recovery(service: &Sc, enable: bool) {
    let mut actions = [
        SC_ACTION { Type: SC_ACTION_RESTART, Delay: 3_000 },
        SC_ACTION { Type: SC_ACTION_RESTART, Delay: 12_000 },
        SC_ACTION { Type: SC_ACTION_NONE, Delay: 0 },
    ];
    let info = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 3600,
        // With a non-null action pointer and zero actions, SCM clears the configuration.
        cActions: if enable { actions.len() as u32 } else { 0 },
        lpsaActions: actions.as_mut_ptr(),
        ..Default::default()
    };
    if let Err(error) = check(unsafe {
        ChangeServiceConfig2W(service.0, SERVICE_CONFIG_FAILURE_ACTIONS, (&raw const info).cast())
    }, if enable { "配置服务异常退出后的有限重启" } else { "清除服务异常重启配置" }) {
        report_event(&error);
    }
}

pub fn install() -> Result<String> {
    let _lock = InstallLock::acquire()?;
    install_locked()
}

fn install_locked() -> Result<String> {
    let manager = Sc::manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
    if manager.open(SERVICE_QUERY_CONFIG)?.is_some() {
        return Err("自动应用服务已存在；更新或解除暂停请先卸载再开启".into());
    }
    let dir = directory()?;
    clear_empty_install_directory(&dir)?;
    secure_directory(&dir)?;
    let result = (|| {
        let source = std::env::current_exe().map_err(|e| e.to_string())?;
        let data = data_directory()?;
        let archive = archive_data_directory_if_needed(&data)?;
        let _data = prepare_data_directory(&data)?;
        if let Err(error) = logs::Session::new(&data).and_then(|session| session.write("安装自动应用服务")) {
            report_event(&format!("写入安装日志失败：{error}"));
        }
        fs::copy(source, dir.join(EXE)).map_err(|e| e.to_string())?;
        // Disabled until trigger registration succeeds, so partial installation cannot run.
        let raw = unsafe {
            CreateServiceW(
                manager.0,
                NAME,
                wide(concat!(env!("CARGO_PKG_DESCRIPTION"), " 自动应用")).as_ptr(),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_DISABLED,
                SERVICE_ERROR_NORMAL,
                wide(command(&dir)).as_ptr(),
                null(),
                null_mut(),
                WLAN_SERVICE,
                null(),
                null(),
            )
        };
        if raw.is_null() {
            return Err(win_error("创建自动应用服务"));
        }
        let service = Sc(raw);
        if let Err(e) = set_trigger(&service) {
            if unsafe { DeleteService(service.0) } == 0 {
                return Err(format!("{e}；回滚失败，服务保持禁用，请通过关闭并卸载清理"));
            }
            return Err(e);
        }
        configure_recovery(&service, true);
        check(
            unsafe {
                ChangeServiceConfigW(
                    service.0,
                    SERVICE_NO_CHANGE,
                    SERVICE_DEMAND_START,
                    SERVICE_NO_CHANGE,
                    null(),
                    null(),
                    null_mut(),
                    null(),
                    null(),
                    null(),
                    null(),
                )
            },
            "启用触发服务",
        )?;
        // Apply to an already-connected device too; a trigger may have raced this call.
        start_service(&service, START_AFTER_INSTALL, "服务已安装，但首次启动失败；可关闭并卸载后重试")?;
        let mut message = format!(
            "自动应用服务已安装，已请求启动。日志：{}",
            data.display()
        );
        if let Some(archive) = archive {
            message.push_str(&format!("\n旧日志已归档：{}", archive.display()));
        }
        Ok(message)
    })();
    // Only remove our freshly-created files if there is no registered service left.
    if result.is_err() && matches!(manager.open(SERVICE_QUERY_CONFIG), Ok(None)) {
        let _ = fs::remove_file(dir.join(EXE));
        let _ = fs::remove_dir(&dir);
    }
    result
}

pub fn uninstall() -> Result<String> {
    let _lock = InstallLock::acquire()?;
    uninstall_locked(true)
}

pub fn cleanup_pending_uninstall() -> Result<String> {
    let _lock = InstallLock::acquire()?;
    uninstall_locked(false)
}

fn uninstall_locked(remove_registered: bool) -> Result<String> {
    let manager = Sc::manager(SC_MANAGER_CONNECT)?;
    let dir = directory()?;
    let access = if remove_registered { SERVICE_ALL_ACCESS } else { SERVICE_QUERY_CONFIG };
    let service = manager.open(access)?;
    let was_installed = service.is_some();
    if let Some(service) = service {
        if !remove_registered {
            return Err("自动应用服务已重新安装，请刷新后重试".into());
        }
        unregister_service(service, &dir)?;
    }
    // If a worker still has the installed image locked, leave its recovery
    // state on disk for the next cleanup attempt.
    let data = data_directory()?;
    let cleaned_install = cleanup_install_directory(&dir, &data)?;
    let archive = archive_data_directory_if_needed(&data)?;
    let mut cleaned_state = false;
    if archive.is_none() && has_runtime_state(&data)? {
        let _data = open_data_directory(&data)?.ok_or("服务数据目录已不存在，请重试")?;
        for name in STATE_FILES {
            cleaned_state |= remove_install_file(&data.join(name))?;
        }
    }
    if cleaned_install || was_installed || cleaned_state || archive.is_some() {
        let mut message = if was_installed && !manager.service_removed() {
            String::from("自动应用已禁用，安装副本已清理。Windows 服务注册仍在等待删除确认。")
        } else {
            String::from("自动应用已关闭并卸载，服务日志已保留。适配器当前运行时设置继续生效。")
        };
        if let Some(archive) = archive {
            message.push_str(&format!("\n旧日志已归档：{}", archive.display()));
        }
        Ok(message)
    } else {
        Ok("自动应用未安装".into())
    }
}

fn unregister_service(service: Sc, dir: &Path) -> Result<()> {
    verify_service(&service, dir)?;
    check(
        unsafe {
            ChangeServiceConfigW(
                service.0,
                SERVICE_NO_CHANGE,
                SERVICE_DISABLED,
                SERVICE_NO_CHANGE,
                null(),
                null(),
                null_mut(),
                null(),
                null(),
                null(),
                null(),
            )
        },
        "禁用自动应用",
    )?;
    configure_recovery(&service, false);
    let deadline = Instant::now() + Duration::from_secs(90);
    wait_for_service_stop(
        || Ok(query_service_status(&service)?.dwCurrentState),
        || {
            let mut status = SERVICE_STATUS::default();
            if unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        },
        || {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            thread::sleep(remaining.min(Duration::from_millis(200)));
            true
        },
    )?;
    if unsafe { DeleteService(service.0) } == 0
        && unsafe { GetLastError() } != ERROR_SERVICE_MARKED_FOR_DELETE
    {
        return Err(win_error("删除自动应用服务"));
    }
    Ok(())
}

fn wait_for_service_stop(
    mut current_state: impl FnMut() -> Result<u32>,
    mut request_stop: impl FnMut() -> io::Result<()>,
    mut wait: impl FnMut() -> bool,
) -> Result<()> {
    let mut stop_sent = false;
    loop {
        match current_state()? {
            SERVICE_STOPPED => return Ok(()),
            SERVICE_START_PENDING | SERVICE_STOP_PENDING => {}
            _ if !stop_sent => match request_stop() {
                Ok(()) => stop_sent = true,
                Err(e) if matches!(e.raw_os_error(), Some(code)
                    if code == ERROR_SERVICE_CANNOT_ACCEPT_CTRL as i32
                        || code == ERROR_SERVICE_NOT_ACTIVE as i32) => {}
                Err(e) => return Err(describe_error("服务已禁用，但停止失败；稍后再卸载", e)),
            },
            _ => {}
        }
        if !wait() {
            return Err("服务已禁用，但在等待期限内未停止；稍后再卸载".into());
        }
    }
}

fn check_install_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file()
            && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("无法检查安装文件 {}：{e}", path.display())),
        Ok(_) => Err(format!("安装路径不是普通文件，已保留：{}", path.display())),
    }
}

fn has_runtime_state(data: &Path) -> Result<bool> {
    for name in STATE_FILES {
        if check_install_file(&data.join(name))? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn archive_install_logs(dir: &Path, data: &Path) -> Result<()> {
    let mut names = Vec::new();
    for name in logs::LEGACY_SERVICE_LOGS {
        if check_install_file(&dir.join(name))? {
            names.push(name);
        }
    }
    if names.is_empty() {
        return Ok(());
    }
    let root = data.with_file_name(LOG_ARCHIVE_DIR);
    let _root = prepare_log_archive_root(&root)?;
    let archive = root.join(format!("{}-legacy", backend::timestamp().replace(':', "-")));
    create_secure_directory(&archive, DATA_ACL)?;
    let _archive = open_data_directory(&archive)?.ok_or("旧日志归档目录已不存在，请重试")?;
    for name in names {
        let source = dir.join(name);
        // Never replace an existing file. On different volumes Windows can
        // report a successful copy even if it couldn't remove the source.
        check(unsafe {
            MoveFileExW(wide(&source).as_ptr(), wide(archive.join(name)).as_ptr(),
                MOVEFILE_COPY_ALLOWED | MOVEFILE_WRITE_THROUGH)
        }, &format!("归档旧服务日志 {}", source.display()))?;
        if check_install_file(&source)? {
            return Err(format!("旧日志已复制，但原文件仍在，请重试清理：{}", source.display()));
        }
    }
    Ok(())
}

fn cleanup_install_directory(dir: &Path, data: &Path) -> Result<bool> {
    let Some(handle) = open_install_directory(dir, true)? else {
        return Ok(false);
    };
    if !is_owned_install_directory(&handle)? {
        return Err(format!("无法核验服务安装目录归属，已保留：{}", dir.display()));
    }

    archive_install_logs(dir, data)?;
    for name in INSTALL_FILES {
        remove_install_file(&dir.join(name))?;
    }
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    check(
        unsafe {
            SetFileInformationByHandle(
                handle.as_raw_handle(), FileDispositionInfo,
                (&raw const disposition).cast(), size_of_val(&disposition) as u32,
            )
        },
        "删除空的服务安装目录",
    )?;
    Ok(true)
}

fn remove_install_file(file: &Path) -> Result<bool> {
    if !check_install_file(file)? {
        return Ok(false);
    }
    // A service image that is still mapped must fail deletion. A POSIX
    // unlink of its directory entry would not establish that the worker exited.
    let image_path = (file.file_name() == Some(OsStr::new(EXE))).then(|| wide(file));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let removed = match &image_path {
            Some(path) if unsafe { DeleteFileW(path.as_ptr()) } == 0 => Err(io::Error::last_os_error()),
            Some(_) => Ok(()),
            None => fs::remove_file(file),
        };
        match removed {
            Ok(()) => return Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(200)),
            Err(e) => return Err(format!("未能删除残留文件 {}，可重试清理：{e}", file.display())),
        }
    }
}

fn log(run: &Run, text: &str) {
    if !run.log_failed.get()
        && let Some(logs) = &run.logs
        && let Err(error) = logs.write(text)
    {
        run.log_failed.set(true);
        report_event(&format!("run={} 写入服务日志失败：{error}", run.id));
    }
}

fn ensure_unpaused(run: &Run) -> Result<()> {
    if run
        .state_dir
        .join(PAUSED)
        .try_exists()
        .map_err(|e| e.to_string())?
    {
        return Err(
            "自动应用已暂停：上次操作部分生效、结果不确定或被中断。请查看日志，手动复查后卸载并重新开启。"
                .into(),
        );
    }
    Ok(())
}

pub(crate) fn mark_driver_write(dir: &Path, id: &str, pnp: &str) -> Result<()> {
    journal::transition(dir, id, pnp, RecoveryStage::AwaitingPermit, RecoveryStage::Applying)
}

pub(crate) fn mark_diagnostic_completed(dir: &Path, id: &str, pnp: &str) -> Result<()> {
    journal::transition(dir, id, pnp, RecoveryStage::Applying, RecoveryStage::ReadbackPending)
}

pub(crate) fn mark_readback_started(dir: &Path, id: &str, pnp: &str) -> Result<()> {
    journal::transition(dir, id, pnp, RecoveryStage::ReadbackPending, RecoveryStage::Applying)
}

pub(crate) fn mark_driver_result(dir: &Path, id: &str, pnp: &str, outcome: SettingOutcome) -> Result<()> {
    let stage = match outcome {
        SettingOutcome::Applied => RecoveryStage::Verified,
        SettingOutcome::Rejected | SettingOutcome::NotApplied => RecoveryStage::Rejected,
        SettingOutcome::PartiallyApplied => RecoveryStage::Review,
        SettingOutcome::Uncertain => return Ok(()),
    };
    journal::transition(dir, id, pnp, RecoveryStage::ReadbackPending, stage)
}

pub(crate) fn recovery_state(dir: &Path, id: &str, pnp: &str) -> Result<(RecoveryStage, bool)> {
    match journal::read(dir)? {
        Some(record) if record.id == id && record.pnp == pnp => {
            // A lower system uptime proves the old kernel/driver instance is gone.
            // A higher value provides no proof and keeps recovery conservative.
            Ok((record.stage, (unsafe { GetTickCount64() }) < record.uptime_ms))
        }
        _ => Err("恢复目标与自动应用保护状态不符".into()),
    }
}

pub(crate) fn driver_worker(args: &[String]) -> Result<()> {
    diagnostics::install_hook("service-driver-worker");
    let result = std::panic::catch_unwind(|| {
        let [run_id, parent, rest @ ..] = args else { return Err("缺少服务辅助进程参数".into()); };
        let parent: u32 = parent.parse().map_err(|_| "服务父进程 ID 无效")?;
        if run_id.is_empty() || run_id.len() > 32
            || !run_id.bytes().all(|byte| byte.is_ascii_digit() || byte == b'-')
            || !rest.first().is_some_and(|mode| matches!(mode.as_str(), "enumerate" | "automatic" | "recover"))
        {
            return Err("服务辅助进程参数无效".into());
        }
        let (owner, started) = run_id.split_once('-').ok_or("缺少服务父进程创建时间")?;
        let started = started.parse::<u64>().map_err(|_| "服务父进程创建时间无效")?;
        if owner.parse::<u32>().ok() != Some(parent) || started == 0 {
            return Err("服务父进程与运行 ID 不符".into());
        }
        let rest = if let Some((watch, args)) = rest.split_last()
            && watch == crate::windows_process::WATCH_SERVICE_PARENT
        {
            crate::windows_process::watch_service_parent(parent, started)
                .map_err(|error| format!("无法监控服务父进程：{error}"))?;
            args
        } else {
            rest
        };
        let dir = data_directory()?;
        // Inherited arguments carry correlation only. They never choose a privileged path.
        let directory = open_data_directory(&dir)?.ok_or("服务数据目录不存在")?;
        diagnostics::set_context(dir.clone(), directory, run_id.clone(), parent, "service-driver-worker");
        backend::worker_inner(rest, Some(&dir))
    });
    match result {
        Ok(result) => result,
        Err(payload) => {
            // A custom payload can panic on drop. This worker exits on Err.
            std::mem::forget(payload);
            Err("驱动辅助进程发生 Rust panic；详情见服务崩溃日志".into())
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Attempt {
    Complete,
    Contended,
    NotReady(String),
    AdapterFailed(String),
    Cancelled { submitted: bool },
}

fn attempt_once(
    run: &Run,
    adapter: &backend::Adapter,
    ready_deadline: Instant,
    attempt: impl FnOnce(&mut backend::AuthorizeCommit<'_>) -> Option<backend::Report>,
) -> Result<Attempt> {
    ensure_unpaused(run)?;
    let marker = run.state_dir.join(PAUSED);
    let mut requested_permit = false;
    let mut storage_failed = false;
    let mut submitted = false;
    let report = attempt(&mut |submit| {
        requested_permit = true;
        worker_stage(WorkerStage::AwaitPermit);
        if let Err(error) = journal::arm(&run.state_dir, &adapter.id, &adapter.pnp, unsafe { GetTickCount64() }) {
            storage_failed = true;
            return Err(io::Error::new(error.kind(), format!("无法建立执行保护标记：{error}")));
        }
        let result = authorize_commit(&mut || {
            if Instant::now() >= ready_deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "等待适配器就绪超时，未提交设置"));
            }
            submitted = true;
            worker_stage(WorkerStage::PermitSent);
            submit()
        });
        if !submitted {
            fs::remove_file(&marker)?;
        }
        result
    });
    let Some(report) = report else {
        return Ok(Attempt::Contended);
    };
    let cleanup = if submitted && (report.status.is_ok() || report.outcome == Outcome::ConfirmedFailure) {
        fs::remove_file(marker)
    } else {
        Ok(())
    };
    for line in &report.logs {
        log(run, line);
    }
    log(
        run,
        &format!(
            "执行结果：{:?}；uncertain={}",
            report.status,
            submitted && matches!(report.outcome, Outcome::Uncertain | Outcome::Cancelled)
        ),
    );
    cleanup.map_err(|e| e.to_string())?;
    match report.outcome {
        Outcome::PartiallyApplied => return Err("设置部分生效，自动应用暂停；请查看前后状态".into()),
        Outcome::Uncertain => return Err("操作结果不确定，自动应用暂停；没有重发".into()),
        Outcome::Cancelled => return Ok(Attempt::Cancelled { submitted }),
        _ => {}
    }
    match report.status {
        Ok(_) => Ok(Attempt::Complete),
        Err(e) if storage_failed => Ok(Attempt::NotReady(e)),
        Err(e) if !requested_permit && report.outcome == Outcome::NotReady => Ok(Attempt::NotReady(e)),
        Err(e) if !requested_permit || (submitted && report.outcome == Outcome::ConfirmedFailure) => {
            Ok(Attempt::AdapterFailed(e))
        }
        // Permit/marker errors and other failures after submission still stop the batch.
        Err(e) => Err(format!("本次失败，不重发：{e}")),
    }
}

#[derive(Default)]
struct Control {
    stop: bool,
    stop_reported: bool,
    pending: bool,
    finishing: bool,
}
impl Control {
    fn trigger(&mut self) -> u32 {
        if self.finishing || self.stop {
            ERROR_SHUTDOWN_IN_PROGRESS
        } else {
            self.pending = true;
            NO_ERROR
        }
    }
    fn authorize_commit(&self, submit: &mut dyn FnMut() -> io::Result<()>) -> io::Result<()> {
        if self.stop {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "已收到服务停止请求"));
        }
        submit()
    }
    fn finish_unless_pending(&mut self) -> bool {
        if self.pending && !self.stop {
            self.pending = false;
            false
        } else {
            self.finishing = true;
            true
        }
    }
}
static CONTROL: Mutex<Control> = Mutex::new(Control {
    stop: false,
    stop_reported: false,
    pending: false,
    finishing: false,
});

static STATUS_HANDLE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

unsafe extern "system" fn handler(code: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
    let Ok(mut control) = CONTROL.lock() else {
        return ERROR_SHUTDOWN_IN_PROGRESS;
    };
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            control.stop = true;
            NO_ERROR
        }
        SERVICE_CONTROL_TRIGGEREVENT => control.trigger(),
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}
fn stopping() -> bool {
    let Ok(mut control) = CONTROL.lock() else { return true; };
    let stop = control.stop;
    let report = stop && !control.stop_reported;
    control.stop_reported |= report;
    drop(control);
    if report {
        let handle = STATUS_HANDLE.load(Ordering::Acquire);
        if !handle.is_null()
            && let Err(error) = report_status(handle, SERVICE_STOP_PENDING, NO_ERROR, 0)
        {
            report_event(&error);
        }
    }
    stop
}
fn authorize_commit(submit: &mut dyn FnMut() -> io::Result<()>) -> io::Result<()> {
    // Serialize STOP with granting the one-byte permit, never with the driver call.
    CONTROL.lock().map_err(|_| io::Error::other("服务控制锁不可用"))?.authorize_commit(submit)
}
fn readiness_delay(deadline: Instant, stopping: &impl Fn() -> bool) -> bool {
    let end = deadline.min(Instant::now() + Duration::from_secs(2));
    loop {
        if stopping() {
            return false;
        }
        let remaining = end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return true;
        }
        thread::sleep(remaining.min(Duration::from_millis(100)));
    }
}

#[derive(Debug, Eq, PartialEq)]
enum BatchCompletion {
    Finished,
    Cancelled { submitted: bool },
}

fn recover_pending(
    run: &Run, deadline: Instant, trace: backend::ServiceTrace<'_>,
) -> Result<Option<(journal::Record, Recovery)>> {
    let Some(record) = journal::read(&run.state_dir)? else { return Ok(None); };
    log(run, &format!("恢复上次自动应用 {} · {:?}", record.id, record.stage));
    worker_stage(WorkerStage::Recovery);
    let mut last_wait = None;
    loop {
        if stopping() || Instant::now() >= deadline {
            return Err("自动应用暂停：未能在恢复期限内核验上次写入；未重发".into());
        }
        let outcome = backend::try_recover(
            &record.id, &record.pnp, deadline.min(Instant::now() + Duration::from_secs(24)), stopping, trace,
        ).map_err(|error| format!("自动应用暂停：{error}"))?;
        let wait = match outcome {
            None => "仍有实例持有驱动诊断锁".into(),
            Some(Recovery::Waiting(reason)) => reason,
            Some(outcome) => {
                fs::remove_file(run.state_dir.join(PAUSED))
                    .map_err(|error| format!("清除已核验的保护状态失败：{error}"))?;
                log(run, &format!("恢复结果 {} · {outcome:?}", record.id));
                return Ok(Some((record, outcome)));
            }
        };
        if last_wait.as_ref() != Some(&wait) {
            log(run, &format!("等待恢复：{wait}"));
            last_wait = Some(wait);
        }
        readiness_delay(deadline, &stopping);
    }
}

fn service_enumerate(deadline: Instant, trace: backend::ServiceTrace<'_>) -> Result<Vec<backend::Adapter>> {
    worker_stage(WorkerStage::Enumerate);
    backend::enumerate_until(deadline.min(Instant::now() + Duration::from_secs(24)), stopping, Some(trace))
}

fn wait_for_adapters(
    mut wait: impl FnMut() -> bool,
    mut enumerate: impl FnMut() -> Result<Vec<backend::Adapter>>,
    mut warn: impl FnMut(&str),
) -> Result<Vec<backend::Adapter>> {
    let mut last_result = Err("就绪期限内未完成枚举".into());
    while wait() {
        last_result = enumerate();
        match &last_result {
            Ok(items) if !items.is_empty() => return last_result,
            Ok(_) => {}
            Err(error) => warn(error),
        }
    }
    // An empty list from a successful enumeration is normal while waiting for a device trigger.
    last_result.map_err(|error| format!("等待适配器就绪超时；未发送设置：{error}"))
}

fn apply_batch(dir: &Run) -> Result<BatchCompletion> {
    if stopping() {
        return Ok(BatchCompletion::Cancelled { submitted: false });
    }
    let deadline = Instant::now() + READY_TIMEOUT;
    let log_worker = |text: &str| log(dir, text);
    let trace = backend::ServiceTrace { run_id: &dir.id, log: &log_worker };
    let recovered = recover_pending(dir, deadline, trace)?;
    let adapters = wait_for_adapters(
        || readiness_delay(deadline, &stopping) && Instant::now() < deadline,
        || service_enumerate(deadline, trace),
        |error| {
            if !stopping() {
                log(dir, &format!("[WARN] 等待无线接口：{error}"));
            }
        },
    );
    if stopping() {
        return Ok(BatchCompletion::Cancelled { submitted: false });
    }
    let mut adapters = adapters?;
    if adapters.is_empty() {
        log(dir, "未发现 Steam Frame 接收器，等待 Windows 设备到达触发");
    }
    let mut rejected = None;
    // An earlier durable verification still settles that write. The normal
    // baseline check runs for this trigger because a reboot or replug can
    // reset the adapter after that verification.
    if let Some((record, recovery)) = recovered
        && matches!(recovery, Recovery::Applied | Recovery::Rejected)
    {
        adapters.retain(|adapter| adapter.pnp != record.pnp);
        if recovery == Recovery::Rejected {
            rejected = Some(format!("{}：上次写入已被驱动拒绝或确认未生效；未重发", record.id));
        }
    }
    let result = apply_adapters(
        dir, adapters, deadline, stopping,
        |adapter, authorize| {
            worker_stage(WorkerStage::CheckDevice);
            backend::try_auto_operate(adapter, deadline, stopping, authorize, trace)
        },
        || recover_pending(dir, Instant::now() + RECOVERY_TIMEOUT, trace)
            .map(|recovered| recovered.map(|(_, outcome)| outcome)),
        |pending| {
            if let Ok(current) = service_enumerate(deadline, trace) {
                for adapter in pending {
                    let mut matches = current.iter().filter(|item| item.pnp == adapter.pnp);
                    if let (Some(current), None) = (matches.next(), matches.next()) {
                        *adapter = current.clone();
                    }
                }
            }
        },
    )?;
    if result == BatchCompletion::Finished && let Some(error) = rejected {
        return Err(error);
    }
    Ok(result)
}

fn apply_adapters(
    dir: &Run,
    adapters: Vec<backend::Adapter>,
    deadline: Instant,
    stopping: impl Fn() -> bool,
    mut operate: impl FnMut(&backend::Adapter, &mut backend::AuthorizeCommit<'_>) -> Option<backend::Report>,
    mut recover: impl FnMut() -> Result<Option<Recovery>>,
    mut refresh: impl FnMut(&mut [backend::Adapter]),
) -> Result<BatchCompletion> {
    let mut failures = Vec::new();
    let mut pending = adapters;
    loop {
        let mut retry = Vec::new();
        let mut needs_refresh = false;
        for adapter in pending {
            if stopping() {
                return Ok(BatchCompletion::Cancelled { submitted: false });
            }
            if !adapter.driver_pending && let Err(reason) = &adapter.compatibility {
                log(dir, &format!("[WARN] 跳过 {}：{reason}", adapter.id));
                failures.push(format!("{}：{reason}", adapter.id));
                continue;
            }
            if Instant::now() >= deadline {
                return Err(format!("等待适配器 {} 就绪超时；未向该适配器提交设置", adapter.id));
            }
            log(dir, &format!("自动检查 {} / {}", adapter.id, adapter.pnp));
            let attempt = match attempt_once(dir, &adapter, deadline, |authorize| operate(&adapter, authorize)) {
                Ok(attempt) => attempt,
                Err(_) if stopping() => return Ok(BatchCompletion::Cancelled {
                    submitted: dir.state_dir.join(PAUSED).is_file(),
                }),
                Err(error) => match recover()? {
                    Some(Recovery::Applied | Recovery::VerifiedEarlier) => Attempt::Complete,
                    Some(Recovery::NotSubmitted | Recovery::SystemRestarted) => {
                        Attempt::NotReady("先前命令已无进行中的写入；可重新准备".into())
                    }
                    Some(Recovery::Rejected) => Attempt::AdapterFailed(error),
                    None | Some(Recovery::Waiting(_)) => return Err(error),
                },
            };
            match attempt {
                Attempt::Complete => {}
                Attempt::Contended => {
                    log(dir, "另一实例正在操作；仅等待互斥锁，尚未访问设备");
                    retry.push(adapter);
                }
                Attempt::NotReady(error) => {
                    log(dir, &format!("[WARN] 适配器 {} 尚未就绪：{error}", adapter.id));
                    needs_refresh = true;
                    retry.push(adapter);
                }
                Attempt::AdapterFailed(error) => failures.push(format!("{}：{error}", adapter.id)),
                Attempt::Cancelled { submitted } => return Ok(BatchCompletion::Cancelled { submitted }),
            }
        }
        if retry.is_empty() {
            break;
        }
        if !readiness_delay(deadline, &stopping) {
            return Ok(BatchCompletion::Cancelled { submitted: false });
        }
        if needs_refresh {
            refresh(&mut retry);
        }
        pending = retry;
    }
    if failures.is_empty() {
        Ok(BatchCompletion::Finished)
    } else {
        Err(format!("以下适配器自动应用失败：{}", failures.join("；")))
    }
}

fn service_status(state: u32, exit: u32, service_exit: u32) -> SERVICE_STATUS {
    let pending = matches!(state, SERVICE_START_PENDING | SERVICE_STOP_PENDING);
    SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_TRIGGEREVENT
        } else {
            0
        },
        dwWin32ExitCode: exit,
        dwServiceSpecificExitCode: service_exit,
        dwCheckPoint: u32::from(pending),
        dwWaitHint: if pending { 15_000 } else { 0 },
    }
}

fn report_status(handle: SERVICE_STATUS_HANDLE, state: u32, exit: u32, service_exit: u32) -> Result<()> {
    let status = service_status(state, exit, service_exit);
    check(unsafe { SetServiceStatus(handle, &status) }, "报告服务状态")
}

/// Both pointers must refer to NUL-terminated strings.
unsafe fn matches_service_arg(argument: PCWSTR, expected: PCWSTR) -> bool {
    let mut index = 0;
    loop {
        let (actual, expected) = unsafe { (*argument.add(index), *expected.add(index)) };
        if actual != expected {
            return false;
        }
        if actual == 0 {
            return true;
        }
        index += 1;
    }
}

/// `argv` must be the SCM's argument array of `argc` NUL-terminated strings.
unsafe fn service_start_source(argc: u32, argv: *const PWSTR) -> &'static str {
    const UNKNOWN: &str = "未标记的启动请求";
    if argc < 2 || argv.is_null() {
        return UNKNOWN;
    }
    let mut argument = unsafe { *argv.add(1) };
    // StartServiceW documents passing the service name in its input vector.
    // Also accept a vector where the dispatcher prepends the name again.
    if argc >= 3 && !argument.is_null() && unsafe { matches_service_arg(argument, NAME) } {
        argument = unsafe { *argv.add(2) };
    }
    if argument.is_null() {
        return UNKNOWN;
    }
    [
        (SERVICE_TRIGGER_STARTED_ARGUMENT, "Windows 设备接口到达触发"),
        (START_AFTER_INSTALL, "安装后由程序主动启动"),
        (START_AFTER_UPDATE, "更新后由程序主动启动"),
        (START_UPDATE_RETRY, "程序重试更新后的启动"),
    ]
    .into_iter()
    .find_map(|(expected, source)| {
        unsafe { matches_service_arg(argument, expected) }.then_some(source)
    })
    .unwrap_or(UNKNOWN)
}

fn initialize_run(
    state_dir: PathBuf, log_dir: &Path, source: &str, report_ready: impl FnOnce() -> Result<()>,
) -> Result<Run> {
    let run = Run::new(state_dir, log_dir);
    // The device trigger is the same during boot enumeration and later device arrivals.
    let uptime = unsafe { GetTickCount64() } / 1000;
    log(&run, &format!("自动应用服务启动 · 来源 {source} · 系统已运行 {uptime} 秒 · run={} · version={} · commit={}",
        run.id, env!("CARGO_PKG_VERSION"), option_env!("STEAM_FRAME_BUILD_COMMIT").unwrap_or("unknown")));
    report_ready()?;
    if let Err(error) = logs::prune_service_panic_logs(log_dir) {
        log(&run, &format!("[WARN] 清理历史崩溃日志失败：{error}"));
    }
    // StartServiceW only acknowledges the request. Leave the marker intact
    // until the service has initialized its logs and reported readiness.
    clear_pending_start(&run, &run.state_dir);
    Ok(run)
}

fn clear_pending_start(run: &Run, dir: &Path) {
    // A device trigger can start the new copy while the updater still denies
    // deletion. Retry briefly, then leave the marker for a later start.
    if let Err(error) = remove_install_file(&dir.join(UPDATE_START_PENDING)) {
        log(run, &format!("暂未清除待启动状态：{error}"));
    }
}

fn report_startup_failure(error: &str) {
    report_event(&format!("自动应用服务启动失败：{error}"));
}

fn report_event(message: &str) {
    // The Application event can be written even when the configured log is unavailable.
    let source = unsafe { RegisterEventSourceW(null(), NAME) };
    if !source.is_null() {
        let text = wide(message);
        let strings = [text.as_ptr()];
        let written = unsafe {
            let written = ReportEventW(source, EVENTLOG_ERROR_TYPE, 0, STARTUP_FAILURE,
                null_mut(), 1, 0, strings.as_ptr(), null());
            DeregisterEventSource(source);
            written
        };
        if written != 0 {
            return;
        }
    }
    let _ = writeln!(io::stderr(), "{message}");
}

fn run_service(dir: &Run) -> Result<()> {
    let mut failed = false;
    let completion = loop {
        let completion = match apply_batch(dir) {
            Ok(completion) => completion,
            Err(e) => {
                failed = true;
                log(dir, &format!("[ERROR] {e}"));
                BatchCompletion::Finished
            }
        };
        // Serialize the last pending-event check with the SCM callback. Events
        // after this point return SHUTDOWN_IN_PROGRESS and are requeued by SCM.
        if CONTROL.lock().map_or(true, |mut s| s.finish_unless_pending()) {
            break completion;
        }
        log(dir, "收到新的设备到达通知，再次检查状态");
    };
    log(dir, match completion {
        BatchCompletion::Cancelled { submitted: true } => {
            failed = true;
            "[ERROR] 收到停止请求，已发出写入许可，结果待确认；自动应用暂停"
        }
        BatchCompletion::Cancelled { submitted: false } => "收到停止请求，本次取消未提交设置",
        BatchCompletion::Finished if failed => "本次处理结束，存在失败，服务退出",
        BatchCompletion::Finished => "本次处理正常完成，服务退出",
    });
    if failed {
        Err("本次存在失败，详情见执行日志".into())
    } else {
        Ok(())
    }
}

unsafe extern "system" fn service_main(argc: u32, argv: *mut PWSTR) {
    if let Err(_payload) = std::panic::catch_unwind(|| unsafe { service_main_inner(argc, argv) }) {
        // The hook recorded the first panic. Let SCM restart an abnormal exit
        // from a clean process, without unwinding through the Win32 callback.
        std::process::exit(ERROR_GEN_FAILURE as i32);
    }
}

unsafe fn service_main_inner(argc: u32, argv: *mut PWSTR) {
    let source = unsafe { service_start_source(argc, argv) };
    let handle = unsafe { RegisterServiceCtrlHandlerExW(NAME, Some(handler), null()) };
    if handle.is_null() {
        report_startup_failure(&format!("来源 {source} · {}", win_error("注册服务控制处理程序")));
        return;
    }
    STATUS_HANDLE.store(handle, Ordering::Release);
    let started = (|| -> Result<Run> {
        report_status(handle, SERVICE_START_PENDING, NO_ERROR, 0)?;
        let installed = directory()?;
        let data = data_directory()?;
        let data_handle = open_data_directory(&data)?
            .ok_or_else(|| format!("服务数据目录不存在：{}", data.display()))?;
        diagnostics::set_context(data.clone(), data_handle, diagnostics::run_id(), 0, "service");
        if check_install_file(&installed.join(PAUSED))? {
            return Err("旧版服务处于暂停状态，请复查后卸载并重新开启".into());
        }
        let run = initialize_run(data.clone(), &data, source, || {
            report_status(handle, SERVICE_RUNNING, NO_ERROR, 0)
        })?;
        // Old pending state survives a failed update until the new copy is ready.
        clear_pending_start(&run, &installed);
        Ok(run)
    })();
    let (exit, startup_error) = match started {
        Ok(run) if run_service(&run).is_ok() => (NO_ERROR, None),
        Ok(_) => (ERROR_GEN_FAILURE, None),
        Err(error) => (ERROR_SERVICE_SPECIFIC_ERROR, Some(error)),
    };
    let service_exit = if let Some(error) = startup_error {
        report_startup_failure(&format!("来源 {source} · {error}"));
        STARTUP_FAILURE
    } else {
        0
    };
    // Serialize with the handler so STOP_PENDING cannot follow STOPPED.
    worker_stage(WorkerStage::Shutdown);
    stopping();
    {
        let mut control = CONTROL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        control.finishing = true;
        STATUS_HANDLE.store(null_mut(), Ordering::Release);
    }
    if let Err(error) = report_status(handle, SERVICE_STOPPED, exit, service_exit) {
        report_event(&error);
    }
}

pub fn dispatch() -> Result<()> {
    diagnostics::install_hook("service");
    // This entry point does nothing unless launched by the Service Control Manager.
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: NAME as *mut u16,
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: null_mut(),
            lpServiceProc: None,
        },
    ];
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    let launched_outside_scm =
        error.raw_os_error() == Some(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT as i32);
    let error = describe_error("连接服务管理器", error);
    if !launched_outside_scm {
        report_startup_failure(&error);
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_timeout_distinguishes_an_empty_inventory_from_a_failed_query() {
        let mut attempts = 0..2;
        let mut results = [Err("WLAN not ready".into()), Ok(Vec::new())].into_iter();
        let adapters = wait_for_adapters(
            || attempts.next().is_some(),
            || results.next().unwrap(),
            |_| {},
        ).unwrap();
        assert!(adapters.is_empty());

        let mut attempts = 0..2;
        let mut results = [Ok(Vec::new()), Err("CIM query failed".into())].into_iter();
        let result = wait_for_adapters(
            || attempts.next().is_some(),
            || results.next().unwrap(),
            |_| {},
        );
        assert!(matches!(result, Err(error) if error.contains("CIM query failed")));
    }

    #[test]
    fn service_start_source_classifies_only_known_arguments() {
        for (argument, source) in [
            (SERVICE_TRIGGER_STARTED_ARGUMENT, "Windows 设备接口到达触发"),
            (START_AFTER_INSTALL, "安装后由程序主动启动"),
            (START_AFTER_UPDATE, "更新后由程序主动启动"),
            (START_UPDATE_RETRY, "程序重试更新后的启动"),
            (w!("TriggerStartedExtra"), "未标记的启动请求"),
            (w!("TriggerStarte"), "未标记的启动请求"),
            (w!(""), "未标记的启动请求"),
        ] {
            let args = [NAME.cast_mut(), argument.cast_mut()];
            assert_eq!(unsafe { service_start_source(2, args.as_ptr()) }, source);
        }
        let args = [NAME.cast_mut(), NAME.cast_mut(), START_AFTER_INSTALL.cast_mut()];
        assert_eq!(unsafe { service_start_source(3, args.as_ptr()) }, "安装后由程序主动启动");

        let args = [NAME.cast_mut()];
        assert_eq!(unsafe { service_start_source(1, args.as_ptr()) }, "未标记的启动请求");
    }

    #[test]
    fn pending_start_survives_failed_initialization_until_service_is_ready() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(UPDATE_START_PENDING);
        fs::write(&marker, []).unwrap();

        let bad_log_dir = dir.path().join("not-a-directory");
        fs::write(&bad_log_dir, []).unwrap();
        let run = initialize_run(dir.path().into(), &bad_log_dir, "安装后由程序主动启动", || Ok(())).unwrap();
        assert!(run.logs.is_none());
        assert!(!marker.exists(), "a log failure must not prevent readiness");
        fs::write(&marker, []).unwrap();

        let log_dir = dir.path().join("logs");
        assert!(initialize_run(dir.path().into(), &log_dir, "安装后由程序主动启动", || Err("SCM failure".into())).is_err());
        assert!(marker.exists());

        let run = initialize_run(dir.path().into(), &log_dir, "安装后由程序主动启动", || {
            assert!(marker.exists());
            Ok(())
        }).unwrap();
        assert!(!marker.exists());
        assert!(logs::read(&log_dir).unwrap().contains("来源 安装后由程序主动启动 · 系统已运行"));
        drop(run);
    }

    #[test]
    fn a_locked_update_marker_does_not_prevent_startup() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(UPDATE_START_PENDING);
        let update_handle = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ)
            .open(&marker)
            .unwrap();

        let run = initialize_run(dir.path().into(), &dir.path().join("logs"), "程序重试更新后的启动", || Ok(()))
            .unwrap();
        assert!(marker.exists(), "the updater still holds the marker open");
        assert!(logs::read(&dir.path().join("logs")).unwrap().contains("暂未清除待启动状态"));

        drop(update_handle);
        clear_pending_start(&run, dir.path());
        assert!(!marker.exists());
    }

    #[test]
    fn uninstall_waits_to_send_stop_until_start_pending_finishes() {
        let mut states = [SERVICE_START_PENDING, SERVICE_START_PENDING, SERVICE_RUNNING,
            SERVICE_STOP_PENDING, SERVICE_STOPPED].into_iter();
        let mut stops = 0;
        wait_for_service_stop(|| Ok(states.next().unwrap()), || {
            stops += 1;
            Ok(())
        }, || true).unwrap();
        assert_eq!(stops, 1);
        assert!(states.next().is_none());
    }

    #[test]
    fn uninstall_accepts_a_service_that_exits_while_starting() {
        let mut states = [SERVICE_START_PENDING, SERVICE_STOPPED].into_iter();
        wait_for_service_stop(|| Ok(states.next().unwrap()), || {
            panic!("no stop request is needed")
        }, || true).unwrap();
        assert!(states.next().is_none());
    }

    #[test]
    fn uninstall_rechecks_state_after_a_stop_race_and_bounds_the_wait() {
        let mut states = [SERVICE_RUNNING, SERVICE_STOP_PENDING, SERVICE_STOPPED].into_iter();
        let mut stops = 0;
        wait_for_service_stop(|| Ok(states.next().unwrap()), || {
            stops += 1;
            Err(io::Error::from_raw_os_error(ERROR_SERVICE_CANNOT_ACCEPT_CTRL as i32))
        }, || true).unwrap();
        assert_eq!(stops, 1);

        let result = wait_for_service_stop(|| Ok(SERVICE_START_PENDING), || {
            panic!("SCM does not accept stop while starting")
        }, || false);
        assert!(result.is_err());
    }

    #[test]
    fn scm_status_distinguishes_startup_failure_from_idle_and_apply_failure() {
        let mut status = SERVICE_STATUS {
            dwCurrentState: SERVICE_STOPPED,
            dwWin32ExitCode: ERROR_SERVICE_SPECIFIC_ERROR,
            dwServiceSpecificExitCode: STARTUP_FAILURE,
            ..Default::default()
        };
        assert_eq!(startup_failure(&status), Some(StartupFailure::Initialization));
        status.dwCurrentState = SERVICE_START_PENDING;
        assert_eq!(startup_failure(&status), None);
        status.dwCurrentState = SERVICE_STOPPED;
        for code in [NO_ERROR, ERROR_SERVICE_NEVER_STARTED, ERROR_GEN_FAILURE] {
            status.dwWin32ExitCode = code;
            assert_eq!(startup_failure(&status), None);
        }
        for code in [ERROR_SERVICE_DEPENDENCY_FAIL, ERROR_SERVICE_REQUEST_TIMEOUT, ERROR_BAD_EXE_FORMAT] {
            status.dwWin32ExitCode = code;
            assert_eq!(startup_failure(&status), Some(StartupFailure::Scm(code)));
        }
    }

    #[test]
    fn stop_during_baseline_denies_the_write_permit() {
        let mut control = Control::default();
        let mut submissions = 0;
        let mut submit = || {
            submissions += 1;
            Ok(())
        };
        control.stop = true;
        let status = service_status(SERVICE_STOP_PENDING, NO_ERROR, 0);
        assert_eq!(status.dwCurrentState, SERVICE_STOP_PENDING);
        assert_eq!(status.dwControlsAccepted, 0);
        assert!(status.dwCheckPoint > 0);
        assert!(status.dwWaitHint > 0);
        assert_eq!(control.authorize_commit(&mut submit).unwrap_err().kind(), io::ErrorKind::Interrupted);
        control.stop = false;
        control.authorize_commit(&mut submit).unwrap();
        assert_eq!(submissions, 1);
    }
    #[test]
    fn service_copy_mismatch_is_detected() {
        let bytes = vec![b'x'; 140 * 1024];
        let mut changed = bytes.clone();
        changed[130 * 1024] = b'y';
        assert_eq!(sha256(bytes.as_slice()).unwrap(), <[u8; 32]>::from(Sha256::digest(&bytes)));
        assert_ne!(sha256(bytes.as_slice()).unwrap(), sha256(changed.as_slice()).unwrap());
    }
    #[test]
    fn missing_service_copy_requires_repair_but_access_errors_are_not_hidden() {
        let dir = TestDir::new();
        let installed = dir.0.join(EXE);
        let current = dir.0.join(LOG);
        fs::write(&current, b"new").unwrap();
        fs::write(&installed, b"new").unwrap();
        let mut cache = None;
        let compare = |cache: &mut CopyCache| {
            copy_state(File::open(&installed), &File::open(&current).unwrap(), cache)
        };
        assert_eq!(compare(&mut cache).unwrap(), (false, false));
        assert_eq!(compare(&mut cache).unwrap(), (false, false));
        // Replace with the same length and modification time.
        let modified = fs::metadata(&installed).unwrap().modified().unwrap();
        let replacement = dir.0.join(PAUSED);
        fs::write(&replacement, b"old").unwrap();
        File::options().write(true).open(&replacement).unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified)).unwrap();
        fs::remove_file(&installed).unwrap();
        fs::rename(&replacement, &installed).unwrap();
        assert_eq!(compare(&mut cache).unwrap(), (true, false));
        fs::remove_file(&installed).unwrap();
        assert_eq!(compare(&mut cache).unwrap(), (false, true));
        assert!(cache.is_none());
        assert!(copy_state(
            Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            &File::open(&current).unwrap(),
            &mut cache,
        ).is_err());
    }
    #[test]
    fn service_copy_can_be_updated_after_a_failed_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(EXE);
        let staged = dir.path().join(UPDATE_STAGING);
        let update = || replace_install_file(dir.path(), EXE, b"new".as_slice(), || Ok(()));
        fs::write(&path, b"old").unwrap();
        fs::write(&staged, b"interrupted update").unwrap();

        let held = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)
            .unwrap();
        assert!(update().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert!(!staged.exists());
        drop(held);

        update().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        fs::remove_file(&path).unwrap();
        update().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }
    #[test]
    fn access_errors_explain_how_to_restart_as_administrator() {
        for code in [ERROR_ACCESS_DENIED, ERROR_PRIVILEGE_NOT_HELD] {
            let text = describe_error(
                "访问服务管理器",
                std::io::Error::from_raw_os_error(code as i32),
            );
            assert!(text.starts_with("权限不足"));
            assert!(text.contains("以管理员身份运行"));
        }
        assert!(
            !describe_error("启动服务", std::io::Error::from_raw_os_error(1060))
                .contains("权限不足")
        );
    }
    struct TestDir(PathBuf);
    impl TestDir {
        fn new() -> Self {
            let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join(format!(
                    "steam-frame-auto-test-{}-{}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos()
                ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            for name in [LOG, "auto-apply.previous.log", PAUSED] {
                let _ = fs::remove_file(self.0.join(name));
            }
            if let Ok(entries) = fs::read_dir(self.0.join("logs")) {
                for entry in entries.flatten() {
                    let _ = fs::remove_file(entry.path());
                }
                let _ = fs::remove_dir(self.0.join("logs"));
            }
            let _ = fs::remove_dir(&self.0);
        }
    }
    #[test]
    fn pending_write_blocks_diagnostics_in_either_state_directory() {
        let install = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let paused = || service_paused(install.path(), data.path());
        assert!(!paused().unwrap());
        for dir in [data.path(), install.path()] {
            fs::write(dir.join(PAUSED), b"legacy or incomplete record").unwrap();
            assert!(paused().unwrap());
            fs::remove_file(dir.join(PAUSED)).unwrap();
        }
        fs::create_dir(data.path().join(PAUSED)).unwrap();
        assert!(paused().is_err());
    }

    #[test]
    fn only_an_empty_orphan_install_directory_can_be_cleared() {
        let parent = TestDir::new();
        let install = parent.0.join("install");
        assert!(clear_empty_install_directory(&install).is_ok());
        fs::create_dir(&install).unwrap();
        fs::write(install.join("unknown.txt"), "keep").unwrap();
        assert!(clear_empty_install_directory(&install).is_err());
        assert_eq!(fs::read(install.join("unknown.txt")).unwrap(), b"keep");
        fs::remove_file(install.join("unknown.txt")).unwrap();
        clear_empty_install_directory(&install).unwrap();
        assert!(!install.exists());
    }
    #[test]
    fn cleanup_refuses_an_unverified_directory_with_a_known_filename() {
        let parent = tempfile::tempdir().unwrap();
        let install = parent.path().join("install");
        fs::create_dir(&install).unwrap();
        fs::write(install.join(EXE), b"keep").unwrap();
        let data = parent.path().join("data");
        assert!(cleanup_install_directory(&install, &data).is_err());
        assert_eq!(fs::read(install.join(EXE)).unwrap(), b"keep");
        assert!(!cleanup_install_directory(&parent.path().join("missing"), &data).unwrap());
    }

    #[test]
    #[ignore = "Requires an elevated Windows process to set the directory owner"]
    fn cleanup_resumes_when_only_some_install_files_remain() {
        let parent = tempfile::tempdir().unwrap();
        let install = parent.path().join("install");
        let data = parent.path().join("data");
        secure_directory(&install).unwrap();
        fs::write(install.join(LOG_CONFIG), b"config").unwrap();
        fs::write(install.join("unrelated"), b"keep").unwrap();

        assert!(cleanup_install_directory(&install, &data).is_err());
        assert!(!install.join(LOG_CONFIG).exists());
        assert_eq!(fs::read(install.join("unrelated")).unwrap(), b"keep");
        assert!(is_owned_install_directory(&open_install_directory(&install, false)
            .unwrap().unwrap()).unwrap());

        fs::remove_file(install.join("unrelated")).unwrap();
        assert!(cleanup_install_directory(&install, &data).unwrap());
        assert!(!cleanup_install_directory(&install, &data).unwrap());
    }

    #[test]
    #[ignore = "Requires elevated Windows on NTFS to exercise directory ACLs"]
    fn cleanup_archives_both_legacy_logs_and_stops_if_the_archive_is_untrusted() {
        let parent = tempfile::tempdir().unwrap();
        let install = parent.path().join("install");
        let data = parent.path().join("data");
        let root = parent.path().join(LOG_ARCHIVE_DIR);
        secure_directory(&install).unwrap();
        for name in logs::LEGACY_SERVICE_LOGS {
            fs::write(install.join(name), name).unwrap();
        }
        fs::create_dir(&root).unwrap();
        assert!(cleanup_install_directory(&install, &data).is_err());
        for name in logs::LEGACY_SERVICE_LOGS {
            assert_eq!(fs::read_to_string(install.join(name)).unwrap(), name);
        }
        fs::remove_dir(root).unwrap();
        assert!(cleanup_install_directory(&install, &data).unwrap());
        assert!(!install.exists());
        let archives = archived_log_directories_for(&data).unwrap();
        assert_eq!(archives.len(), 1);
        for name in logs::LEGACY_SERVICE_LOGS {
            assert_eq!(fs::read_to_string(archives[0].join(name)).unwrap(), name);
        }
    }

    #[test]
    #[ignore = "Requires elevated Windows on NTFS to exercise directory ACLs"]
    fn reinstall_can_archive_explorer_grants_and_recreate_protected_data() {
        for acl in [
            w!("O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;AU)"),
            w!("O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;GRGX;;;AU)"),
        ] {
            let parent = tempfile::tempdir().unwrap();
            let data = parent.path().join("data");
            let legacy = parent.path().join(format!("{LEGACY_ARCHIVE_PREFIX}{:020}", 1));
            create_secure_directory(&legacy, acl).unwrap();
            create_secure_directory(&data, acl).unwrap();
            fs::write(data.join(LOG), b"old log").unwrap();
            fs::write(data.join(PAUSED), b"old state").unwrap();
            assert!(open_data_directory(&data).is_err());

            let archive = archive_data_directory_if_needed(&data).unwrap().unwrap();
            assert_eq!(archive.parent(), Some(parent.path().join(LOG_ARCHIVE_DIR).as_path()));
            assert_eq!(archived_log_directories_for(&data).unwrap(), [legacy, archive.clone()]);
            let _directory = prepare_data_directory(&data).unwrap();
            assert_eq!(fs::read(archive.join(LOG)).unwrap(), b"old log");
            assert_eq!(fs::read(archive.join(PAUSED)).unwrap(), b"old state");
            assert!(!data.join(LOG).exists());
            assert!(!data.join(PAUSED).exists());
            assert!(archive_data_directory_if_needed(&data).unwrap().is_none());
            assert!(open_data_directory(&data).unwrap().is_some());
        }
    }

    #[test]
    #[ignore = "Requires elevated Windows on NTFS to exercise directory ACLs"]
    fn recovery_leaves_unrecognized_data_in_place() {
        let parent = tempfile::tempdir().unwrap();
        let data = parent.path().join("data");
        create_secure_directory(&data, w!("O:BAG:BAD:P(A;OICI;FA;;;BA)(A;OICI;FA;;;AU)")).unwrap();
        fs::write(data.join(LOG), b"keep").unwrap();

        assert!(archive_data_directory_if_needed(&data).unwrap().is_none());
        assert!(prepare_data_directory(&data).is_err());
        assert_eq!(fs::read(data.join(LOG)).unwrap(), b"keep");
    }

    #[test]
    #[ignore = "Requires elevated Windows on NTFS to exercise directory ACLs"]
    fn recovery_leaves_data_in_place_if_the_archive_root_is_untrusted() {
        let parent = tempfile::tempdir().unwrap();
        let data = parent.path().join("data");
        let archive_root = parent.path().join(LOG_ARCHIVE_DIR);
        create_secure_directory(&data, w!("O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;AU)")).unwrap();
        fs::write(data.join(LOG), b"keep").unwrap();
        fs::create_dir(&archive_root).unwrap();

        assert!(archive_data_directory_if_needed(&data).is_err());
        assert_eq!(fs::read(data.join(LOG)).unwrap(), b"keep");
        assert_eq!(fs::read_dir(archive_root).unwrap().count(), 0);
    }

    fn report(uncertain: bool) -> backend::Report {
        backend::Report {
            status: if uncertain {
                Err("模拟不确定响应".into())
            } else {
                Ok(crate::protocol::Status {
                    country: "US".into(),
                    info: "6G Support (domain:05), due to REGU_RSN_MANUAL".into(),
                })
            },
            logs: vec!["模拟请求和复查；未访问硬件".into()],
            outcome: if uncertain { Outcome::Uncertain } else { Outcome::Normal },
        }
    }
    #[test]
    fn automatic_execution_logs_and_never_retries_uncertain_or_interrupted_operations() {
        let dir = TestDir::new();
        let log_dir = dir.0.join("logs");
        let run = Run::new(dir.0.clone(), &log_dir);
        let adapter = test_adapter("first", false);
        let marker = dir.0.join(PAUSED);
        let deadline = Instant::now() + READY_TIMEOUT;
        assert_eq!(
            attempt_once(&run, &adapter, deadline, |_| {
                assert!(!marker.exists());
                None
            }).unwrap(),
            Attempt::Contended,
        );
        assert_eq!(
            attempt_once(&run, &adapter, deadline, |_| {
                assert!(!marker.exists());
                Some(backend::Report {
                    status: Err("无法取得诊断互斥锁".into()),
                    logs: vec![],
                    outcome: Outcome::Normal,
                })
            }).unwrap(),
            Attempt::AdapterFailed("无法取得诊断互斥锁".into()),
        );
        assert!(!marker.exists());

        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            attempt_once(&run, &adapter, deadline, |_| panic!("simulate interrupted baseline query"))
        }));
        assert!(interrupted.is_err());
        assert!(!marker.exists());

        assert_eq!(
            attempt_once(&run, &adapter, deadline, |authorize| {
                authorize(&mut || {
                    assert!(marker.exists());
                    Ok(())
                }).unwrap();
                Some(report(false))
            }).unwrap(),
            Attempt::Complete,
        );
        assert!(!marker.exists());
        let text = logs::read(&log_dir).unwrap();
        assert!(text.contains("模拟请求和复查"));
        assert!(text.contains("REGU_RSN_MANUAL"));
        assert!(text.contains("uncertain=false"));

        assert!(attempt_once(&run, &adapter, deadline, |authorize| {
            authorize(&mut || Ok(())).unwrap();
            Some(report(true))
        }).is_err());
        assert!(marker.exists());
        assert!(attempt_once(&run, &adapter, deadline, |_| panic!("must not retry an uncertain operation")).is_err());
        fs::remove_file(&marker).unwrap();
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            attempt_once(&run, &adapter, deadline, |authorize| {
                authorize(&mut || Ok(())).unwrap();
                panic!("simulate interruption after submitting the write permit")
            })
        }));
        assert!(interrupted.is_err());
        assert!(marker.exists());
        assert!(attempt_once(&run, &adapter, deadline, |_| panic!("must not retry an interrupted operation")).is_err());
    }

    #[test]
    fn durable_stages_distinguish_no_driver_call_from_verified_success() {
        let dir = TestDir::new();
        let log_dir = dir.0.join("not-a-directory");
        fs::write(&log_dir, []).unwrap();
        let run = Run::new(dir.0.clone(), &log_dir);
        assert!(run.logs.is_none());
        let adapter = test_adapter("first", false);
        let result = attempt_once(&run, &adapter, Instant::now() + READY_TIMEOUT, |authorize| {
            authorize(&mut || {
                assert_eq!(recovery_state(&dir.0, &adapter.id, &adapter.pnp).unwrap(), (RecoveryStage::AwaitingPermit, false));
                Ok(())
            }).unwrap();
            mark_driver_write(&dir.0, &adapter.id, &adapter.pnp).unwrap();
            assert_eq!(recovery_state(&dir.0, &adapter.id, &adapter.pnp).unwrap(), (RecoveryStage::Applying, false));
            mark_diagnostic_completed(&dir.0, &adapter.id, &adapter.pnp).unwrap();
            mark_driver_result(&dir.0, &adapter.id, &adapter.pnp, SettingOutcome::Uncertain).unwrap();
            assert_eq!(recovery_state(&dir.0, &adapter.id, &adapter.pnp).unwrap(), (RecoveryStage::ReadbackPending, false));
            mark_readback_started(&dir.0, &adapter.id, &adapter.pnp).unwrap();
            assert_eq!(recovery_state(&dir.0, &adapter.id, &adapter.pnp).unwrap(), (RecoveryStage::Applying, false));
            mark_diagnostic_completed(&dir.0, &adapter.id, &adapter.pnp).unwrap();
            mark_driver_result(&dir.0, &adapter.id, &adapter.pnp, SettingOutcome::Applied).unwrap();
            // Lose the terminal worker response after the driver was verified.
            Some(report(true))
        });
        assert!(result.is_err());
        assert_eq!(recovery_state(&dir.0, &adapter.id, &adapter.pnp).unwrap(), (RecoveryStage::Verified, false));
        assert!(recovery_state(&dir.0, "wrong", &adapter.pnp).is_err());
    }

    #[test]
    fn confirmed_recovery_continues_the_batch_without_reissuing_the_first_write() {
        let dir = TestDir::new();
        let run = Run::new(dir.0.clone(), &dir.0.join("logs"));
        let adapters = vec![test_adapter("first", false), test_adapter("second", false)];
        let mut submissions = Vec::new();
        let result = apply_adapters(&run, adapters, Instant::now() + READY_TIMEOUT, || false,
            |adapter, authorize| {
                authorize(&mut || {
                    submissions.push(adapter.id.clone());
                    Ok(())
                }).unwrap();
                Some(report(adapter.id == "first"))
            },
            || {
                fs::remove_file(dir.0.join(PAUSED)).unwrap();
                Ok(Some(Recovery::Applied))
            },
            |_| panic!("the recovered adapter must not be retried"),
        ).unwrap();
        assert_eq!(result, BatchCompletion::Finished);
        assert_eq!(submissions, ["first", "second"]);
        assert!(!dir.0.join(PAUSED).exists());
    }

    #[test]
    fn legacy_pause_record_never_authorizes_recovery_or_a_new_write() {
        let dir = TestDir::new();
        fs::write(dir.0.join(PAUSED), "legacy pause").unwrap();
        assert!(journal::read(&dir.0).unwrap_err().contains("旧版本"));
        assert!(journal::arm(&dir.0, "id", "pnp", 0).is_err());
        assert_eq!(fs::read_to_string(dir.0.join(PAUSED)).unwrap(), "legacy pause");
    }
    #[test]
    fn batch_continues_after_unplugging_and_verified_rejection_but_stops_on_uncertainty() {
        for uncertain in [false, true] {
            let dir = TestDir::new();
            let run = Run::new(dir.0.clone(), &dir.0.join("logs"));
            let adapters = ["blocked", "removed", "second", "third"]
                .map(|id| backend::Adapter {
                    id: id.into(),
                    name: id.into(),
                    pnp: "test".into(),
                    service: "test".into(),
                    driver_pending: false,
                    compatibility: if id == "blocked" {
                        Err("无法核验驱动路径".into())
                    } else {
                        Ok("test".into())
                    },
                })
                .to_vec();
            let mut attempted = Vec::new();
            let error = apply_adapters(&run, adapters, Instant::now() + READY_TIMEOUT, || false, |adapter, authorize| {
                attempted.push(adapter.id.clone());
                if adapter.id == "removed" {
                    return Some(backend::Report {
                        status: Err("适配器已移除".into()),
                        logs: vec![],
                        outcome: Outcome::Normal,
                    });
                }
                authorize(&mut || Ok(())).unwrap();
                if adapter.id == "second" && !uncertain {
                    return Some(backend::Report {
                        status: Err("驱动拒绝设置，已复查".into()),
                        outcome: Outcome::ConfirmedFailure,
                        ..report(false)
                    });
                }
                Some(report(uncertain))
            }, || Ok(None), |_| {}).unwrap_err();

            if uncertain {
                assert_eq!(attempted, ["removed", "second"]);
                assert!(error.contains("自动应用暂停"));
            } else {
                assert_eq!(attempted, ["removed", "second", "third"]);
                assert!(error.contains("blocked：无法核验驱动路径"));
                assert!(error.contains("removed：适配器已移除"));
                assert!(error.contains("second：驱动拒绝设置，已复查"));
            }
            assert_eq!(run.state_dir.join(PAUSED).exists(), uncertain);
        }
    }

    fn test_adapter(id: &str, driver_pending: bool) -> backend::Adapter {
        backend::Adapter {
            id: id.into(),
            name: id.into(),
            pnp: "test".into(),
            service: "rtwlanuval".into(),
            driver_pending,
            compatibility: if driver_pending {
                Err("无法核验驱动路径".into())
            } else {
                Ok("test".into())
            },
        }
    }

    #[test]
    fn readiness_retry_rechecks_only_pending_adapters_before_a_single_submission() {
        let dir = TestDir::new();
        let run = Run::new(dir.0.clone(), &dir.0.join("logs"));
        let deadline = Instant::now() + READY_TIMEOUT;
        let adapters = vec![test_adapter("pending", true), test_adapter("ready", false)];
        let mut checks = Vec::new();
        let mut submissions = Vec::new();
        let result = apply_adapters(&run, adapters, deadline, || false, |adapter, authorize| {
            checks.push(adapter.id.clone());
            if checks.len() == 1 {
                return Some(backend::Report {
                    status: Err("驱动尚未就绪".into()),
                    outcome: Outcome::NotReady,
                    logs: vec![],
                });
            }
            authorize(&mut || {
                submissions.push(adapter.id.clone());
                Ok(())
            }).unwrap();
            Some(report(false))
        }, || Ok(None), |_| {}).unwrap();
        assert_eq!(result, BatchCompletion::Finished);
        assert_eq!(checks, ["pending", "ready", "pending"]);
        assert_eq!(submissions, ["ready", "pending"]);
        assert!(!run.state_dir.join(PAUSED).exists());

        let expired = apply_adapters(
            &run, vec![test_adapter("pending", true)], Instant::now(), || false,
            |_, _| panic!("readiness budget has expired"),
            || Ok(None), |_| {},
        );
        assert!(expired.unwrap_err().contains("就绪超时"));
    }

    #[test]
    fn partial_application_keeps_the_marker_and_logs_both_states() {
        let dir = TestDir::new();
        let log_dir = dir.0.join("logs");
        let run = Run::new(dir.0.clone(), &log_dir);
        let adapter = test_adapter("first", false);
        let deadline = Instant::now() + READY_TIMEOUT;
        let result = attempt_once(&run, &adapter, deadline, |authorize| {
            authorize(&mut || Ok(())).unwrap();
            Some(backend::Report {
                status: Err("设置部分生效".into()),
                outcome: Outcome::PartiallyApplied,
                logs: vec!["修改前 / 当前国家=CN".into(), "自动复查国家=US".into()],
            })
        });
        assert!(result.unwrap_err().contains("设置部分生效"));
        assert!(run.state_dir.join(PAUSED).exists());
        assert!(attempt_once(&run, &adapter, deadline, |_| panic!("partial result requires review")).is_err());
        let text = logs::read(&log_dir).unwrap();
        assert!(text.contains("修改前 / 当前国家=CN"));
        assert!(text.contains("自动复查国家=US"));
    }

    #[test]
    fn cancellation_records_whether_the_write_permit_was_issued() {
        for submitted in [false, true] {
            let dir = TestDir::new();
            let run = Run::new(dir.0.clone(), &dir.0.join("logs"));
            let adapters = vec![test_adapter("first", false), test_adapter("untouched", false)];
            let completion = apply_adapters(&run, adapters, Instant::now() + READY_TIMEOUT, || false, |adapter, authorize| {
                assert_eq!(adapter.id, "first");
                if submitted {
                    authorize(&mut || Ok(())).unwrap();
                }
                Some(backend::Report {
                    status: Err("操作已取消".into()),
                    outcome: Outcome::Cancelled,
                    logs: vec![],
                })
            }, || Ok(None), |_| {}).unwrap();
            assert_eq!(completion, BatchCompletion::Cancelled { submitted });
            assert_eq!(run.state_dir.join(PAUSED).exists(), submitted);
        }
    }

    #[test]
    fn service_export_includes_each_legacy_archive_and_current_directory_once() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("old");
        let archive = root.path().join("archive");
        let current = root.path().join("current");
        for dir in [&legacy, &archive, &current] {
            fs::create_dir(dir).unwrap();
        }
        fs::write(legacy.join("auto-apply.log"), "legacy entry\n").unwrap();
        fs::write(legacy.join("program-1.log"), "other entry\n").unwrap();
        fs::write(archive.join("auto-1.log"), "archive entry\n").unwrap();
        fs::write(current.join("auto-2.log"), "current entry\n").unwrap();

        let dirs = LogDirectories::from_locations(
            Ok(current.clone()), Ok(vec![legacy.clone(), current, legacy.clone()]), Ok(vec![legacy, archive]),
        );
        let mut output = Vec::new();
        assert!(dirs.export(&mut output).unwrap());
        let report = String::from_utf8(output).unwrap();
        let entries: Vec<_> = report.lines().filter(|line| line.ends_with(" entry")).collect();
        assert_eq!(entries, ["legacy entry", "archive entry", "current entry"]);
    }

    #[test]
    fn service_export_reports_failed_legacy_lookup_and_continues() {
        let current = tempfile::tempdir().unwrap();
        fs::write(current.path().join("auto-1.log"), "current entry\n").unwrap();
        let dirs = LogDirectories::from_locations(
            Ok(current.path().to_owned()), Err("invalid config".into()), Ok(vec![]),
        );
        let mut output = Vec::new();
        assert!(!dirs.export(&mut output).unwrap());
        let report = String::from_utf8(output).unwrap();
        assert!(report.contains("无法定位旧版日志：invalid config"));
        assert!(report.contains("current entry"));
    }

    #[test]
    fn automatic_log_rotates_and_keeps_latest_error() {
        let dir = TestDir::new();
        let log_dir = dir.0.join("logs");
        let run = Run::new(dir.0.clone(), &log_dir);
        log(&run, &"x".repeat(1_048_576));
        log(&run, "错误：模拟失败，无密码");
        let files: Vec<_> = fs::read_dir(&log_dir).unwrap().map(|file| file.unwrap()).collect();
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|file| file.metadata().unwrap().len() <= 1_048_576));
        let current = logs::read(&log_dir).unwrap();
        assert!(current.contains("日志记录已截断"));
        assert!(current.contains("错误：模拟失败"));
        assert!(current.contains("Z]"));
        drop(run);
        fs::write(log_dir.join("notes.txt"), "keep").unwrap();
        for index in 0..25 {
            logs::Session::new(&log_dir)
                .unwrap()
                .write(&format!("next run {index:02}"))
                .unwrap();
        }
        assert!(log_dir.join("notes.txt").exists());
        assert_eq!(fs::read_dir(&log_dir).unwrap().count(), 17);
        let retained = logs::read(&log_dir).unwrap();
        assert!(!retained.contains("next run 00"));
        assert!(retained.contains("next run 24"));
    }
    #[test]
    fn log_reader_rejects_hard_links_and_active_paths_cannot_be_replaced() {
        let dir = TestDir::new();
        let session = logs::Session::new(&dir.0.join("logs")).unwrap();
        session.write("keep").unwrap();
        assert!(fs::rename(&session.dir, dir.0.join("moved")).is_err());
        fs::write(dir.0.join(PAUSED), "unrelated data").unwrap();
        let linked_log = "auto-20000101T000000Z-1-000.log";
        fs::hard_link(dir.0.join(PAUSED), session.dir.join(linked_log)).unwrap();

        let mut output = Vec::new();
        let complete = logs::stream_service(Ok(session.dir.clone()), &mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(!complete);
        assert!(text.contains(&format!("{linked_log}: 拒绝读取链接或非普通日志文件")));
        assert!(text.contains("keep"));
        assert!(!text.contains("unrelated data"));
        assert_eq!(
            fs::read_to_string(dir.0.join(PAUSED)).unwrap(),
            "unrelated data"
        );
    }
    #[test]
    fn triggers_are_coalesced_and_shutdown_events_are_requeued() {
        let mut control = Control::default();
        assert_eq!(control.trigger(), NO_ERROR);
        assert_eq!(control.trigger(), NO_ERROR);
        assert!(!control.finish_unless_pending());
        assert!(control.finish_unless_pending());
        assert_eq!(control.trigger(), ERROR_SHUTDOWN_IN_PROGRESS);
        let mut stopped = Control {
            stop: true,
            ..Default::default()
        };
        assert_eq!(stopped.trigger(), ERROR_SHUTDOWN_IN_PROGRESS);
        assert!(stopped.finish_unless_pending());
    }
    #[test]
    fn service_command_is_quoted_and_uses_only_service_mode() {
        assert_eq!(
            command(Path::new(r"C:\Program Files\Steam Frame 6 GHz Tool")),
            "\"C:\\Program Files\\Steam Frame 6 GHz Tool\\steam-frame-6ghz-tool.exe\" --service"
        );
        assert_eq!(wide("USB\\VID_28DE&PID_2432").last(), Some(&0));
    }
}
