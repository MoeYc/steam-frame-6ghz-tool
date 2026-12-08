use crate::protocol::{self, Command, Result, Status, Transport};
use crate::windows_process::{self, Process};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    path::PathBuf,
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE},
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
    } else {
        Err(format!(
            "{context}: Windows 错误 {code}。错误 5 请以管理员身份运行；设备拔出请刷新列表。"
        ))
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
    pub compatibility: std::result::Result<String, String>,
    pub unverified_driver: bool,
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

fn driver_compatibility(
    pnp: &str,
    service: &str,
    path_matches: bool,
    hash: &Result<String>,
) -> Result<String> {
    match hash {
        _ if !supported_hardware(pnp, service) => {
            Err("不是已验证的 Valve USB 适配器 / rtwlanuval 服务".into())
        }
        _ if !path_matches => Err("驱动服务路径无法核验；禁止私有请求".into()),
        Err(e) => Err(format!("无法读取驱动文件：{e}")),
        Ok(h) if h != protocol::DRIVER_HASH => {
            Ok(format!("提示：驱动版本未验证，仍允许操作 / SHA256 {h}"))
        }
        _ => Ok(format!(
            "已验证 5.32.908.2026 / SHA256 {}",
            protocol::DRIVER_HASH
        )),
    }
}

fn enumerate_local() -> Result<Vec<(Adapter, GUID)>> {
    let device_info = inventory().map_err(|e| format!("无法识别 Steam Frame 适配器：{e}"))?;
    let hash = system_dir()
        .and_then(|p| fs::read(p.join("drivers/rtwlanuval.sys")).map_err(|e| e.to_string()))
        .map(|bytes| format!("{:x}", Sha256::digest(bytes)));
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
        let path_matches = item
            .and_then(|r| r.driver_path.as_deref())
            .is_some_and(|path| {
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
        let compatibility = driver_compatibility(&pnp, &service, path_matches, &hash);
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
                service,
                compatibility,
                unverified_driver: hash.as_ref().is_ok_and(|h| h != protocol::DRIVER_HASH),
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

struct Driver {
    wlan: Wlan,
    guid: GUID,
    logs: Vec<String>,
}
impl Transport for Driver {
    fn exchange(&mut self, command: Command) -> Result<Vec<u8>> {
        let request = protocol::packet(command);
        let mut response = request.clone();
        let mut returned = 0;
        if command == Command::ManualUs {
            // This runs after the protocol reads the last completion flag, immediately before IHV.
            let mut stdout = io::stdout().lock();
            stdout
                .write_all(READY)
                .and_then(|_| stdout.flush())
                .map_err(|e| e.to_string())?;
            let mut permit = [0];
            io::stdin()
                .read_exact(&mut permit)
                .map_err(|e| e.to_string())?;
            if permit != [1] {
                return Err("未取得写入许可".into());
            }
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
}

const READY: &[u8] = b"ready-to-write\n";
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
pub struct Report {
    pub status: Result<Status>,
    pub logs: Vec<String>,
    pub uncertain: bool,
    #[serde(default)]
    pub verified_rejection: bool,
}
impl Report {
    fn failure(error: String, uncertain: bool) -> Self {
        Self {
            logs: vec![format!("[ERROR] {error}")],
            status: Err(error),
            uncertain,
            verified_rejection: false,
        }
    }
}

pub fn enumerate() -> Result<Vec<Adapter>> {
    enumerate_until(Instant::now() + Duration::from_secs(24), || false)
}

pub(crate) fn enumerate_until(
    deadline: Instant,
    stopping: impl Fn() -> bool,
) -> Result<Vec<Adapter>> {
    let exe = crate::worker_executable().map_err(|e| e.to_string())?;
    let output = Process::spawn(&exe, &["--driver-worker", "enumerate"], &[], false)
        .and_then(|process| process.wait(deadline, (OUTPUT_LIMIT, 4096), stopping, |_, _| Ok(())))
        .map_err(|e| format!("设备枚举未完成：{e}"))?;
    decode_worker_output::<Result<Vec<Adapter>>>(&output)?
}

pub fn operate(selected: &Adapter, set_us: bool) -> Report {
    supervise(
        selected,
        if set_us { "manual" } else { "status" },
        || false,
        |submit| submit(),
    )
    .unwrap_or_else(|| {
        Report::failure(
            "另一实例正在操作。请关闭其他诊断工具，稍后重试查看状态。".into(),
            false,
        )
    })
}

pub(crate) type AuthorizeCommit<'a> =
    dyn FnMut(&mut dyn FnMut() -> io::Result<()>) -> io::Result<()> + 'a;

/// None means another instance holds the lock; no device API has been called.
pub fn try_auto_operate(
    selected: &Adapter,
    stopping: impl Fn() -> bool,
    authorize: &mut AuthorizeCommit<'_>,
) -> Option<Report> {
    supervise(selected, "automatic", stopping, authorize)
}

fn supervise(
    selected: &Adapter,
    mode: &str,
    stopping: impl Fn() -> bool,
    authorize: impl FnOnce(&mut dyn FnMut() -> io::Result<()>) -> io::Result<()>,
) -> Option<Report> {
    let deadline = Instant::now() + Duration::from_secs(45);
    let process = crate::worker_executable().and_then(|exe| {
        Process::spawn(
            &exe,
            &["--driver-worker", mode, &selected.id, &selected.pnp],
            &[],
            mode != "status",
        )
    });
    let process = match process {
        Ok(process) => process,
        Err(e) => return Some(Report::failure(format!("无法启动驱动辅助进程：{e}"), false)),
    };
    let mut authorize = Some(authorize);
    let mut committed = false;
    let output = process.wait(deadline, (OUTPUT_LIMIT, 4096), stopping, |stdout, input| {
        if let Some(mut input) = input.take_if(|_| stdout.starts_with(READY)) {
            let authorize = authorize
                .take()
                .ok_or_else(|| io::Error::other("重复请求写入许可"))?;
            authorize(&mut || {
                // Once authorized, loss of the reply cannot establish whether the driver wrote.
                committed = true;
                input.write_all(&[1])
            })?;
        }
        Ok(())
    });
    match output {
        Ok(mut output) => {
            if let Some(rest) = output.stdout.strip_prefix(READY) {
                output.stdout = rest.to_vec();
            }
            match decode_worker_output::<Option<Report>>(&output) {
                Ok(Some(mut report)) => {
                    if mode == "automatic" {
                        report.uncertain &= committed;
                    }
                    Some(report)
                }
                Ok(None) if !committed => None,
                Ok(None) => Some(Report::failure(
                    "写入已获许可，但辅助进程未返回结果；没有重发".into(),
                    true,
                )),
                Err(e) => Some(Report::failure(e, committed)),
            }
        }
        Err(e) => {
            let uncertain =
                committed || (mode != "automatic" && e.kind() != io::ErrorKind::Interrupted);
            let message = if uncertain {
                format!("驱动操作未完成，结果待确认，请手动复查；没有重发：{e}")
            } else if e.kind() == io::ErrorKind::Interrupted {
                "已停止驱动操作，未提交设置。".into()
            } else {
                format!("驱动操作未完成，未提交设置：{e}")
            };
            Some(Report::failure(message, uncertain))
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
    let response = match args {
        [mode] if mode == "enumerate" => {
            let results = enumerate_local()
                .map(|items| items.into_iter().map(|(a, _)| a).collect::<Vec<_>>());
            serde_json::to_vec(&results)
        }
        [mode, id, pnp] if matches!(mode.as_str(), "status" | "manual" | "automatic") => {
            let report = match DiagnosticLock::try_acquire() {
                Ok(Some(_guard)) => Some(operate_local(id, pnp, mode)),
                Ok(None) => None,
                Err(e) => Some(Report::failure(e, false)),
            };
            serde_json::to_vec(&report)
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

fn validate_setting_baseline(before: &Status) -> Result<()> {
    if before.country_known() || before.country == protocol::UNKNOWN_COUNTRY {
        Ok(())
    } else {
        Err("国家码响应无效；未发送设置请求。".into())
    }
}
fn operate_local(id: &str, pnp: &str, mode: &str) -> Report {
    let set_us = mode != "status";
    let mut driver = None;
    let mut lines = vec![format!(
        "{} target={id} hardware={pnp} action={}",
        timestamp(),
        if set_us { "SET_US_ONCE" } else { "STATUS" }
    )];
    let mut uncertain = false;
    let mut verified_rejection = false;
    let result = (|| {
        // Re-enumerate immediately before IHV calls; do not trust an old UI selection.
        let (current, guid) = enumerate_local()?
            .into_iter()
            .find(|(a, _)| a.id == id && a.pnp == pnp)
            .ok_or("适配器已移除或替换，请刷新列表")?;
        lines.push(current.compatibility.clone()?);
        driver = Some(Driver {
            wlan: Wlan::open()?,
            guid,
            logs: vec![],
        });
        let d = driver.as_mut().unwrap();
        let before = protocol::status(d)?;
        lines.push(format!(
            "修改前 / 当前国家={}\n{}",
            before.country, before.info
        ));
        if !set_us {
            return Ok(before);
        }
        // No baseline -> no write. Already in the requested state -> no redundant write.
        validate_setting_baseline(&before)?;
        if !before.country_known() {
            lines.push(format!(
                "[WARN] 原国家码为 00 00；诊断查询正常，{}仅发送一次设置并严格复查。",
                if mode == "automatic" {
                    "自动应用"
                } else {
                    "用户确认后"
                }
            ));
        }
        if before.manual_us_supported() {
            lines.push("已经是 US/MANUAL 且 6 GHz 支持；未重复发送设置。".into());
            return Ok(before);
        }
        let test = protocol::set_us_once(d);
        uncertain = test.uncertain;
        verified_rejection = test.verified_rejection;
        lines.push(format!("手动请求返回：{:?}", test.reply));
        if let Ok(s) = &test.after {
            lines.push(format!("自动复查国家={}\n{}", s.country, s.info));
        }
        let reply = test.reply?;
        let state = test.after?;
        if verified_rejection
            || !reply.contains("Country code has changed to US")
            || !state.manual_us_supported()
        {
            return Err(format!(
                "未确认设置成功。后端返回={reply}；复查国家={}\n{}",
                state.country, state.info
            ));
        }
        Ok(state)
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
        uncertain,
        verified_rejection,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_unknown_country_allows_one_checked_setting() {
        let mut before = Status {
            country: protocol::UNKNOWN_COUNTRY.into(),
            info: "[6G Info]\n6G NOT Support".into(),
        };
        assert!(validate_setting_baseline(&before).is_ok());
        before.country = "CN".into();
        assert!(validate_setting_baseline(&before).is_ok());
        before.country.clear();
        assert!(validate_setting_baseline(&before).is_err());
    }
    #[test]
    fn unknown_driver_warns_without_bypassing_device_checks() {
        let pnp = "USB\\VID_28DE&PID_2432\\SERIAL";
        let unknown = Ok("unverified-sha256".into());
        assert!(
            driver_compatibility(pnp, "rtwlanuval", true, &unknown)
                .unwrap()
                .contains("未验证")
        );
        assert!(
            driver_compatibility(pnp, "rtwlanuval", true, &Ok(protocol::DRIVER_HASH.into()))
                .unwrap()
                .starts_with("已验证")
        );
        assert!(driver_compatibility("PCI\\OTHER", "rtwlanuval", true, &unknown).is_err());
        assert!(driver_compatibility(pnp, "other", true, &unknown).is_err());
        assert!(driver_compatibility(pnp, "rtwlanuval", false, &unknown).is_err());
        assert!(driver_compatibility(pnp, "rtwlanuval", true, &Err("unreadable".into())).is_err());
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
