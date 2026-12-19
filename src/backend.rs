use crate::protocol::{self, Command, Result, SettingOutcome, Status, Transport};
use crate::service::{self, WorkerStage};
use crate::windows_process::{self, Process};
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_BUSY,
            ERROR_NDIS_ADAPTER_NOT_READY, ERROR_NOT_READY, ERROR_RETRY, ERROR_SERVICE_NOT_ACTIVE,
            GetLastError, HANDLE,
        },
        NetworkManagement::WiFi::*,
        System::{
            SystemInformation::{GetSystemDirectoryW, GetSystemTime, GetWindowsDirectoryW},
            Threading::CreateMutexW,
        },
    },
    core::GUID,
};

pub fn timestamp() -> String {
    unsafe {
        let mut t = std::mem::zeroed();
        GetSystemTime(&mut t);
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
        )
    }
}
pub fn windows_dir() -> PathBuf {
    let mut b = [0u16; 32768];
    let n = unsafe { GetWindowsDirectoryW(b.as_mut_ptr(), b.len() as u32) } as usize;
    PathBuf::from(String::from_utf16_lossy(&b[..n.min(b.len())]))
}
pub(crate) fn system_dir() -> Result<PathBuf> {
    let mut b = [0u16; 32768];
    let n = unsafe { GetSystemDirectoryW(b.as_mut_ptr(), b.len() as u32) } as usize;
    if n == 0 || n >= b.len() {
        return Err("无法确定系统目录".into());
    }
    Ok(PathBuf::from(String::from_utf16_lossy(&b[..n])))
}
fn check(code: u32, context: &str) -> Result<()> {
    if code == 0 {
        Ok(())
    } else if code == ERROR_ACCESS_DENIED {
        Err(format!("{context} 权限不足，请以管理员身份运行（Windows 错误 {code}）。"))
    } else {
        Err(format!("{context} 失败（Windows 错误 {code}）。"))
    }
}
fn guid_text(g: GUID) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7]
    )
}
fn normalized_guid(s: &str) -> String {
    s.trim().trim_matches(['{', '}']).to_ascii_lowercase()
}

struct Wlan(HANDLE);
impl Wlan {
    fn open() -> Result<Self> {
        let (mut handle, mut version) = (null_mut(), 0);
        check(
            unsafe { WlanOpenHandle(2, null(), &mut version, &mut handle) },
            "WlanOpenHandle",
        )?;
        Ok(Self(handle))
    }
}
impl Drop for Wlan {
    fn drop(&mut self) {
        unsafe {
            WlanCloseHandle(self.0, null());
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Adapter {
    pub id: String,
    pub name: String,
    pub pnp: String,
    pub service: String,
    pub driver_pending: bool,
    pub compatibility: std::result::Result<String, String>,
}
impl Adapter {
    pub fn supported(&self) -> bool {
        self.compatibility.is_ok()
    }
}

#[derive(Deserialize)]
struct Inventory {
    #[serde(rename = "GUID")]
    guid: Option<String>,
    #[serde(rename = "PNPDeviceID")]
    pnp: Option<String>,
    #[serde(rename = "ServiceName")]
    service: Option<String>,
    #[serde(rename = "DriverPath")]
    driver_path: Option<String>,
}

fn inventory() -> Result<Vec<Inventory>> {
    // Fixed read-only CIM query; no user input or shell interpolation.
    let script = r#"$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[System.Text.UTF8Encoding]::new($false); $driver=Get-CimInstance Win32_SystemDriver -Filter "Name='rtwlanuval'"; $items=@(Get-CimInstance Win32_NetworkAdapter | Where-Object { $_.GUID } | Select-Object GUID,PNPDeviceID,ServiceName,@{Name='DriverPath';Expression={$driver.PathName}}); ConvertTo-Json -InputObject $items -Compress"#;
    let output = windows_process::powershell(
        script,
        &[],
        Instant::now() + Duration::from_secs(20),
        (1_048_577, 65_536),
    )
    .map_err(|e| format!("设备清单查询失败：{e}"))?;
    if output.code != 0 {
        return Err(format!(
            "CIM 清单查询失败：{}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    if output.stdout.len() > 1_048_576 {
        return Err("清单超过大小限制".into());
    }
    serde_json::from_slice(&output.stdout).map_err(|e| format!("设备清单 JSON 错误：{e}"))
}

fn steam_frame_hardware(pnp: &str) -> bool {
    let id = pnp.to_ascii_uppercase();
    let Some(component) = id.strip_prefix("USB\\").and_then(|s| s.split('\\').next()) else {
        return false;
    };
    let parts: Vec<_> = component.split('&').collect();
    parts.contains(&"VID_28DE") && parts.contains(&"PID_2432")
}

fn supported_hardware(pnp: &str, service: &str) -> bool {
    steam_frame_hardware(pnp) && service.eq_ignore_ascii_case("rtwlanuval")
}

fn driver_pending(service: &str, path: Option<&str>) -> bool {
    service.is_empty()
        || (service.eq_ignore_ascii_case("rtwlanuval") && path.is_none_or(|p| p.trim().is_empty()))
}

fn retryable_status_error(code: u32) -> bool {
    matches!(
        code,
        ERROR_NOT_READY | ERROR_NDIS_ADAPTER_NOT_READY | ERROR_BUSY | ERROR_RETRY
            | ERROR_SERVICE_NOT_ACTIVE
    )
}

fn driver_compatibility(pnp: &str, service: &str, path_matches: bool) -> Result<String> {
    if !supported_hardware(pnp, service) {
        return Err("适配器需要使用 Valve USB 的 rtwlanuval 驱动服务。".into());
    }
    if !path_matches {
        return Err("无法核验适配器的驱动服务路径。".into());
    }
    Ok("适配器与驱动服务已识别".into())
}

fn enumerate_local() -> Result<Vec<(Adapter, GUID)>> {
    let device_info = inventory().map_err(|e| format!("无法识别 Steam Frame 适配器：{e}"))?;
    let wlan = Wlan::open()?;
    let mut list = null_mut();
    check(
        unsafe { WlanEnumInterfaces(wlan.0, null(), &mut list) },
        "WlanEnumInterfaces",
    )?;
    if list.is_null() {
        return Err("WLAN 清单为空指针".into());
    }
    struct Memory(*mut WLAN_INTERFACE_INFO_LIST);
    impl Drop for Memory {
        fn drop(&mut self) {
            unsafe {
                WlanFreeMemory(self.0.cast());
            }
        }
    }
    let memory = Memory(list);
    let count = unsafe { (*memory.0).dwNumberOfItems } as usize;
    if count > 1024 {
        return Err("WLAN 清单数量无效".into());
    }
    // Windows owns this variable-length array; take only its reported item count.
    let entries = unsafe {
        std::slice::from_raw_parts(
            std::ptr::addr_of!((*memory.0).InterfaceInfo).cast::<WLAN_INTERFACE_INFO>(),
            count,
        )
    };
    let mut result = Vec::new();
    for entry in entries {
        let id = guid_text(entry.InterfaceGuid);
        let item = device_info
            .iter()
            .find(|r| r.guid.as_ref().is_some_and(|g| normalized_guid(g) == id));
        let pnp = item.and_then(|r| r.pnp.clone()).unwrap_or_default();
        // Identify by USB hardware ID, not a renameable display name or driver version.
        if !steam_frame_hardware(&pnp) {
            continue;
        }
        let service = item.and_then(|r| r.service.clone()).unwrap_or_default();
        let driver_path = item.and_then(|r| r.driver_path.as_deref());
        let path_matches = driver_path.is_some_and(|path| {
            let path = path.trim().trim_matches('"').to_ascii_lowercase();
            let expected = system_dir().map(|p| {
                p.join("drivers/rtwlanuval.sys")
                    .to_string_lossy()
                    .replace('/', "\\")
                    .to_ascii_lowercase()
            });
            let expanded = path.replace(
                "\\systemroot\\",
                &format!("{}\\", windows_dir().display()).to_ascii_lowercase(),
            );
            expected.is_ok_and(|p| expanded.trim_start_matches("\\??\\") == p)
        });
        let compatibility = driver_compatibility(&pnp, &service, path_matches);
        let len = entry
            .strInterfaceDescription
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(256);
        result.push((
            Adapter {
                id,
                name: String::from_utf16_lossy(&entry.strInterfaceDescription[..len]),
                pnp,
                driver_pending: driver_pending(&service, driver_path),
                service,
                compatibility,
            },
            entry.InterfaceGuid,
        ));
    }
    result.sort_by_key(|(a, _)| (!a.supported(), a.name.clone(), a.id.clone()));
    Ok(result)
}

struct DiagnosticLock(HANDLE);
impl DiagnosticLock {
    fn try_acquire() -> Result<Option<Self>> {
        // ponytail: one system-wide mutex because this driver uses shared buffers.
        let name: Vec<u16> = "Global\\SteamFrameLabOriginalDriverDiagnosticV1\0"
            .encode_utf16()
            .collect();
        let handle = unsafe { CreateMutexW(null(), 1, name.as_ptr()) };
        if handle.is_null() {
            return Err("无法取得诊断互斥锁；请使用管理员权限".into());
        }
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(handle);
            }
            return Ok(None);
        }
        Ok(Some(Self(handle)))
    }
}
impl Drop for DiagnosticLock {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

struct ServiceOperation<'a> {
    dir: &'a Path,
    id: &'a str,
    pnp: &'a str,
    guarded: bool,
}

struct Driver<'a> {
    wlan: Wlan,
    guid: GUID,
    logs: Vec<String>,
    last_error: Option<u32>,
    write_permitted: bool,
    service_state: Option<ServiceOperation<'a>>,
}
impl Transport for Driver<'_> {
    fn exchange(&mut self, command: Command) -> Result<Vec<u8>> {
        let request = protocol::packet(command);
        let mut response = request.clone();
        let mut returned = 0;
        if self.write_permitted && self.service_state.is_some() && command == Command::Country {
            service::worker_stage(WorkerStage::Readback);
        }
        if command == Command::ManualUs {
            // This runs after the protocol reads the last completion flag, immediately before IHV.
            if self.service_state.is_some() {
                service::worker_stage(WorkerStage::AwaitPermit);
            }
            {
                let mut stdout = io::stdout().lock();
                stdout.write_all(READY).and_then(|_| stdout.flush()).map_err(|e| e.to_string())?;
            }
            let mut permit = [0];
            io::stdin()
                .read_exact(&mut permit)
                .map_err(|e| e.to_string())?;
            if permit != [1] {
                return Err("未取得写入许可".into());
            }
            if let Some(state) = &mut self.service_state {
                windows_process::check_service_parent().map_err(|error| error.to_string())?;
                service::mark_driver_write(state.dir, state.id, state.pnp)?;
                windows_process::check_service_parent().map_err(|error| error.to_string())?;
                state.guarded = true;
                service::worker_stage(WorkerStage::DriverWrite);
            }
            self.write_permitted = true;
        }
        if command == Command::Info
            && let Some(state) = self.service_state.as_ref().filter(|state| state.guarded)
        {
            // A stopped worker may leave this read-only command in the shared buffer.
            service::mark_readback_started(state.dir, state.id, state.pnp)?;
        }
        let code = unsafe {
            WlanIhvControl(
                self.wlan.0,
                &self.guid,
                wlan_ihv_control_type_driver,
                request.len() as u32,
                request.as_ptr().cast(),
                response.len() as u32,
                response.as_mut_ptr().cast(),
                &mut returned,
            )
        };
        if code != 0 {
            self.last_error = Some(code);
        }
        self.logs.push(format!(
            "{} {command:?}: result={code}, bytes={returned}",
            timestamp()
        ));
        check(code, "WlanIhvControl（不自动重发）")?;
        let bytes = protocol::decode(&request, &response, returned as usize)?.to_vec();
        if command == Command::Country {
            self.logs.push(format!(
                "Country payload_len={}, payload_hex={bytes:02X?}",
                bytes.len()
            ));
        }
        Ok(bytes)
    }

    fn diagnostic_completed(&mut self) -> Result<()> {
        if let Some(state) = self.service_state.as_ref().filter(|state| state.guarded) {
            service::mark_diagnostic_completed(state.dir, state.id, state.pnp)?;
        }
        Ok(())
    }
}

const READY: &[u8] = b"ready-to-write\n";
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Outcome {
    Normal,
    NotReady,
    ConfirmedFailure,
    PartiallyApplied,
    Uncertain,
    Cancelled,
}

#[derive(Deserialize, Serialize)]
pub struct Report {
    pub status: Result<Status>,
    pub logs: Vec<String>,
    pub outcome: Outcome,
}
impl Report {
    fn failure(error: String, outcome: Outcome) -> Self {
        Self {
            logs: vec![format!("[ERROR] {error}")],
            status: Err(error),
            outcome,
        }
    }
}

pub fn enumerate() -> Result<Vec<Adapter>> {
    enumerate_until(Instant::now() + Duration::from_secs(24), || false, None)
}

pub(crate) fn enumerate_until(
    deadline: Instant,
    stopping: impl Fn() -> bool,
    service: Option<ServiceTrace<'_>>,
) -> Result<Vec<Adapter>> {
    let process = spawn_worker(&["enumerate"], false, service).map_err(|e| format!("设备枚举未开始：{e}"))?;
    let output = wait_worker(process, deadline, stopping, |_, _| Ok(()), service)
        .map_err(|e| format!("设备枚举未完成：{e}"))?;
    decode_worker_output::<Result<Vec<Adapter>>>(&output)?
}

pub fn operate(selected: &Adapter, set_us: bool) -> Report {
    supervise(
        selected,
        if set_us { "manual" } else { "status" },
        None,
        || false,
        |submit| submit(),
        None,
    )
    .unwrap_or_else(|| {
        Report::failure(
            "另一实例正在操作。请关闭其他诊断工具，稍后重试查看状态。".into(),
            Outcome::Normal,
        )
    })
}

pub(crate) type AuthorizeCommit<'a> =
    dyn FnMut(&mut dyn FnMut() -> io::Result<()>) -> io::Result<()> + 'a;

/// None means another instance holds the lock; no device API has been called.
pub fn try_auto_operate(
    selected: &Adapter,
    ready_deadline: Instant,
    stopping: impl Fn() -> bool,
    authorize: &mut AuthorizeCommit<'_>,
    service: ServiceTrace<'_>,
) -> Option<Report> {
    supervise(selected, "automatic", Some(ready_deadline), stopping, authorize, Some(service))
}

#[derive(Clone, Copy)]
pub(crate) struct ServiceTrace<'a> {
    pub run_id: &'a str,
    pub log: &'a dyn Fn(&str),
}

fn spawn_worker(args: &[&str], input: bool, service: Option<ServiceTrace<'_>>) -> io::Result<Process> {
    let exe = crate::worker_executable()?;
    let parent = std::process::id().to_string();
    let mut command = match service {
        Some(trace) => vec!["--service-driver-worker", trace.run_id, &parent],
        None => vec!["--driver-worker"],
    };
    command.extend_from_slice(args);
    let process = if service.is_some() {
        Process::spawn_service_worker(&exe, &command, input)?
    } else {
        Process::spawn(&exe, &command, &[], input)?
    };
    if let Some(trace) = service {
        (trace.log)(&format!("驱动辅助进程启动 run={} pid={} mode={}", trace.run_id, process.pid(), args[0]));
    }
    Ok(process)
}

fn wait_worker(
    process: Process,
    deadline: Instant,
    stopping: impl Fn() -> bool,
    on_output: impl FnMut(&[u8], &mut Option<std::fs::File>) -> io::Result<()>,
    service: Option<ServiceTrace<'_>>,
) -> io::Result<windows_process::Output> {
    let pid = process.pid();
    let result = process.wait(deadline, (OUTPUT_LIMIT, 4096), stopping, on_output);
    if let Some(trace) = service {
        match &result {
            Ok(output) if output.code != 0 => (trace.log)(&format!("驱动辅助进程 pid={pid} exit={:#010x}", output.code)),
            Err(error) => (trace.log)(&format!("驱动辅助进程 pid={pid} 等待结束：{error}")),
            Ok(_) => {}
        }
    }
    result
}

fn supervise(
    selected: &Adapter,
    mode: &str,
    ready_deadline: Option<Instant>,
    stopping: impl Fn() -> bool,
    authorize: impl FnOnce(&mut dyn FnMut() -> io::Result<()>) -> io::Result<()>,
    service: Option<ServiceTrace<'_>>,
) -> Option<Report> {
    let deadline = Instant::now() + Duration::from_secs(45);
    let process = spawn_worker(&[mode, &selected.id, &selected.pnp], mode != "status", service);
    let process = match process {
        Ok(process) => process,
        Err(e) => {
            let retry = service.is_some() && e.raw_os_error().is_some_and(|code| retryable_status_error(code as u32));
            return Some(Report::failure(format!("无法启动驱动辅助进程：{e}"),
                if retry { Outcome::NotReady } else { Outcome::Normal }));
        }
    };
    let mut authorize = Some(authorize);
    let committed = Cell::new(false);
    let cancelled = Cell::new(false);
    let readiness_expired = || {
        !committed.get() && ready_deadline.is_some_and(|end| Instant::now() >= end)
    };
    let output = wait_worker(
        process,
        deadline,
        || {
            let stop = stopping();
            cancelled.set(stop);
            stop || readiness_expired()
        },
        |stdout, input| {
            if let Some(mut input) = input.take_if(|_| stdout.starts_with(READY)) {
                if readiness_expired() {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "等待适配器就绪超时"));
                }
                let authorize = authorize
                    .take()
                    .ok_or_else(|| io::Error::other("重复请求写入许可"))?;
                let result = authorize(&mut || {
                    // Once authorized, loss of the reply cannot establish whether the driver wrote.
                    committed.set(true);
                    input.write_all(&[1])
                });
                if result.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::Interrupted) && stopping() {
                    cancelled.set(true);
                }
                result?;
            }
            Ok(())
        },
        service,
    );
    let committed = committed.get();
    match output {
        Ok(mut output) => {
            if let Some(rest) = output.stdout.strip_prefix(READY) {
                output.stdout = rest.to_vec();
            }
            match decode_worker_output::<Option<Report>>(&output) {
                Ok(Some(mut report)) => {
                    if !committed && report.outcome == Outcome::Uncertain {
                        report.outcome = if service.is_some() { Outcome::NotReady } else { Outcome::Normal };
                    }
                    Some(report)
                }
                Ok(None) if !committed => None,
                Ok(None) => Some(Report::failure(
                    "写入已获许可，但辅助进程未返回结果；没有重发".into(),
                    Outcome::Uncertain,
                )),
                Err(e) => Some(Report::failure(
                    e,
                    if committed { Outcome::Uncertain } else if service.is_some() { Outcome::NotReady } else { Outcome::Normal },
                )),
            }
        }
        Err(e) => {
            let cancelled = cancelled.get();
            let (message, outcome) = if committed {
                let outcome = if cancelled { Outcome::Cancelled } else { Outcome::Uncertain };
                (format!("驱动操作未完成，结果待确认，请手动复查；没有重发：{e}"), outcome)
            } else if cancelled {
                (format!("已停止驱动操作，未提交设置：{e}"), Outcome::Cancelled)
            } else if readiness_expired() {
                (format!("等待适配器就绪超时，未提交设置：{e}"), Outcome::Normal)
            } else if service.is_some() {
                (format!("驱动辅助进程中断，未提交设置：{e}"), Outcome::NotReady)
            } else {
                (format!("驱动操作未完成，未提交设置：{e}"), Outcome::Normal)
            };
            Some(Report::failure(message, outcome))
        }
    }
}

fn decode_worker_output<T: serde::de::DeserializeOwned>(
    output: &windows_process::Output,
) -> Result<T> {
    if output.code != 0 {
        return Err(format!(
            "驱动辅助进程退出（{}）：{}",
            output.code,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    serde_json::from_slice(&output.stdout).map_err(|e| format!("无法读取驱动辅助进程结果：{e}"))
}

pub(crate) fn worker(args: &[String]) -> Result<()> {
    worker_inner(args, None)
}

pub(crate) fn worker_inner(args: &[String], state_dir: Option<&Path>) -> Result<()> {
    let response = match args {
        [mode] if mode == "enumerate" => {
            if state_dir.is_some() {
                service::worker_stage(WorkerStage::Enumerate);
            }
            let results = enumerate_local()
                .map(|items| items.into_iter().map(|(a, _)| a).collect::<Vec<_>>());
            serde_json::to_vec(&results)
        }
        [mode, id, pnp] if matches!(mode.as_str(), "status" | "manual" | "automatic") => {
            let report = match DiagnosticLock::try_acquire() {
                Ok(Some(_guard)) => Some(operate_local(id, pnp, mode, state_dir)),
                Ok(None) => None,
                Err(e) => Some(Report::failure(e, Outcome::Normal)),
            };
            serde_json::to_vec(&report)
        }
        [mode, id, pnp] if mode == "recover" && state_dir.is_some() => {
            let dir = state_dir.ok_or("缺少自动应用保护状态目录")?;
            let recovery = match DiagnosticLock::try_acquire() {
                Ok(Some(_guard)) => recover_local(dir, id, pnp).map(Some),
                Ok(None) => Ok(None),
                Err(error) => Err(error),
            };
            serde_json::to_vec(&recovery)
        }
        _ => return Err("驱动辅助进程参数无效".into()),
    }
    .map_err(|e| e.to_string())?;
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(&response)
        .and_then(|_| stdout.flush())
        .map_err(|e| e.to_string())
}

fn operate_local(id: &str, pnp: &str, mode: &str, state_dir: Option<&Path>) -> Report {
    let set_us = mode != "status";
    if state_dir.is_some() {
        service::worker_stage(WorkerStage::CheckDevice);
    }
    let mut driver = None;
    let mut lines = vec![format!(
        "{} target={id} hardware={pnp} action={}",
        timestamp(),
        if set_us { "SET_US_ONCE" } else { "STATUS" }
    )];
    let mut outcome = Outcome::Normal;
    let result = (|| {
        // Check under DiagnosticLock, before even the initial status query consumes Done.
        // Only recover_local may inspect the buffer while a service write is pending.
        service::ensure_diagnostics_allowed()?;
        // Re-enumerate immediately before IHV calls; do not trust an old UI selection.
        let (current, guid) = enumerate_local().inspect_err(|_| {
            if state_dir.is_some() { outcome = Outcome::NotReady; }
        })?
            .into_iter()
            .find(|(a, _)| a.id == id && a.pnp == pnp)
            .ok_or_else(|| {
                if state_dir.is_some() { outcome = Outcome::NotReady; }
                "适配器已移除或替换，请刷新列表"
            })?;
        if current.driver_pending {
            outcome = Outcome::NotReady;
        }
        lines.push(current.compatibility?);
        let wlan = Wlan::open().inspect_err(|_| {
            if state_dir.is_some() { outcome = Outcome::NotReady; }
        })?;
        driver = Some(Driver {
            wlan,
            guid,
            logs: vec![],
            last_error: None,
            write_permitted: false,
            service_state: state_dir.map(|dir| ServiceOperation { dir, id, pnp, guarded: false }),
        });
        let d = driver.as_mut().unwrap();
        let before = protocol::status(d).map_err(|error| {
            if d.last_error.is_some_and(retryable_status_error) {
                outcome = Outcome::NotReady;
            }
            format!("无法读取设备状态。{error}")
        })?;
        lines.push(format!(
            "修改前 / 当前国家={}\n{}",
            before.country, before.info
        ));
        if !set_us {
            return Ok(before);
        }
        let Some(setting) = protocol::set_us_if_needed(d, &before) else {
            lines.push("已经是 US/MANUAL 且 6 GHz 支持；未重复发送设置。".into());
            return Ok(before);
        };
        if d.write_permitted && let Some(dir) = state_dir {
            service::worker_stage(WorkerStage::Readback);
            if let Err(error) = service::mark_driver_result(dir, id, pnp, setting.outcome) {
                lines.push(format!("[WARN] 未能记录驱动结果供恢复使用：{error}"));
            }
        }
        lines.push(format!("设置请求返回：{:?}", setting.reply));
        match &setting.after {
            Ok(state) => lines.push(format!("自动复查国家={}\n{}", state.country, state.info)),
            Err(error) => lines.push(format!("自动复查未确认：{error}")),
        }
        match setting.outcome {
            SettingOutcome::Applied => setting.after,
            SettingOutcome::Rejected | SettingOutcome::NotApplied => {
                outcome = Outcome::ConfirmedFailure;
                Err(if setting.outcome == SettingOutcome::Rejected {
                    "驱动拒绝设置，已复查设备状态。".into()
                } else {
                    "设置未生效，复查未达到 US / MANUAL 且 6 GHz 可用。".into()
                })
            }
            SettingOutcome::PartiallyApplied => {
                outcome = Outcome::PartiallyApplied;
                Err("设置部分生效，复查发现状态变化，请查看前后状态并刷新设备复查。".into())
            }
            SettingOutcome::Uncertain => {
                outcome = if !d.write_permitted && d.last_error.is_some_and(retryable_status_error) {
                    Outcome::NotReady
                } else {
                    Outcome::Uncertain
                };
                Err(setting.reply.err().or_else(|| setting.after.err())
                    .unwrap_or_else(|| "无法根据回执和回读确认设置结果。".into()))
            }
        }
    })();
    if let Some(d) = driver {
        lines.extend(d.logs);
    }
    if let Err(e) = &result {
        lines.push(format!("失败 / 不确定：{e}"));
    }
    Report {
        status: result,
        logs: lines,
        outcome,
    }
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) enum Recovery {
    NotSubmitted,
    Applied,
    VerifiedEarlier,
    SystemRestarted,
    Rejected,
    Waiting(String),
}

pub(crate) fn try_recover(
    id: &str, pnp: &str, deadline: Instant, stopping: impl Fn() -> bool, trace: ServiceTrace<'_>,
) -> Result<Option<Recovery>> {
    let process = spawn_worker(&["recover", id, pnp], false, Some(trace)).map_err(|error| error.to_string())?;
    let output = wait_worker(process, deadline, stopping, |_, _| Ok(()), Some(trace))
        .map_err(|error| error.to_string())?;
    decode_worker_output::<Result<Option<Recovery>>>(&output)?
}

fn recover_local(dir: &Path, id: &str, pnp: &str) -> Result<Recovery> {
    service::worker_stage(WorkerStage::Recovery);
    let (stage, system_restarted) = service::recovery_state(dir, id, pnp)?;
    match stage {
        service::RecoveryStage::AwaitingPermit => return Ok(Recovery::NotSubmitted),
        service::RecoveryStage::Rejected => return Ok(Recovery::Rejected),
        service::RecoveryStage::Verified => return Ok(Recovery::VerifiedEarlier),
        service::RecoveryStage::Review => return Err("上次写入部分生效，请人工复查；未重发".into()),
        service::RecoveryStage::Applying | service::RecoveryStage::ReadbackPending if system_restarted => {
            return Ok(Recovery::SystemRestarted);
        }
        service::RecoveryStage::Applying | service::RecoveryStage::ReadbackPending => {}
    }
    let devices = match enumerate_local() {
        Ok(devices) => devices,
        Err(error) => return Ok(Recovery::Waiting(error)),
    };
    let Some((adapter, guid)) = devices.into_iter().find(|(adapter, _)| adapter.id == id && adapter.pnp == pnp) else {
        return Ok(Recovery::Waiting("原适配器不在当前 WLAN 清单中".into()));
    };
    if adapter.driver_pending {
        return Ok(Recovery::Waiting("等待原适配器驱动就绪".into()));
    }
    adapter.compatibility?;
    let wlan = match Wlan::open() {
        Ok(wlan) => wlan,
        Err(error) => return Ok(Recovery::Waiting(error)),
    };
    let mut driver = Driver {
        wlan, guid, logs: Vec::new(), last_error: None, write_permitted: false,
        service_state: Some(ServiceOperation { dir, id, pnp, guarded: true }),
    };
    if stage == service::RecoveryStage::Applying {
        match protocol::confirm_diagnostic_completion(&mut driver) {
            Ok(true) => {}
            Ok(false) => return Ok(Recovery::Waiting("等待原命令完成，尚不能发起状态诊断".into())),
            Err(error) => return Ok(Recovery::Waiting(error)),
        }
    }
    match protocol::status(&mut driver) {
        Ok(status) if status.manual_us_supported() => {
            service::mark_driver_result(dir, id, pnp, SettingOutcome::Applied)?;
            Ok(Recovery::Applied)
        }
        Ok(_) => Err("回读未达到 US / MANUAL 且 6 GHz 可用，保留保护状态".into()),
        Err(error) => Ok(Recovery::Waiting(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn probe_requires_matching_hardware_service_and_path() {
        let pnp = "USB\\VID_28DE&PID_2432\\SERIAL";
        assert!(driver_compatibility(pnp, "rtwlanuval", true).is_ok());
        assert!(driver_compatibility("PCI\\OTHER", "rtwlanuval", true).is_err());
        assert!(driver_compatibility(pnp, "other", true).is_err());
        assert!(driver_compatibility(pnp, "rtwlanuval", false).is_err());
    }
    #[test]
    fn readiness_only_retries_missing_driver_metadata_or_explicitly_temporary_status_errors() {
        assert!(driver_pending("", None));
        assert!(driver_pending("rtwlanuval", None));
        assert!(driver_pending("RTWLANUVAL", Some(" ")));
        assert!(!driver_pending("other", None));
        assert!(!driver_pending("rtwlanuval", Some(r"C:\unexpected.sys")));
        assert!(retryable_status_error(ERROR_NOT_READY));
        assert!(retryable_status_error(ERROR_NDIS_ADAPTER_NOT_READY));
        assert!(!retryable_status_error(ERROR_ACCESS_DENIED));
        assert!(!retryable_status_error(windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER));
        assert!(!retryable_status_error(0));
    }
    #[test]
    fn hardware_gate() {
        let devices = [
            "USB\\VID_28DE&PID_2432\\ONE",
            "PCI\\VEN_14C3&DEV_7922\\OTHER",
            "USB\\VID_28DE&PID_24320\\OTHER",
            "usb\\vid_28de&pid_2432&rev_0001\\TWO",
            "",
        ];
        let visible: Vec<_> = devices
            .iter()
            .copied()
            .filter(|id| steam_frame_hardware(id))
            .collect();
        assert_eq!(visible, [devices[0], devices[3]]);
        // A genuine device remains visible even if its driver is unsupported.
        assert!(steam_frame_hardware(devices[0]));
        assert!(!supported_hardware(devices[0], "other"));
        assert!(supported_hardware(
            "USB\\VID_28DE&PID_2432\\SERIAL",
            "rtwlanuval"
        ));
        assert!(supported_hardware(
            "usb\\vid_28de&pid_2432&rev_0001\\x",
            "RTWLANUVAL"
        ));
        for id in [
            "USB\\VID_28DE&PID_24320\\x",
            "PCI\\VID_28DE&PID_2432\\x",
            "USB\\VID_1234&PID_2432\\x",
        ] {
            assert!(!supported_hardware(id, "rtwlanuval"));
        }
        assert!(!supported_hardware("USB\\VID_28DE&PID_2432\\x", "other"));
        assert_eq!(normalized_guid("{ABC}"), "abc");
    }
    #[test]
    #[ignore = "Requires a compatible adapter and STEAM_FRAME_TEST_EXE for a read-only status check"]
    fn readonly_adapter_status() {
        let adapters = enumerate().expect("enumeration");
        for a in &adapters {
            println!("{} {} {:?}", a.name, a.id, a.compatibility);
        }
        let eligible: Vec<_> = adapters.iter().filter(|a| a.supported()).collect();
        assert_eq!(
            eligible.len(),
            1,
            "Read-only smoke test requires exactly one compatible adapter"
        );
        let report = operate(eligible[0], false);
        for line in report.logs {
            println!("{line}");
        }
        let status = report.status.expect("read status");
        println!("country={}\n{}", status.country, status.info);
        assert!(status.info.contains("6G Info"));
    }
}
