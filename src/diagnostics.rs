use crate::{logs::{self, GuiLog, RecentLines}, service, ui_log::{self, Level}};
use std::{io::Write, path::{Path, PathBuf}, sync::{Arc, mpsc::{self, Receiver}}, thread};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Source {
    #[default]
    Program,
    Receiver,
    WindowsService,
    Headset,
    Watcher,
}

impl Source {
    pub const ALL: [Self; 5] = [Self::Program, Self::Receiver, Self::WindowsService, Self::Headset, Self::Watcher];

    pub fn label(self) -> &'static str {
        match self {
            Self::Program => "软件本身",
            Self::Receiver => "接收器操作",
            Self::WindowsService => "Windows 自启服务",
            Self::Headset => "SteamOS 头显操作",
            Self::Watcher => "SteamOS 自启脚本",
        }
    }
}

#[derive(Default)]
pub struct History {
    pub raw: RecentLines,
    pub issues: RecentLines,
    pub errors: usize,
    pub warnings: usize,
    pub notes: Vec<String>,
}

impl History {
    pub fn add(&mut self, text: &str) {
        self.add_lines(text, false);
    }

    fn add_lines(&mut self, text: &str, legacy_commands: bool) {
        let mut command_body = false;
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            self.raw.push(line);
            let body = message(line);
            if legacy_commands {
                // Older SSH operation logs include complete multiline shell scripts.
                if body.starts_with("$ ") {
                    command_body = true;
                    continue;
                }
                if timestamped(line) || body.starts_with("[exit ") || body.starts_with("[ERROR] ") {
                    command_body = false;
                }
                if command_body { continue; }
            }
            match severity(line) {
                Level::Info => continue,
                Level::Warning => self.warnings += 1,
                Level::Error => self.errors += 1,
            }
            self.issues.push(line);
        }
    }
}

fn timestamped(line: &str) -> bool {
    line.as_bytes().get(0..12).is_some_and(|prefix| {
        prefix[0] == b'[' && prefix[5] == b'-' && prefix[8] == b'-' && prefix[11] == b'T'
    })
}

fn message(line: &str) -> &str {
    if timestamped(line) {
        return line.split_once("] ").map_or(line, |(_, body)| body);
    }
    if line.as_bytes().get(19..21) == Some(b"Z ") {
        return &line[21..];
    }
    line
}

pub fn severity(line: &str) -> Level {
    let body = message(line);
    if body.starts_with("$ ") || (body.starts_with("--- ") && body.ends_with(" ---")) {
        return Level::Info;
    }
    // Keep the warning level even when the OS error text matches an error heuristic.
    // Older watchers append the log failure to the original journal event.
    if body.starts_with("[WARN] watcher log write failed (")
        || (body.starts_with("[INFO] watcher-v2 ") && body.contains(" (watcher log write failed: "))
    {
        return Level::Warning;
    }
    match ui_log::level(body) {
        Level::Info => {
            let lower = body.to_ascii_lowercase();
            if ["error ", "error:", "[error]", "fatal:", "failed:", "traceback (", "[fatal]"]
                .iter().any(|prefix| lower.starts_with(prefix))
                || ["timed out", "connection refused", "connection reset", " failed with result ",
                    " main process exited, ", "失败。", "超时，"]
                    .iter().any(|needle| lower.contains(needle))
            {
                Level::Error
            } else if ["[warning]", "[warn]", "warning:", "warn:"].iter().any(|prefix| lower.starts_with(prefix))
                || ["6G NOT Support", "环境异常", "待确认", "输出已截断", "connection closed"]
                    .iter().any(|needle| body.contains(needle))
            {
                Level::Warning
            } else {
                Level::Info
            }
        }
        level => level,
    }
}

#[derive(Default)]
pub struct LogView {
    pub directory: Option<PathBuf>,
    pub latest_file: Option<PathBuf>,
    pub legacy_directories: Vec<PathBuf>,
    pub history: History,
}

impl LogView {
    fn read(directories: &logs::GuiDirectories, family: &str) -> Self {
        let mut view = Self::default();
        for dir in &directories.legacy {
            if view.scan(dir, family) {
                view.legacy_directories.push(dir.clone());
            }
        }
        match &directories.active {
            Ok(dir) => {
                view.scan(dir, family);
                if dir.is_dir() { view.directory = Some(dir.clone()); }
            }
            Err(error) => view.history.notes.push(error.clone()),
        }
        view
    }

    fn scan(&mut self, dir: &std::path::Path, family: &str) -> bool {
        let mut found = false;
        // Each snapshot already includes the retained remote history. Prefer the
        // current directory's latest snapshot over matching copies in older folders.
        let mut snapshot = History::default();
        let history = if family == "watcher" { &mut snapshot } else { &mut self.history };
        let result = logs::scan_history(dir, family, |path, text| {
            found = true;
            if self.latest_file.as_deref() != Some(path) {
                self.latest_file = Some(path.to_path_buf());
            }
            history.add_lines(text, matches!(family, "program" | "headset"));
        });
        if family == "watcher" && found {
            snapshot.notes = std::mem::take(&mut self.history.notes);
            self.history = snapshot;
        }
        match result {
            Ok(notes) => self.history.notes.extend(notes),
            Err(error) => self.history.notes.push(error),
        }
        found
    }

    fn windows_service() -> Self {
        let mut view = Self::default();
        let directories = service::LogDirectories::resolve();
        for source in directories.previous {
            match source {
                Ok(dir) => {
                    if view.scan(&dir, "auto") {
                        view.legacy_directories.push(dir);
                    }
                }
                Err(error) => view.history.notes.push(error),
            }
        }
        match directories.current {
            Ok(dir) => {
                view.scan(&dir, "auto");
                if dir.is_dir() { view.directory = Some(dir); }
            }
            Err(error) => view.history.notes.push(error),
        }
        if view.directory.is_none() && !view.legacy_directories.is_empty() {
            view.directory = view.legacy_directories.pop();
        }
        view
    }

    fn fallback(&mut self, recent: &RecentLines) {
        if (self.history.raw.is_empty() || self.directory.is_none()) && !recent.is_empty() {
            let note = if self.history.raw.is_empty() {
                "当前显示本次运行的内存日志。"
            } else {
                "另显示本次运行的内存日志。"
            };
            self.history.notes.push(note.into());
            for record in recent.iter() {
                self.history.add(record);
            }
        }
    }
}

#[derive(Default)]
struct LocalLogs {
    program: LogView,
    receiver: LogView,
    service: LogView,
    headset: LogView,
    watcher: LogView,
}

pub struct WatcherResult {
    pub target: String,
    pub checked_at: String,
    pub status: String,
    pub view: LogView,
}

fn watcher_report(context: &str, snapshot: &crate::frame::WatcherDiagnosis) -> String {
    let mut report = format!("{context}\n");
    for note in &snapshot.notes {
        report.push_str(note);
        report.push('\n');
    }
    if !snapshot.history.trim().is_empty() {
        report.push('\n');
        report.push_str(snapshot.history.trim_start_matches('\n'));
    }
    if !snapshot.live_output.is_empty() {
        report.push_str("\n\n--- 头显实时状态原始输出 ---\n");
        report.push_str(&snapshot.live_output);
    }
    report
}

pub(crate) fn export_watcher_snapshot(
    path: &Path, target: &str, snapshot: &crate::frame::WatcherDiagnosis,
) -> Result<bool, String> {
    let context = format!("头显 {target} · {}\n{}", crate::backend::timestamp(), snapshot.status);
    let report = watcher_report(&context, snapshot);
    logs::write_export(path, |output| {
        output.write_all("\u{feff}".as_bytes())
            .and_then(|()| output.write_all(report.as_bytes()))
            .map_err(|error| error.to_string())?;
        Ok(snapshot.complete)
    })
}

impl WatcherResult {
    pub fn collect(
        target: String, snapshot: crate::frame::WatcherDiagnosis, directory: crate::protocol::Result<PathBuf>,
    ) -> Self {
        let checked_at = crate::backend::timestamp();
        let context = format!("头显 {target} · {checked_at}\n{}", snapshot.status);
        let contents = watcher_report(&context, &snapshot);
        let mut history = History::default();
        history.add(&context);
        history.add(&snapshot.history);
        history.notes = snapshot.notes;
        let (directory, latest_file) = match directory.and_then(|dir| {
            let path = logs::save_watcher_snapshot(&dir, &contents)?;
            Ok((dir, path))
        }) {
            Ok((dir, path)) => (Some(dir), Some(path)),
            Err(error) => {
                history.notes.push(format!("本地快照保存失败：{error}"));
                (None, None)
            }
        };
        Self { target, checked_at, status: snapshot.status, view: LogView { directory, latest_file, history, ..LogView::default() } }
    }
}

#[derive(Default)]
pub struct Diagnostics {
    pub source: Source,
    pub issues_only: bool,
    pub action_error: Option<String>,
    pub watcher: Option<WatcherResult>,
    pub watcher_error: Option<String>,
    local: LocalLogs,
    receiver: Option<Receiver<LocalLogs>>,
    directory_open: Option<DirectoryOpen>,
    service_log_folder: Option<Arc<tempfile::TempDir>>,
}

struct DirectoryOpen {
    source: Source,
    receiver: Receiver<Result<Option<Arc<tempfile::TempDir>>, String>>,
}

impl Diagnostics {
    pub fn refreshing(&self) -> bool {
        self.receiver.is_some()
    }

    pub fn opening_directory(&self) -> bool {
        self.directory_open.is_some()
    }

    pub fn open_directory(&mut self, legacy: Option<&Path>) {
        if self.opening_directory() { return; }
        let Some(path) = legacy.or(self.view().directory.as_deref()).map(Path::to_path_buf) else { return; };
        let source = self.source;
        let service_paths = (source == Source::WindowsService).then(|| self.view().legacy_directories.clone());
        let service_log_folder = self.service_log_folder.clone();
        let (tx, receiver) = mpsc::channel();
        self.action_error = None;
        match thread::Builder::new().spawn(move || {
            let open = || {
                let Some(mut paths) = service_paths else {
                    logs::open_directory(&path)?;
                    return Ok(None);
                };
                paths.push(path);
                let folder = match service_log_folder {
                    Some(folder) => folder,
                    None => Arc::new(tempfile::Builder::new().prefix("steam-frame-service-logs-").tempdir()
                        .map_err(|error| format!("无法创建服务日志副本目录：{error}"))?),
                };
                logs::write_service_log_copy(folder.path(), paths)
                    .map_err(|error| format!("无法写入服务日志副本：{error}"))?;
                logs::open_directory(folder.path())?;
                Ok(Some(folder))
            };
            let _ = tx.send(open());
        }) {
            Ok(_) => self.directory_open = Some(DirectoryOpen { source, receiver }),
            Err(error) => self.action_error = Some(format!("无法启动打开日志目录的任务：{error}")),
        }
    }

    pub fn poll_directory_open(&mut self) -> bool {
        let Some(open) = &self.directory_open else { return false; };
        let result = match open.receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => Err("打开日志目录的任务意外结束。".into()),
        };
        let source = open.source;
        self.directory_open = None;
        match result {
            Ok(Some(folder)) => self.service_log_folder = Some(folder),
            Err(error) if self.source == source => self.action_error = Some(error),
            _ => {}
        }
        true
    }

    pub fn refresh(
        &mut self, directories: logs::GuiDirectories, writer: Option<GuiLog>, program: RecentLines, receiver: RecentLines,
        service: RecentLines, demo: bool,
    ) {
        if self.refreshing() { return; }
        self.action_error = None;
        let (tx, rx) = mpsc::channel();
        self.receiver = Some(rx);
        thread::spawn(move || {
            let mut local = LocalLogs::default();
            if !demo {
                let flush = writer.as_ref().map(GuiLog::flush_for_diagnosis);
                local.program = LogView::read(&directories, "program");
                local.receiver = LogView::read(&directories, "receiver");
                local.headset = LogView::read(&directories, "headset");
                local.watcher = LogView::read(&directories, "watcher");
                local.service = LogView::windows_service();
                if let Some(Err(error)) = flush {
                    for view in [&mut local.program, &mut local.receiver, &mut local.headset] {
                        view.history.notes.push(error.clone());
                    }
                }
            }
            local.program.fallback(&program);
            local.receiver.fallback(&receiver);
            local.service.fallback(&service);
            let _ = tx.send(local);
        });
    }

    pub fn poll_logs(&mut self) -> bool {
        match self.receiver.as_ref().map(Receiver::try_recv) {
            Some(Ok(local)) => self.local = local,
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.action_error = Some("诊断读取线程意外结束。".into());
            }
            _ => return false,
        }
        self.receiver = None;
        true
    }

    pub fn view(&self) -> &LogView {
        match self.source {
            Source::Program => &self.local.program,
            Source::Receiver => &self.local.receiver,
            Source::WindowsService => &self.local.service,
            Source::Headset => &self.local.headset,
            Source::Watcher => self.watcher.as_ref().map_or(&self.local.watcher, |result| &result.view),
        }
    }

    pub fn legacy_directories(&self) -> &[PathBuf] {
        if self.source == Source::Watcher {
            &self.local.watcher.legacy_directories
        } else {
            &self.view().legacy_directories
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_include_old_gui_logs_and_prefer_the_current_watcher_snapshot() {
        let current = tempfile::tempdir().unwrap();
        let old = tempfile::tempdir().unwrap();
        for (directory, message) in [(current.path(), "current"), (old.path(), "legacy")] {
            for family in ["program", "watcher"] {
                std::fs::write(directory.join(format!("{family}-1.log")), message).unwrap();
            }
        }
        let directories = logs::GuiDirectories {
            active: Ok(current.path().into()),
            legacy: vec![old.path().into()],
        };
        let program = LogView::read(&directories, "program");
        assert_eq!(program.directory.as_deref(), Some(current.path()));
        assert_eq!(program.legacy_directories, directories.legacy);
        let messages: Vec<_> = program.history.raw.iter()
            .filter(|line| !line.starts_with("---"))
            .map(String::as_str).collect();
        assert_eq!(messages, ["legacy", "current"]);

        let watcher = LogView::read(&directories, "watcher");
        assert!(watcher.history.raw.iter().any(|line| line == "current"));
        assert!(!watcher.history.raw.iter().any(|line| line == "legacy"));
        assert_eq!(watcher.legacy_directories, directories.legacy);
    }

    #[test]
    fn service_panic_is_visible_and_counted_once_in_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        std::fs::write(path.join("auto-1.log"), "before").unwrap();
        std::fs::write(path.join("auto-3.log"), "after").unwrap();
        let (revision, _) = logs::service_preview(path, None).unwrap();
        let panic = "[2026-12-10T00:00:01.000Z] panic role=service-driver-worker run=1-2";
        std::fs::write(path.join("auto-panic-2.log"), panic).unwrap();
        let (_, preview) = logs::service_preview(path, Some(revision)).unwrap();
        assert_eq!(preview.unwrap().iter().map(String::as_str).collect::<Vec<_>>(), ["before", panic, "after"]);

        let mut view = LogView::default();
        assert!(view.scan(path, "auto"));
        assert_eq!(view.history.errors, 1);
        assert_eq!(view.history.issues.iter().next().unwrap(), panic);
        assert!(view.history.raw.iter().any(|line| line.contains("auto-panic-2.log")));
    }

    #[test]
    fn diagnostics_recognize_remote_and_local_failures_without_flagging_success() {
        let mut history = History::default();
        history.add_lines(concat!(
            "[2026-12-10T00:00:00.000Z] $ sudo sh -c 'echo Error:'\n",
            "echo '[ERROR] fallback'\n",
            "[2026-12-10T00:00:01.000Z] [exit 3]\n",
            "2026-12-10T00:00:02Z [WARN] Repair rate limited\n",
            "result=0, bytes=336\n",
            "执行结果：Ok(US)；uncertain=false\n",
        ), true);
        assert_eq!((history.errors, history.warnings), (1, 1));
        assert_eq!(history.issues.iter().count(), 2);
        assert_eq!(history.raw.iter().count(), 6);
    }

    #[test]
    fn watcher_log_write_warnings_are_visible_in_issues_only() {
        let readback = "2026-12-10T00:00:01Z [INFO] watcher-v2 0123456789abcdef0123456789abcdef 1 VERIFIED global=US phy#12=US";
        let warning = "2026-12-10T00:00:01Z [WARN] watcher log write failed (0123456789abcdef0123456789abcdef #1 VERIFIED): Permission denied";
        let legacy = format!("{readback} (watcher log write failed: disk full)");
        let mut history = History::default();
        history.add(&format!("{readback}\n{warning}\n{legacy}"));

        assert_eq!(history.raw.iter().count(), 3);
        assert_eq!((history.errors, history.warnings), (0, 2));
        let issues: Vec<_> = history.issues.iter().map(String::as_str).collect();
        assert_eq!(issues, [warning, legacy.as_str()]);
    }

    #[test]
    fn issues_remain_visible_after_rotated_history_exceeds_preview() {
        let mut history = History::default();
        history.add("[2026-12-09T00:00:00.000Z] [ERROR] retained failure");
        history.add(&"normal activity\n".repeat(1_100));
        assert_eq!(history.raw.iter().count(), 1_000);
        assert!(!history.raw.iter().any(|line| line.contains("retained failure")));
        assert_eq!(history.errors, 1);
        assert!(history.issues.iter().any(|line| line.contains("retained failure")));
    }
}
