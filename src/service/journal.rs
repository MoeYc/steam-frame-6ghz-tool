//! One automatic write and its verification in the driver's shared diagnostic buffer.
use super::{PAUSED, check_install_file, wide};
use crate::protocol::Result;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::Path,
};
use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

pub(super) const STAGING: &str = "auto-apply.state.tmp";
const MAX_RECORD: u64 = 16 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) enum Stage {
    AwaitingPermit,
    // The write or a subsequent status diagnostic may still own the buffer.
    Applying,
    // The last command completed. The buffer is available for verification.
    ReadbackPending,
    Verified,
    Rejected,
    Review,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Record {
    pub id: String,
    pub pnp: String,
    pub stage: Stage,
    pub uptime_ms: u64,
}

pub(super) fn read(dir: &Path) -> Result<Option<Record>> {
    let marker = dir.join(PAUSED);
    if !check_install_file(&marker)? {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    fs::File::open(marker).and_then(|file| {
        file.take(MAX_RECORD + 1).read_to_end(&mut bytes)
    }).map_err(|error| format!("读取自动应用保护状态失败：{error}"))?;
    if bytes.len() as u64 <= MAX_RECORD
        && let Ok(record) = serde_json::from_slice(&bytes)
    {
        return Ok(Some(record));
    }
    Err("自动应用已暂停：保护状态来自旧版本或无法读取；请先人工复查".into())
}

pub(super) fn arm(dir: &Path, id: &str, pnp: &str, uptime_ms: u64) -> io::Result<()> {
    write_record(dir, &Record {
        id: id.into(), pnp: pnp.into(), stage: Stage::AwaitingPermit, uptime_ms,
    }, false)
}

pub(super) fn transition(dir: &Path, id: &str, pnp: &str, from: Stage, to: Stage) -> Result<()> {
    let mut record = read(dir)?.ok_or("自动应用保护状态缺失")?;
    if record.id != id || record.pnp != pnp || record.stage != from {
        return Err("自动应用保护状态与本次设备或阶段不符".into());
    }
    record.stage = to;
    write_record(dir, &record, true).map_err(|error| format!("保存自动应用保护状态失败：{error}"))
}

fn write_record(dir: &Path, record: &Record, replace: bool) -> io::Result<()> {
    let staged = dir.join(STAGING);
    if check_install_file(&staged).map_err(io::Error::other)? {
        fs::remove_file(&staged)?;
    }
    let mut file = OpenOptions::new().write(true).create_new(true).open(&staged)?;
    let result = (|| {
        let bytes = serde_json::to_vec(record)?;
        if bytes.len() as u64 > MAX_RECORD {
            return Err(io::Error::other("设备标识超出保护状态长度限制"));
        }
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        let flags = MOVEFILE_WRITE_THROUGH | if replace { MOVEFILE_REPLACE_EXISTING } else { 0 };
        if unsafe { MoveFileExW(wide(&staged).as_ptr(), wide(dir.join(PAUSED)).as_ptr(), flags) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(staged);
    }
    result
}
