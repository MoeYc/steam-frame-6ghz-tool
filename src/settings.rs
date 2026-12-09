//! SteamVR multilink settings.
use std::{fs, io::Write, os::windows::ffi::OsStrExt, path::{Path, PathBuf},
    sync::mpsc::{self, Receiver}, thread};
use windows_sys::Win32::{Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
    Storage::FileSystem::ReplaceFileW,
    System::{Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS},
        Registry::{RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ}}};

type MultiLinkEvent = (Option<bool>, Result<bool, String>);

#[derive(Default)]
pub struct Settings {
    pub notice: Option<Result<String, String>>,
    multilink_receiver: Option<Receiver<MultiLinkEvent>>,
    pub multilink: Option<bool>,
    pub multilink_error: Option<String>,
}

impl Settings {
    pub fn multilink_busy(&self) -> bool { self.multilink_receiver.is_some() }

    pub fn start_multilink(&mut self, target: Option<bool>, demo: bool) {
        if self.multilink_busy() { return; }
        self.multilink_error = None;
        if target.is_none() { self.multilink = None; }
        let (tx, rx) = mpsc::channel();
        self.multilink_receiver = Some(rx);
        thread::spawn(move || {
            let result = if demo { Ok(target.unwrap_or(true)) }
                else if let Some(value) = target { set_multilink(value) }
                else { read_multilink() };
            let _ = tx.send((target, result));
        });
    }

    pub fn poll_multilink(&mut self) -> Option<String> {
        let event = match self.multilink_receiver.as_ref()?.try_recv() {
            Ok(event) => event,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => (None, Err("多链路操作意外中断。".into())),
        };
        self.multilink_receiver = None;
        let (target, result) = event;
        match result {
            Ok(enabled) => {
                self.multilink = Some(enabled);
                let message = if enabled { "多链路串流已开启。" }
                    else { "多链路串流已关闭。" }.to_string();
                if target.is_some() { self.notice = Some(Ok(message.clone())); }
                Some(message)
            }
            Err(error) => {
                self.multilink = None;
                self.multilink_error = Some(error.clone());
                if target.is_some() { self.notice = Some(Err(error.clone())); }
                Some(format!("[ERROR] {error}"))
            }
        }
    }
}

fn registry_string(root: HKEY, key: &str, name: &str) -> Option<String> {
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let key = wide(key);
    let name = wide(name);
    let mut bytes = 0u32;
    if unsafe { RegGetValueW(root, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), std::ptr::null_mut(), &mut bytes) } != 0 {
        return None;
    }
    let mut value = vec![0u16; bytes as usize / 2];
    if unsafe { RegGetValueW(root, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), value.as_mut_ptr().cast(), &mut bytes) } != 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&value[..value.iter().position(|ch| *ch == 0).unwrap_or(value.len())]))
}

fn steamvr_paths() -> Result<(PathBuf, PathBuf), String> {
    let root = registry_string(HKEY_LOCAL_MACHINE, "SOFTWARE\\WOW6432Node\\Valve\\Steam", "InstallPath")
        .or_else(|| registry_string(HKEY_CURRENT_USER, "Software\\Valve\\Steam", "SteamPath"))
        .ok_or_else(|| "找不到 Steam 安装位置。".to_string())?;
    let root = PathBuf::from(root);
    let user = root.join("config/steamvr.vrsettings");
    let default = root.join("steamapps/common/SteamVR/drivers/vrlink/resources/settings/default.vrsettings");
    if !default.is_file() {
        return Err("找不到 SteamVR 的多链路设置定义；请确认 SteamVR 已安装在 Steam 默认库。".into());
    }
    Ok((user, default))
}

fn multilink_value(bytes: &[u8]) -> Result<Option<bool>, String> {
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| format!("SteamVR 设置文件不是有效 JSON: {e}"))?;
    let Some(section) = value.get("driver_vrlink") else { return Ok(None); };
    let Some(section) = section.as_object() else {
        return Err("SteamVR 的 driver_vrlink 设置格式异常。".into());
    };
    match section.get("allowMultipleLinks") {
        None => Ok(None),
        Some(value) => value.as_bool().map(Some).ok_or_else(|| "多链路设置不是布尔值；未修改。".into()),
    }
}

fn read_multilink() -> Result<bool, String> {
    let (user, default) = steamvr_paths()?;
    let fallback = fs::read(&default).map_err(|e| e.to_string())?;
    let fallback = multilink_value(&fallback)?.ok_or_else(|| "SteamVR 未定义多链路默认值。".to_string())?;
    match fs::read(&user) {
        Ok(bytes) => Ok(multilink_value(&bytes)?.unwrap_or(fallback)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(fallback),
        Err(error) => Err(error.to_string()),
    }
}

fn steamvr_running() -> Result<bool, String> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE { return Err(std::io::Error::last_os_error().to_string()); }
    let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut found = unsafe { Process32FirstW(snapshot, &mut entry) };
    let mut running = false;
    while found != 0 {
        let end = entry.szExeFile.iter().position(|ch| *ch == 0).unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
        if ["vrserver.exe", "vrmonitor.exe", "vrcompositor.exe", "vrdashboard.exe"].iter()
            .any(|process| name.eq_ignore_ascii_case(process)) { running = true; break; }
        found = unsafe { Process32NextW(snapshot, &mut entry) };
    }
    unsafe { CloseHandle(snapshot); }
    Ok(running)
}

fn updated_multilink(bytes: Option<&[u8]>, enabled: bool) -> Result<Vec<u8>, String> {
    let mut value: serde_json::Value = match bytes {
        Some(bytes) => serde_json::from_slice(bytes).map_err(|e| e.to_string())?,
        None => serde_json::json!({}),
    };
    let object = value.as_object_mut().ok_or_else(|| "SteamVR 设置文件格式异常；未修改。".to_string())?;
    let section = object.entry("driver_vrlink").or_insert_with(|| serde_json::json!({}));
    let section = section.as_object_mut().ok_or_else(|| "driver_vrlink 设置格式异常；未修改。".to_string())?;
    if section.get("allowMultipleLinks").is_some_and(|v| !v.is_boolean()) {
        return Err("多链路设置不是布尔值；未修改。".into());
    }
    section.insert("allowMultipleLinks".into(), enabled.into());
    let mut encoded = serde_json::to_vec_pretty(&value).map_err(|e| e.to_string())?;
    encoded.push(b'\n');
    Ok(encoded)
}

fn set_multilink(enabled: bool) -> Result<bool, String> {
    let (path, _) = steamvr_paths()?;
    if steamvr_running()? {
        return Err("请先关闭 SteamVR，再修改多链路串流。".into());
    }
    let old = match fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.to_string()),
    };
    if let Some(bytes) = &old {
        if fs::symlink_metadata(&path).map_err(|e| e.to_string())?.file_type().is_symlink() {
            return Err("SteamVR 设置文件是符号链接；未修改。".into());
        }
        if multilink_value(bytes)? == Some(enabled) { return Ok(enabled); }
    }
    let updated = updated_multilink(old.as_deref(), enabled)?;
    let suffix = format!("{}.{}", std::process::id(), std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).map_err(|e| e.to_string())?.as_nanos());
    let temp = path.with_file_name(format!("steamvr.vrsettings.tmp.{suffix}"));
    let backup = path.with_file_name(format!("steamvr.vrsettings.backup.{suffix}"));
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&temp).map_err(|e| e.to_string())?;
    let result = (|| -> Result<(), String> {
        file.write_all(&updated).and_then(|_| file.sync_all()).map_err(|e| e.to_string())?;
        drop(file);
        if steamvr_running()? || fs::read(&path).ok() != old {
            return Err("SteamVR 已启动或配置在写入期间发生变化；未修改。".into());
        }
        if old.is_some() {
            let wide = |path: &Path| path.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
            if unsafe { ReplaceFileW(wide(&path).as_ptr(), wide(&temp).as_ptr(), wide(&backup).as_ptr(), 0, std::ptr::null(), std::ptr::null()) } == 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
        } else { fs::rename(&temp, &path).map_err(|e| e.to_string())?; }
        Ok(())
    })();
    if result.is_err() { let _ = fs::remove_file(&temp); }
    result?;
    if read_multilink()? != enabled { return Err("写入后复查失败；请检查 SteamVR 设置。".into()); }
    Ok(enabled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multilink_edit_preserves_other_steamvr_settings() {
        let original = br#"{"driver_vrlink":{"allowMultipleLinks":false,"targetBandwidth":200},"steamvr":{"showAdvancedSettings":true}}"#;
        assert_eq!(multilink_value(original).unwrap(), Some(false));
        let changed = updated_multilink(Some(original), true).unwrap();
        assert_eq!(multilink_value(&changed).unwrap(), Some(true));
        let value: serde_json::Value = serde_json::from_slice(&changed).unwrap();
        assert_eq!(value["driver_vrlink"]["targetBandwidth"], 200);
        assert_eq!(value["steamvr"]["showAdvancedSettings"], true);
        assert!(updated_multilink(Some(br#"{"driver_vrlink":{"allowMultipleLinks":"false"}}"#), true).is_err());
        assert_eq!(multilink_value(br#"{"driver_vrlink":{}}"#).unwrap(), None);
    }

    #[test]
    #[ignore = "Read-only check of the locally installed SteamVR configuration"]
    fn installed_multilink_setting_can_be_read() {
        assert!(steamvr_paths().unwrap().1.is_file());
        assert!(matches!(read_multilink(), Ok(true | false)));
    }

    #[test]
    fn windows_replacement_preserves_a_backup() {
        let suffix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("steam-frame-multilink-{}-{suffix}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let old = dir.join("steamvr.vrsettings");
        let new = dir.join("new.vrsettings");
        let backup = dir.join("backup.vrsettings");
        fs::write(&old, b"old").unwrap();
        fs::write(&new, b"new").unwrap();
        let wide = |path: &Path| path.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
        assert_ne!(unsafe { ReplaceFileW(wide(&old).as_ptr(), wide(&new).as_ptr(), wide(&backup).as_ptr(), 0, std::ptr::null(), std::ptr::null()) }, 0);
        assert_eq!(fs::read(&old).unwrap(), b"new");
        assert_eq!(fs::read(&backup).unwrap(), b"old");
        fs::remove_file(old).unwrap();
        fs::remove_file(backup).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
