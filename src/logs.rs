//! Per-run logs for the GUI and Windows service.
use crate::{backend, protocol::Result};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeSet, VecDeque},
    fs::{self, File, OpenOptions},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};
use windows_sys::Win32::{Foundation::ERROR_SHARING_VIOLATION, Storage::FileSystem::*};

const CACHE_DIR: &str = "steam-frame-6ghz-tool-cache";
const LOG_DIR: &str = "logs";
const MAX_SIZE: u64 = 1_048_576;
const RETAINED_FILES: usize = 16;
const LOG_FAMILIES: [&str; 5] = ["program", "receiver", "headset", "watcher", "auto"];
const SERVICE_PANIC_LOG: &str = "auto-panic";
pub(crate) const LEGACY_SERVICE_LOGS: [&str; 2] = ["auto-apply.previous.log", "auto-apply.log"];
const KEEP_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const CLEANUP_INTERVAL: Duration = Duration::from_secs(60 * 60);
const PREVIEW_BYTES: usize = 256 * 1024;
const PREVIEW_LINES: usize = 1_000;
const PREVIEW_FILES: usize = 32;
const WRITE_INTERVAL: Duration = Duration::from_millis(250);
const LOG_WAIT: Duration = Duration::from_secs(2);
const QUEUE_RETRY: Duration = Duration::from_millis(10);
const WRITE_QUEUE: usize = 512;
const MAX_QUEUED_RECORD: usize = 64 * 1024;
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Default)]
pub struct RecentLines {
    records: VecDeque<String>,
    bytes: usize,
    lines: usize,
}

impl RecentLines {
    pub fn push(&mut self, text: &str) {
        let line_end = text.match_indices('\n').nth(PREVIEW_LINES - 1)
            .map_or(text.len(), |(offset, _)| offset);
        let mut end = line_end.min(PREVIEW_BYTES - 1);
        if end < text.len() {
            end = end.min(PREVIEW_BYTES - 1 - '…'.len_utf8());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
        }
        let mut record = text[..end].to_owned();
        if end < text.len() {
            record.push('…');
        }
        let lines = line_count(&record);
        let bytes = record.len() + 1;
        while self.lines + lines > PREVIEW_LINES || self.bytes + bytes > PREVIEW_BYTES {
            let oldest = self.records.pop_front().expect("preview contains an older record");
            self.bytes -= oldest.len() + 1;
            self.lines -= line_count(&oldest);
        }
        self.bytes += bytes;
        self.lines += lines;
        self.records.push_back(record);
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &String> {
        self.records.iter()
    }

    pub fn drain(&mut self) -> impl Iterator<Item = String> + '_ {
        self.bytes = 0;
        self.lines = 0;
        self.records.drain(..)
    }

    pub fn write_to(&self, output: &mut impl Write) -> io::Result<()> {
        for record in &self.records {
            writeln!(output, "{record}")?;
        }
        Ok(())
    }
}

fn line_count(record: &str) -> usize {
    1 + record.bytes().filter(|&byte| byte == b'\n').count()
}

fn cache_logs(program_dir: &Path) -> PathBuf {
    program_dir.join(CACHE_DIR).join(LOG_DIR)
}

pub fn beside(exe: &Path) -> Result<PathBuf> {
    Ok(cache_logs(exe.parent().ok_or("无法确定程序目录")?))
}

#[derive(Clone)]
pub struct GuiDirectories {
    pub active: Result<PathBuf>,
    pub legacy: Vec<PathBuf>,
}

impl GuiDirectories {
    pub fn resolve(portable: bool) -> Self {
        Self::from_locations(
            portable,
            std::env::current_exe().map_err(|error| error.to_string()),
            crate::paths::user_data_directory,
        )
    }

    fn from_locations(
        portable: bool, executable: Result<PathBuf>, user_data: impl FnOnce() -> Result<PathBuf>,
    ) -> Self {
        let beside_exe = executable.as_ref().map_err(Clone::clone).and_then(|exe| beside(exe));
        let active = if portable {
            beside_exe.clone()
        } else {
            user_data().map(|dir| dir.join(LOG_DIR))
        };
        let older = executable.ok().and_then(|exe| exe.parent().map(|dir| dir.join(LOG_DIR)));
        let legacy = [older, beside_exe.ok()].into_iter().flatten()
            .filter(|dir| active.as_ref().ok() != Some(dir))
            .collect();
        Self { active, legacy }
    }
}

pub fn open_directory(dir: &Path) -> Result<()> {
    drop(lock_directories(dir)?);
    let explorer = backend::windows_dir().join("explorer.exe");
    if !explorer.is_absolute() {
        return Err("无法确定 Windows 资源管理器的位置。".into());
    }
    Command::new(explorer).arg(dir).spawn().map(|_| ()).map_err(|error| {
        format!("无法在资源管理器中打开日志目录 {}：{error}", dir.display())
    })
}

pub fn from_service_config(dir: PathBuf) -> Result<PathBuf> {
    let dir = validate_service_config(dir)?;
    let parent = dir.parent().ok_or("无效的日志目录")?;
    if parent.ends_with(CACHE_DIR) {
        Ok(dir)
    } else {
        // Older installations stored the logs directory directly beside the original executable.
        Ok(cache_logs(parent))
    }
}

pub fn validate_service_config(dir: PathBuf) -> Result<PathBuf> {
    if !local_absolute(&dir) || !dir.ends_with(LOG_DIR) {
        return Err("日志位置配置无效：需要本地绝对日志目录".into());
    }
    Ok(dir)
}

fn local_absolute(path: &Path) -> bool {
    path.is_absolute()
        && matches!(path.components().next(), Some(Component::Prefix(p))
            if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        && !path.components().any(|c| {
            matches!(c, Component::ParentDir)
                || matches!(c, Component::Normal(s) if s.to_string_lossy().contains(':'))
        })
}

// Pin every directory while privileged logging is active. Reject junctions and
// symlinks; no FILE_SHARE_DELETE means the checked path cannot be renamed away.
fn lock_directories(dir: &Path) -> Result<Vec<File>> {
    if !local_absolute(dir) {
        return Err("日志目录必须是本地绝对路径，不能含链接或上级路径".into());
    }
    dir.ancestors().collect::<Vec<_>>().into_iter().rev()
        .map(lock_directory).collect()
}

fn lock_directory(dir: &Path) -> Result<File> {
    let handle = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir)
        .map_err(|e| format!("无法访问日志目录 {}：{e}", dir.display()))?;
    let metadata = handle.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(format!("日志目录包含链接或不是目录：{}", dir.display()));
    }
    Ok(handle)
}

fn create_log_directory(dir: &Path) -> Result<File> {
    match fs::create_dir(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("创建日志目录 {} 失败：{e}", dir.display())),
    }
    lock_directory(dir)
}

fn for_each_file(
    dir: &Path,
    prefix: &str,
    mut visit: impl FnMut(PathBuf),
) -> Result<()> {
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        if name.to_string_lossy()
            .strip_prefix(prefix)
            .and_then(|s| s.strip_prefix('-'))
            .and_then(|s| s.strip_suffix(".log"))
            .is_some_and(|s| {
                !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit() || b"-TZ".contains(&c))
            })
        {
            visit(entry.path());
        }
    }
    Ok(())
}

fn file_stem(prefix: &str) -> String {
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let stamp = backend::timestamp().replace([':', '.'], "");
    format!("{prefix}-{stamp}-{}-{sequence:020}", std::process::id())
}

// The caller pins the verified service directory. The panic hook never opens
// a pre-existing log or touches the normal session's buffer.
pub(crate) fn new_service_panic_file(dir: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).share_mode(FILE_SHARE_READ)
        .open(dir.join(format!("{}.log", file_stem(SERVICE_PANIC_LOG))))
}

pub(crate) fn prune_service_panic_logs(dir: &Path) -> Result<()> {
    Session::prune(dir, SERVICE_PANIC_LOG, RETAINED_FILES)
}

#[derive(Clone, Debug)]
struct RunFiles {
    dir: PathBuf,
    prefix: String,
}

impl RunFiles {
    pub fn stream(&self, output: &mut impl Write) -> Result<()> {
        stream_files(&self.dir, &self.prefix, false, output).map(|_| ())
    }
}

pub struct Session {
    pub dir: PathBuf,
    family: &'static str,
    prefix: String,
    file: RefCell<BufWriter<File>>,
    size: Cell<u64>,
    dirty: Cell<bool>,
    last_cleanup: Cell<Instant>,
    _directories: Vec<File>,
}
impl Session {
    pub fn new(dir: &Path) -> Result<Self> {
        Self::new_named(dir, "auto", "auto".into()).map(|(session, _)| session)
    }

    fn new_gui(dir: &Path, family: &'static str) -> Result<Self> {
        Self::new_named(dir, family, file_stem(family)).map(|(session, _)| session)
    }

    fn new_named(dir: &Path, family: &'static str, prefix: String) -> Result<(Self, PathBuf)> {
        if !local_absolute(dir) {
            return Err("日志目录必须是本地绝对路径，不能含上级路径或数据流".into());
        }
        let parent = dir.parent().ok_or("无效的日志目录")?;
        let mut directories = if dir.ends_with(LOG_DIR)
            && (parent.ends_with(CACHE_DIR) || parent.ends_with(crate::paths::USER_DATA_DIR))
        {
            let root = parent.parent().ok_or("无法确定日志数据根目录")?;
            let mut directories = lock_directories(root)?;
            directories.push(create_log_directory(parent)?);
            directories
        } else {
            lock_directories(parent)?
        };
        directories.push(create_log_directory(dir)?);
        if family == "program" {
            Self::cleanup(dir)?;
        }
        let (file, path) = Self::new_file(dir, family, &prefix)?;
        Ok((Self {
            dir: dir.to_owned(),
            family,
            prefix,
            file: RefCell::new(BufWriter::with_capacity(32 * 1024, file)),
            size: Cell::new(0),
            dirty: Cell::new(false),
            last_cleanup: Cell::new(Instant::now()),
            _directories: directories,
        }, path))
    }
    fn new_file(dir: &Path, family: &str, prefix: &str) -> Result<(File, PathBuf)> {
        Self::prune(dir, family, RETAINED_FILES - 1)?;
        let file = loop {
            let name = if prefix == "auto" {
                format!("{}.log", file_stem(prefix))
            } else {
                let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
                format!("{prefix}-{sequence:020}.log")
            };
            let path = dir.join(name);
            // Never append to a pre-existing, potentially attacker-controlled file.
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .share_mode(FILE_SHARE_READ)
                .open(&path)
            {
                Ok(file) => break (file, path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("创建执行日志失败：{e}")),
            }
        };
        Ok(file)
    }
    fn prune(dir: &Path, family: &str, limit: usize) -> Result<()> {
        let now = SystemTime::now();
        let mut paths = Vec::new();
        for_each_file(dir, family, |path| paths.push(path))?;
        let mut logs = Vec::with_capacity(paths.len());
        for path in paths {
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("读取日志属性 {} 失败：{e}", path.display())),
            };
            if metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                let modified = metadata.modified().unwrap_or(now);
                let expired = now.duration_since(modified).is_ok_and(|age| age >= KEEP_AGE);
                logs.push((path, modified, expired || (family == "auto" && metadata.len() > MAX_SIZE)));
            }
        }
        logs.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let mut retained = logs.len();
        for (path, _, expired) in logs {
            if !expired && retained <= limit {
                continue;
            }
            match fs::remove_file(&path) {
                Ok(()) => retained -= 1,
                Err(e) if e.kind() == io::ErrorKind::NotFound => retained -= 1,
                // The current log can still be open during rotation. Try the next oldest file.
                Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => {}
                Err(e) => return Err(format!("清理日志 {} 失败：{e}", path.display())),
            }
        }
        if retained > limit {
            return Err(format!("{family} 日志已达文件数上限，无法轮转"));
        }
        Ok(())
    }

    fn cleanup(dir: &Path) -> Result<()> {
        for family in LOG_FAMILIES {
            Self::prune(dir, family, RETAINED_FILES)?;
        }
        Ok(())
    }

    fn append(&self, text: &str) -> Result<()> {
        if self.family == "program" && self.last_cleanup.get().elapsed() >= CLEANUP_INTERVAL {
            Self::cleanup(&self.dir)?;
            self.last_cleanup.set(Instant::now());
        }

        let mut end = text.len();
        let suffix = if end as u64 >= MAX_SIZE {
            let omitted = "…[日志记录已截断]";
            end = MAX_SIZE as usize - omitted.len() - 1;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            omitted
        } else {
            ""
        };
        let size = (end + suffix.len()) as u64 + 1;
        if self.size.get() + size > MAX_SIZE {
            self.flush()?;
            *self.file.borrow_mut() = BufWriter::with_capacity(
                32 * 1024, Self::new_file(&self.dir, self.family, &self.prefix)?.0,
            );
            self.size.set(0);
        }
        self.dirty.set(true);
        writeln!(self.file.borrow_mut(), "{}{suffix}", &text[..end]).map_err(|e| e.to_string())?;
        self.size.set(self.size.get() + size);
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        if self.dirty.get() {
            let mut file = self.file.borrow_mut();
            file.flush().and_then(|()| file.get_ref().sync_data())
                .map_err(|e| e.to_string())?;
            self.dirty.set(false);
        }
        Ok(())
    }

    pub fn write(&self, text: &str) -> Result<()> {
        self.append(&format!("[{}] {text}", backend::timestamp()))?;
        self.flush()
    }

    fn run_files(&self) -> RunFiles {
        RunFiles { dir: self.dir.clone(), prefix: self.prefix.clone() }
    }
}

fn open_log(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| e.to_string())?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY) != 0
        || info.nNumberOfLinks != 1
    {
        return Err("拒绝读取链接或非普通日志文件".into());
    }
    Ok(file)
}

fn stream_files(dir: &Path, prefix: &str, best_effort: bool, output: &mut impl Write) -> Result<bool> {
    let list = || {
        if !local_absolute(dir) {
            return Err("日志目录必须是本地绝对路径，不能含链接或上级路径".into());
        }
        if !dir.try_exists().map_err(|e| e.to_string())? {
            return Ok((Vec::new(), Vec::new(), Ok(())));
        }
        let directories = lock_directories(dir)?;
        let mut paths = Vec::new();
        if prefix == "auto" {
            for name in LEGACY_SERVICE_LOGS {
                let path = dir.join(name);
                if !matches!(fs::symlink_metadata(&path), Err(e) if e.kind() == io::ErrorKind::NotFound) {
                    paths.push(path);
                }
            }
        }
        let legacy_count = paths.len();
        let listed = for_each_file(dir, prefix, |path| paths.push(path));
        paths[legacy_count..].sort_unstable();
        Ok::<_, String>((directories, paths, listed))
    };
    let (_directories, paths, listed) = match list() {
        Ok(files) => files,
        Err(error) if best_effort => return note_missing_service_log(output, &error),
        Err(error) => return Err(error),
    };
    let mut complete = true;
    if let Err(error) = listed {
        if !best_effort {
            return Err(error);
        }
        complete = note_missing_service_log(output, &error)?;
    }
    for path in paths {
        let name = path.file_name().unwrap().to_string_lossy();
        if let Err(error) = stream_file(&path, best_effort.then_some(name.as_ref()), output)
            .map_err(|e| e.to_string())?
        {
            if !best_effort {
                return Err(error);
            }
            complete = note_missing_service_log(output, &format!("{name}: {error}"))?;
        }
    }
    Ok(complete)
}

// Keep source failures separate from destination failures. The latter must
// abort the temporary export, even when incomplete source logs are allowed.
fn stream_file(path: &Path, heading: Option<&str>, output: &mut impl Write) -> io::Result<Result<()>> {
    let (file, len) = match open_log(path).and_then(|file| {
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        Ok((file, len))
    }) {
        Ok(source) => source,
        Err(error) => return Ok(Err(error)),
    };
    if let Some(heading) = heading {
        writeln!(output, "--- {heading} ---")?;
    }
    // Snapshot the length so an active writer cannot extend the export indefinitely.
    let mut source = file.take(len);
    let mut buffer = [0; 16 * 1024];
    while source.limit() > 0 {
        match source.read(&mut buffer) {
            Ok(0) => return Ok(Err("读取时日志文件被截断".into())),
            Ok(count) => output.write_all(&buffer[..count])?,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Ok(Err(error.to_string())),
        }
    }
    Ok(Ok(()))
}

fn note_missing_service_log(output: &mut impl Write, error: &str) -> Result<bool> {
    writeln!(output, "\n[服务日志缺失或不完整] {error}")
        .map_err(|e| e.to_string())?;
    Ok(false)
}

pub fn stream_service(dir: Result<PathBuf>, output: &mut impl Write) -> Result<bool> {
    match dir {
        Ok(dir) => {
            let regular = stream_files(&dir, "auto", true, output)?;
            let panic = stream_files(&dir, SERVICE_PANIC_LOG, true, output)?;
            Ok(regular && panic)
        }
        Err(error) => note_missing_service_log(output, &error),
    }
}

pub fn write_service_log_copy(destination: &Path, sources: Vec<PathBuf>) -> Result<()> {
    let _directories = lock_directories(destination)?;
    write_export(&destination.join("windows-service.log"), |output| {
        writeln!(output, "\u{feff}Windows 自启服务日志（UTC）").map_err(|error| error.to_string())?;
        for source in sources {
            writeln!(output, "\n日志目录：{}", source.display()).map_err(|error| error.to_string())?;
            stream_service(Ok(source), output)?;
        }
        Ok(())
    })
}

fn recent_files(dir: &Path, family: &str, limit: usize) -> Result<(Vec<PathBuf>, bool)> {
    let mut paths = Vec::new();
    let mut older = false;
    // Panic logs rotate independently. Merge by the timestamp after the prefix,
    // so an old panic cannot displace recent service activity in the preview.
    let panic = (family == "auto").then_some(SERVICE_PANIC_LOG);
    for prefix in std::iter::once(family).chain(panic) {
        let mut newest = BTreeSet::new();
        for_each_file(dir, prefix, |path| {
            newest.insert(path);
            if newest.len() > limit {
                newest.pop_first();
                older = true;
            }
        })?;
        paths.extend(newest);
    }
    if family == "auto" {
        fn stamp(path: &Path) -> &str {
            // for_each_file accepts only ASCII filenames with a known prefix.
            let name = path.file_name().unwrap().to_str().unwrap();
            name.strip_prefix(SERVICE_PANIC_LOG).or_else(|| name.strip_prefix("auto")).unwrap()
        }
        paths.sort_by(|a, b| stamp(a).cmp(stamp(b)));
    }
    Ok((paths, older))
}

pub fn scan_history(dir: &Path, family: &str, mut visit: impl FnMut(&Path, &str)) -> Result<Vec<String>> {
    if !dir.try_exists().map_err(|error| error.to_string())? {
        return Ok(Vec::new());
    }
    let _directories = lock_directories(dir)?;
    let mut notes = Vec::new();
    // Each watcher snapshot contains all retained remote logs at collection time.
    let file_limit = if family == "watcher" { 1 } else { RETAINED_FILES };
    let (newest, older) = recent_files(dir, family, file_limit)?;
    if older && family != "watcher" {
        notes.push(format!("每类日志仅扫描最近 {file_limit} 个轮转文件。"));
    }
    let mut paths = Vec::new();
    if family == "auto" {
        for name in LEGACY_SERVICE_LOGS {
            let path = dir.join(name);
            match fs::symlink_metadata(&path) {
                Ok(_) => paths.push(path),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => notes.push(format!("{name}：{error}")),
            }
        }
    }
    paths.extend(newest);
    // Older GUI logs could exceed the size limit by one queued record.
    let limit = MAX_SIZE + MAX_QUEUED_RECORD as u64;
    for path in paths {
        let name = path.file_name().unwrap().to_string_lossy();
        let read = || -> Result<Vec<u8>> {
            let file = open_log(&path)?;
            let len = file.metadata().map_err(|error| error.to_string())?.len();
            let mut bytes = Vec::new();
            file.take(len.min(limit + 1)).read_to_end(&mut bytes).map_err(|error| error.to_string())?;
            Ok(bytes)
        };
        match read() {
            Ok(mut bytes) if !bytes.is_empty() => {
                if bytes.len() as u64 > limit {
                    notes.push(format!("{name} 超过读取上限，内容已截断。"));
                    bytes.truncate(limit as usize);
                }
                visit(&path, &format!("--- {name} ---"));
                visit(&path, &String::from_utf8_lossy(&bytes));
            }
            Ok(_) => {}
            Err(error) => notes.push(format!("{name}：{error}")),
        }
    }
    if notes.len() > 3 {
        let additional = notes.len() - 3;
        notes.truncate(3);
        notes.push(format!("另有 {additional} 项读取异常。"));
    }
    Ok(notes)
}

pub fn save_watcher_snapshot(dir: &Path, text: &str) -> Result<PathBuf> {
    let (session, path) = Session::new_named(dir, "watcher", file_stem("watcher"))?;
    session.write(text)?;
    Ok(path)
}

pub fn write_export<T>(path: &Path, write: impl FnOnce(&mut BufWriter<File>) -> Result<T>) -> Result<T> {
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let (file, temp_path) = tempfile::NamedTempFile::new_in(dir)
        .map_err(|e| e.to_string())?.into_parts();
    let mut output = BufWriter::new(file);
    let result = write(&mut output)?;
    output.flush().and_then(|()| output.get_ref().sync_all()).map_err(|e| e.to_string())?;
    drop(output);
    temp_path.persist(path).map_err(|e| e.error.to_string())?;
    Ok(result)
}

#[cfg(test)]
pub fn read(dir: &Path) -> Result<String> {
    let mut data = Vec::new();
    stream_service(Ok(dir.to_owned()), &mut data)?;
    String::from_utf8(data).map_err(|e| e.to_string())
}

pub fn service_preview(dir: &Path, previous: Option<u64>) -> Result<(u64, Option<RecentLines>)> {
    let mut hash = DefaultHasher::new();
    dir.hash(&mut hash);
    if !dir.try_exists().map_err(|e| e.to_string())? {
        let revision = hash.finish();
        return Ok((revision, (previous != Some(revision)).then(RecentLines::default)));
    }
    let _directories = lock_directories(dir)?;
    let (paths, _) = recent_files(dir, "auto", PREVIEW_FILES)?;
    let newest = &paths[paths.len().saturating_sub(PREVIEW_FILES)..];
    for path in newest {
        let metadata = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        path.hash(&mut hash);
        metadata.len().hash(&mut hash);
        metadata.modified().map_err(|e| e.to_string())?.hash(&mut hash);
    }
    let revision = hash.finish();
    if previous == Some(revision) {
        return Ok((revision, None));
    }

    let mut remaining = PREVIEW_BYTES;
    let mut chunks = Vec::new();
    for path in newest.iter().rev() {
        if remaining == 0 {
            break;
        }
        let mut file = open_log(path)?;
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        let count = len.min(remaining as u64);
        let offset = len - count;
        file.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        file.take(count).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        remaining -= bytes.len();
        let start = if offset == 0 {
            0
        } else {
            // The first bytes may be in the middle of a line or a UTF-8 character.
            bytes.iter().position(|&byte| byte == b'\n').map_or(bytes.len(), |i| i + 1)
        };
        chunks.push((bytes, start));
    }

    let mut preview = RecentLines::default();
    for (bytes, start) in chunks.into_iter().rev() {
        for line in String::from_utf8_lossy(&bytes[start..]).lines() {
            preview.push(line);
        }
    }
    Ok((revision, Some(preview)))
}

pub type ExportResult = Result<Option<(PathBuf, bool)>>;

pub fn export_message(path: &Path, complete: bool) -> String {
    let summary = if complete {
        "日志已导出至"
    } else {
        "已导出部分日志，缺失原因见导出文件"
    };
    format!("{summary}: {}", path.display())
}

struct GuiFiles {
    program: Option<RunFiles>,
    headset: Option<RunFiles>,
    omitted: bool,
}

#[derive(Clone, Copy)]
pub enum GuiSource { Program, Receiver, Headset }

enum WriteRequest {
    Record { text: String, source: GuiSource },
    Flush(mpsc::Sender<GuiFiles>),
    Stop,
}

#[derive(Clone)]
pub struct GuiLog {
    sender: SyncSender<WriteRequest>,
    error: Arc<Mutex<Option<String>>>,
    omitted: Arc<AtomicBool>,
}

impl GuiLog {
    pub fn start(directory: Result<PathBuf>) -> io::Result<(Self, JoinHandle<()>)> {
        let (sender, receiver) = mpsc::sync_channel(WRITE_QUEUE);
        let log = Self {
            sender,
            error: Arc::default(),
            omitted: Arc::default(),
        };
        let error = log.error.clone();
        let omitted = log.omitted.clone();
        let worker = thread::Builder::new().name("gui-log".into())
            .spawn(move || {
                write_gui_logs(receiver, &error, &omitted, directory);
            })?;
        Ok((log, worker))
    }

    pub fn record(&self, text: String, source: GuiSource) {
        if text.len() > MAX_QUEUED_RECORD {
            let mut end = MAX_QUEUED_RECORD - '…'.len_utf8();
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            let text = format!("{}…", &text[..end]);
            self.omitted.store(true, Ordering::Relaxed);
            self.enqueue(text, source);
        } else {
            self.enqueue(text, source);
        }
    }

    fn enqueue(&self, text: String, source: GuiSource) {
        if let Err(error) = self.sender.try_send(WriteRequest::Record { text, source }) {
            self.omitted.store(true, Ordering::Relaxed);
            let message = match error {
                TrySendError::Full(_) => "日志写入队列已满，部分日志未写入磁盘",
                TrySendError::Disconnected(_) => "程序日志写入线程已退出",
            };
            *self.error.lock().unwrap_or_else(|e| e.into_inner()) = Some(message.into());
        }
    }

    pub fn take_error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn files(&self, deadline: Instant) -> Result<GuiFiles> {
        let (sender, receiver) = mpsc::channel();
        self.send_before(WriteRequest::Flush(sender), deadline)?;
        receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(log_wait_error)
    }

    pub fn flush_for_diagnosis(&self) -> Result<()> {
        let files = self.files(Instant::now() + LOG_WAIT)?;
        if files.omitted {
            return Err("本次运行有日志未能完整写入磁盘。".into());
        }
        Ok(())
    }

    pub fn export(log: Option<&Self>, headset: bool, recent: &RecentLines, output: &mut impl Write) -> Result<bool> {
        let files = log.ok_or_else(|| log_wait_error(RecvTimeoutError::Disconnected))
            .and_then(|log| log.files(Instant::now() + LOG_WAIT));
        let (run, warning) = match files {
            Ok(files) => {
                let run = if headset { files.headset } else { files.program };
                let warning = files.omitted.then(|| "日志写入异常，导出内容可能不完整。".into());
                (run, warning)
            }
            Err(error) => (None, Some(error)),
        };
        if let Some(message) = &warning {
            writeln!(output, "[日志可能不完整] {message}")
                .map_err(|e| e.to_string())?;
        }
        if let Some(run) = run {
            run.stream(output)?;
        } else {
            recent.write_to(output).map_err(|e| e.to_string())?;
        }
        Ok(warning.is_none())
    }

    fn send_before(&self, mut request: WriteRequest, deadline: Instant) -> Result<()> {
        loop {
            match self.sender.try_send(request) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Disconnected(_)) => return Err(log_wait_error(RecvTimeoutError::Disconnected)),
                Err(TrySendError::Full(pending)) => request = pending,
            }
            wait_until(deadline)?;
        }
    }

    pub fn finish(&self, worker: JoinHandle<()>) -> Result<()> {
        self.finish_before(worker, Instant::now() + LOG_WAIT)
    }

    fn finish_before(&self, worker: JoinHandle<()>, deadline: Instant) -> Result<()> {
        self.send_before(WriteRequest::Stop, deadline)?;
        while !worker.is_finished() {
            wait_until(deadline)?;
        }
        worker.join().map_err(|_| log_wait_error(RecvTimeoutError::Disconnected))?;
        if self.omitted.load(Ordering::Relaxed) {
            return Err("部分日志未能写入磁盘。".into());
        }
        Ok(())
    }
}

fn wait_until(deadline: Instant) -> Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(log_wait_error(RecvTimeoutError::Timeout));
    }
    thread::sleep(remaining.min(QUEUE_RETRY));
    Ok(())
}

fn log_wait_error(error: RecvTimeoutError) -> String {
    match error {
        RecvTimeoutError::Timeout => "等待日志写入超时。",
        RecvTimeoutError::Disconnected => "日志写入线程不可用。",
    }.into()
}

fn write_gui_logs(
    receiver: Receiver<WriteRequest>,
    error: &Mutex<Option<String>>,
    omitted: &AtomicBool,
    directory: Result<PathBuf>,
) {
    let open = |prefix| directory.as_ref().map_err(Clone::clone)
        .and_then(|dir| Session::new_gui(dir, prefix));
    let report = |message| {
        omitted.store(true, Ordering::Relaxed);
        *error.lock().unwrap_or_else(|e| e.into_inner()) = Some(message);
    };
    let program = open("program");
    if let Err(message) = &program {
        report(message.clone());
    }
    let mut headset = None;
    let mut receiver_log = None;
    let mut deadline: Option<Instant> = None;
    let flush = |headset: &Option<Result<Session>>, receiver: &Option<Result<Session>>| {
        for session in program.iter().chain(headset.iter().flatten()).chain(receiver.iter().flatten()) {
            if let Err(message) = session.flush() {
                report(message);
            }
        }
    };
    loop {
        let request = match deadline {
            Some(at) if Instant::now() >= at => Err(RecvTimeoutError::Timeout),
            Some(at) => receiver.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match request {
            Ok(WriteRequest::Record { text, source }) => {
                let destination = match source {
                    GuiSource::Program => None,
                    GuiSource::Receiver => Some((&mut receiver_log, "receiver")),
                    GuiSource::Headset => Some((&mut headset, "headset")),
                };
                if let Some((destination, family)) = destination {
                    let session = destination.get_or_insert_with(|| open(family));
                    match session {
                        Ok(session) => {
                            if let Err(message) = session.append(&text) {
                                report(message);
                            }
                        }
                        Err(message) => report(message.clone()),
                    }
                }
                if let Ok(session) = &program
                    && let Err(message) = session.append(&text)
                {
                    report(message);
                }
                deadline.get_or_insert_with(|| Instant::now() + WRITE_INTERVAL);
            }
            Ok(WriteRequest::Flush(reply)) => {
                flush(&headset, &receiver_log);
                deadline = None;
                let _ = reply.send(GuiFiles {
                    program: program.as_ref().ok().map(Session::run_files),
                    headset: headset.as_ref().and_then(|item| item.as_ref().ok()).map(Session::run_files),
                    omitted: omitted.load(Ordering::Relaxed),
                });
            }
            Err(RecvTimeoutError::Timeout) => {
                flush(&headset, &receiver_log);
                deadline = None;
            }
            Ok(WriteRequest::Stop) | Err(RecvTimeoutError::Disconnected) => {
                flush(&headset, &receiver_log);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_record_in_the_existing_service_directory_is_exported() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = new_service_panic_file(dir.path()).unwrap();
        writeln!(file, "first panic record").unwrap();
        drop(file);
        assert!(read(dir.path()).unwrap().contains("first panic record"));
    }

    #[test]
    fn desktop_log_directory_defaults_to_user_data_and_portable_skips_that_lookup() {
        let exe = PathBuf::from(r"F:\tools\steam-frame-6ghz-tool.exe");
        let data = PathBuf::from(r"C:\Users\test\AppData\Local\SteamFrame6GHzTool");
        let old_cache = beside(&exe).unwrap();
        let old_logs = exe.parent().unwrap().join("logs");
        let default = GuiDirectories::from_locations(false, Ok(exe.clone()), || Ok(data.clone()));
        assert_eq!(default.active.unwrap(), data.join("logs"));
        assert_eq!(default.legacy, [old_logs.clone(), old_cache.clone()]);

        let portable = GuiDirectories::from_locations(true, Ok(exe), || panic!("portable logs need no AppData lookup"));
        assert_eq!(portable.active.unwrap(), old_cache);
        assert_eq!(portable.legacy, [old_logs]);
    }

    #[test]
    fn first_run_creates_the_product_and_log_folders_in_local_app_data() {
        let local_data = tempfile::tempdir().unwrap();
        let dir = local_data.path().join(crate::paths::USER_DATA_DIR).join("logs");
        let session = Session::new_gui(&dir, "program").unwrap();
        session.write("first run").unwrap();
        let snapshot = save_watcher_snapshot(&dir, "headset snapshot").unwrap();
        assert_eq!(snapshot.parent(), Some(dir.as_path()));
        assert!(snapshot.is_file());
        let mut messages = String::new();
        assert!(scan_history(&dir, "program", |_, line| messages.push_str(line)).unwrap().is_empty());
        assert!(messages.contains("first run"));
        assert!(scan_history(&dir, "watcher", |path, line| {
            assert_eq!(path, snapshot);
            messages.push_str(line);
        }).unwrap().is_empty());
        assert!(messages.contains("headset snapshot"));
    }

    #[test]
    fn recent_lines_evict_old_records_and_keep_utf8_when_truncating() {
        let mut recent = RecentLines::default();
        for _ in 0..PREVIEW_LINES {
            recent.push("old");
        }
        recent.push("two\nlines");
        assert_eq!(recent.lines, PREVIEW_LINES);
        assert_eq!(recent.iter().count(), PREVIEW_LINES - 1);
        assert_eq!(recent.iter().next_back().unwrap(), "two\nlines");

        recent.push(&"界".repeat(PREVIEW_BYTES));
        assert_eq!(recent.iter().count(), 1);
        assert!(recent.bytes <= PREVIEW_BYTES);
        assert!(recent.iter().next().unwrap().ends_with('…'));
        assert_eq!(recent.drain().count(), 1);
        assert!(recent.is_empty() && recent.lines == 0 && recent.bytes == 0);
    }

    #[test]
    fn service_preview_is_bounded_but_export_streams_all_retained_files() {
        let dir = std::env::temp_dir().join(file_stem("steam-frame-preview-test"));
        let session = Session::new(&dir).unwrap();
        session.write("first retained entry").unwrap();
        session.write(&"界".repeat(PREVIEW_BYTES)).unwrap();
        session.write("latest entry").unwrap();
        let (revision, preview) = service_preview(&dir, None).unwrap();
        let preview = preview.unwrap();
        assert!(preview.bytes <= PREVIEW_BYTES && preview.lines <= PREVIEW_LINES);
        assert!(preview.iter().any(|line| line.ends_with("latest entry")));
        assert!(!preview.iter().any(|line| line.ends_with("first retained entry")));
        assert!(service_preview(&dir, Some(revision)).unwrap().1.is_none());
        let mut output = Vec::new();
        assert!(stream_service(Ok(dir.clone()), &mut output).unwrap());
        let text = String::from_utf8(output).unwrap();
        assert!(text.len() > PREVIEW_BYTES);
        assert!(text.contains("first retained entry") && text.contains("latest entry"));
        drop(session);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn service_log_copy_includes_legacy_and_current_service_logs_only() {
        let archive = tempfile::tempdir().unwrap();
        let current = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        fs::write(archive.path().join("auto-apply.previous.log"), "archived service entry").unwrap();
        fs::write(current.path().join("auto-1.log"), "current service entry").unwrap();
        fs::write(current.path().join("program-1.log"), "unrelated program entry").unwrap();
        let sources = vec![archive.path().to_owned(), current.path().to_owned()];
        write_service_log_copy(destination.path(), sources).unwrap();

        let report = fs::read_to_string(destination.path().join("windows-service.log")).unwrap();
        assert!(report.contains("archived service entry"));
        assert!(report.contains("current service entry"));
        assert!(!report.contains("unrelated program entry"));
    }

    #[test]
    fn writer_flushes_before_export_and_keeps_headset_export_separate() {
        let dir = std::env::temp_dir().join(file_stem("steam-frame-writer-test"));
        let (sender, receiver) = mpsc::sync_channel(WRITE_QUEUE);
        let log = GuiLog { sender, error: Arc::default(), omitted: Arc::default() };
        let (error, omitted, destination) = (log.error.clone(), log.omitted.clone(), dir.clone());
        let worker = thread::spawn(move || write_gui_logs(receiver, &error, &omitted, Ok(destination)));
        log.record("app only".into(), GuiSource::Program);
        log.record("receiver entry".into(), GuiSource::Receiver);
        log.record("headset entry".into(), GuiSource::Headset);
        let files = log.files(Instant::now() + LOG_WAIT).unwrap();
        assert!(!files.omitted);
        let mut program = Vec::new();
        files.program.unwrap().stream(&mut program).unwrap();
        let program = String::from_utf8(program).unwrap();
        assert!(program.contains("app only") && program.contains("headset entry") && program.contains("receiver entry"));
        let mut headset = Vec::new();
        files.headset.unwrap().stream(&mut headset).unwrap();
        assert_eq!(headset, b"headset entry\n");
        let mut receiver_text = String::new();
        let notes = scan_history(&dir, "receiver", |_, chunk| receiver_text.push_str(chunk)).unwrap();
        assert!(notes.is_empty());
        assert!(receiver_text.contains("receiver entry"));
        assert!(!receiver_text.contains("app only") && !receiver_text.contains("headset entry"));
        log.finish(worker).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn receiver_rotation_limits_each_file_and_keeps_latest_entries() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::new_gui(dir.path(), "receiver").unwrap();
        let record = "r".repeat(MAX_SIZE as usize - 100);
        for _ in 0..=RETAINED_FILES {
            session.append(&record).unwrap();
            session.append("x".repeat(110).as_str()).unwrap();
        }
        session.append("[ERROR] latest receiver issue").unwrap();
        session.flush().unwrap();
        let files: Vec<_> = fs::read_dir(dir.path()).unwrap().map(|entry| entry.unwrap()).collect();
        assert_eq!(files.len(), RETAINED_FILES);
        assert!(files.iter().all(|file| file.metadata().unwrap().len() <= MAX_SIZE));
        let mut found = false;
        scan_history(dir.path(), "receiver", |_, chunk| found |= chunk.contains("latest receiver issue")).unwrap();
        assert!(found);
    }

    #[test]
    fn log_writer_waits_are_bounded_with_a_full_queue_or_no_reply() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let log = GuiLog { sender, error: Arc::default(), omitted: Arc::default() };
        let short = Duration::from_millis(30);
        // The request reaches the queue, but the writer is stalled.
        assert_eq!(log.files(Instant::now() + short).err(), Some(log_wait_error(RecvTimeoutError::Timeout)));
        // The first request still fills the queue.
        assert_eq!(log.files(Instant::now() + short).err(), Some(log_wait_error(RecvTimeoutError::Timeout)));
        assert!(matches!(receiver.try_recv(), Ok(WriteRequest::Flush(_))));

        let (release, blocked) = mpsc::channel();
        let worker = thread::spawn(move || {
            assert!(matches!(receiver.recv().unwrap(), WriteRequest::Stop));
            let _ = blocked.recv();
        });
        let result = log.finish_before(worker, Instant::now() + short);
        let _ = release.send(());
        assert_eq!(result.unwrap_err(), log_wait_error(RecvTimeoutError::Timeout));
    }

    #[test]
    fn service_export_skips_locked_files_and_keeps_readable_logs() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = OpenOptions::new().write(true).create_new(true).share_mode(0)
            .open(dir.path().join("auto-1.log")).unwrap();
        fs::write(dir.path().join("auto-2.log"), b"readable service entry\n").unwrap();
        fs::write(dir.path().join("auto-apply.log"), b"historical service entry\n").unwrap();
        let export = dir.path().join("export.txt");
        let complete = write_export(&export, |output| {
            writeln!(output, "program entry").unwrap();
            stream_service(Ok(dir.path().to_owned()), output)
        }).unwrap();
        let result = fs::read_to_string(&export).unwrap();
        assert!(!complete);
        assert!(result.contains("program entry") && result.contains("readable service entry"));
        assert!(result.contains("historical service entry"));
        assert!(result.contains("auto-1.log: "));
        drop(blocked);
    }

    #[test]
    fn service_export_records_an_invalid_directory_in_the_output() {
        let dir = tempfile::tempdir().unwrap();
        let invalid = dir.path().join("not-a-directory");
        fs::write(&invalid, b"").unwrap();
        let mut output = Vec::new();
        assert!(!stream_service(Ok(invalid), &mut output).unwrap());
        assert!(String::from_utf8(output).unwrap().contains("not-a-directory"));
    }

    #[test]
    fn export_failure_keeps_the_previous_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("export.txt");
        fs::write(&path, b"previous").unwrap();
        let fail: Result<()> = write_export(&path, |output| {
            output.write_all(b"incomplete").unwrap();
            Err("source log disappeared".into())
        });
        assert_eq!(fail.unwrap_err(), "source log disappeared");
        assert_eq!(fs::read(&path).unwrap(), b"previous");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        write_export(&path, |output| output.write_all(b"complete").map_err(|e| e.to_string())).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"complete");
    }

    #[test]
    fn logs_use_executable_parent_not_working_directory_or_service_copy() {
        let expected = PathBuf::from(r"F:\tools\steam-frame-6ghz-tool-cache\logs");
        assert_eq!(beside(Path::new(r"F:\tools\steam-frame-6ghz-tool.exe")).unwrap(), expected);
        let legacy = PathBuf::from(r"F:\tools\logs");
        assert_eq!(from_service_config(legacy).unwrap(), expected);
        assert_eq!(from_service_config(expected.clone()).unwrap(), expected);
        assert!(local_absolute(&expected));
        for path in [
            r"logs",
            r"F:logs",
            r"F:\tools\..\logs",
            r"\\server\share\logs",
            r"F:\tools:stream\logs",
        ] {
            assert!(!local_absolute(Path::new(path)), "{path}");
        }
    }
    #[test]
    fn fresh_cache_contains_program_and_service_logs() {
        let program_dir = tempfile::tempdir().unwrap();
        let dir = beside(&program_dir.path().join("steam-frame-6ghz-tool.exe")).unwrap();

        let program = Session::new_gui(&dir, "program").unwrap();
        let service = Session::new(&dir).unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        assert!(!program_dir.path().join(LOG_DIR).exists());
        drop((program, service));
    }

    #[test]
    fn cleanup_removes_only_named_logs_older_than_30_days() {
        let dir = std::env::temp_dir().join(format!("steam-frame-log-test-{}-{}",
            std::process::id(), SEQUENCE.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&dir).unwrap();
        let old = dir.join("auto-20260101T000000Z-1-00000000000000000000.log");
        let old_program = dir.join("program-20260101T000000Z-1-00000000000000000000.log");
        let fresh = dir.join("auto-20260101T000000Z-1-00000000000000000001.log");
        let other = dir.join("other.log");
        let file = File::create(&old).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(
            SystemTime::now() - KEEP_AGE - Duration::from_secs(60))).unwrap();
        drop(file);
        let file = File::create(&old_program).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(
            SystemTime::now() - KEEP_AGE - Duration::from_secs(60))).unwrap();
        drop(file);
        File::create(&fresh).unwrap();
        File::create(&other).unwrap();
        Session::cleanup(&dir).unwrap();
        assert!(!old.exists());
        assert!(!old_program.exists());
        assert!(fresh.exists() && other.exists());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn program_logs_do_not_appear_in_service_log_reader() {
        let dir = std::env::temp_dir().join(format!("steam-frame-program-log-test-{}-{}",
            std::process::id(), SEQUENCE.fetch_add(1, Ordering::Relaxed)));
        let program = Session::new_gui(&dir, "program").unwrap();
        program.write("program only").unwrap();
        assert!(read(&dir).unwrap().is_empty());
        let service = Session::new(&dir).unwrap();
        service.write("service only").unwrap();
        let text = read(&dir).unwrap();
        assert!(text.contains("service only"));
        assert!(!text.contains("program only"));
        drop((program, service));
        fs::remove_dir_all(dir).unwrap();
    }
}
