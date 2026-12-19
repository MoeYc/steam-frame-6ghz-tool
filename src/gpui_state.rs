use crate::{backend::{self, Adapter, Report}, logs, protocol, service, ui_log::{self, Filter, Level}};
use std::{io::Write, path::PathBuf, sync::mpsc::{self, Receiver}, thread, time::{Duration, Instant}};

enum AutoAction {
    Install,
    Uninstall,
    Cleanup,
}

enum Event {
    Devices(
        protocol::Result<Vec<Adapter>>,
        protocol::Result<service::State>,
    ),
    Operation(Report),
    AutoApply(protocol::Result<String>, protocol::Result<service::State>),
}
struct ServiceSnapshot {
    epoch: u64,
    state: protocol::Result<service::State>,
    logs: protocol::Result<(u64, Option<logs::RecentLines>, PathBuf)>,
}
struct App {
    adapters: Vec<Adapter>,
    selected: Option<usize>,
    receiver: Option<Receiver<Event>>,
    refreshing: bool,
    device_status: Option<protocol::Status>,
    status: String,
    status_level: Level,
    receiver_status: bool,
    log: logs::RecentLines,
    receiver_log: logs::RecentLines,
    program_log: Option<logs::GuiLog>,
    gui_log_directories: logs::GuiDirectories,
    writer_error: Option<String>,
    service_log: logs::RecentLines,
    rows: Vec<ui_log::Row>,
    visible_rows: Vec<usize>,
    logs_dirty: bool,
    filter: Filter,
    errors_only: bool,
    confirm: Option<Adapter>,
    confirm_auto: Option<bool>,
    confirm_service_update: bool,
    error_popup: Option<String>,
    uncertain: bool,
    demo: bool,
    auto_state: Option<service::State>,
    auto_error: Option<String>,
    log_error: Option<String>,
    service_receiver: Option<Receiver<ServiceSnapshot>>,
    service_revision: Option<u64>,
    next_service_refresh: Instant,
    service_epoch: u64,
    log_dir: Option<PathBuf>,
    export_receiver: Option<Receiver<logs::ExportResult>>,
    export_notice: Option<(String, Level)>,
    diagnostics: crate::diagnostics::Diagnostics,
    diagnosis_previews: [[Option<gpui_kit::base::TextView>; 2]; crate::diagnostics::Source::ALL.len()],
    diagnosis_scroll: gpui_kit::ScrollHandle,
}
impl App {
    #[cfg(test)]
    fn empty(demo: bool) -> Self {
        Self::with_log_directories(demo, logs::GuiDirectories::resolve(false))
    }
    fn with_log_directories(demo: bool, gui_log_directories: logs::GuiDirectories) -> Self {
        Self {
            adapters: vec![],
            selected: None,
            receiver: None,
            refreshing: false,
            device_status: None,
            status: "请选择适配器。".into(),
            status_level: Level::Info,
            receiver_status: true,
            log: logs::RecentLines::default(),
            receiver_log: logs::RecentLines::default(),
            program_log: None,
            gui_log_directories,
            writer_error: None,
            service_log: logs::RecentLines::default(),
            rows: vec![],
            visible_rows: vec![],
            logs_dirty: true,
            filter: Filter::All,
            errors_only: false,
            confirm: None,
            confirm_auto: None,
            confirm_service_update: false,
            error_popup: None,
            uncertain: false,
            demo,
            auto_state: None,
            auto_error: None,
            log_error: None,
            service_receiver: None,
            service_revision: None,
            next_service_refresh: Instant::now(),
            service_epoch: 0,
            log_dir: None,
            export_receiver: None,
            export_notice: None,
            diagnostics: Default::default(),
            diagnosis_previews: Default::default(),
            diagnosis_scroll: gpui_kit::ScrollHandle::new(),
        }
    }
    fn new(demo: bool, program_log: Option<logs::GuiLog>, directories: logs::GuiDirectories) -> Self {
        let mut app = Self::with_log_directories(demo, directories);
        app.program_log = program_log;
        app.record(&format!(
            "{} {}",
            crate::APP_NAME,
            env!("CARGO_PKG_VERSION")
        ));
        if demo {
            app.service_log.push(&format!(
                "[{}] 设备触发服务启动（演示）\n[{}] 已是 US / MANUAL，未重复设置。\n[{}] [ERROR] 演示错误：设备已移除，未发送设置。",
                backend::timestamp(),
                backend::timestamp(),
                backend::timestamp()
            ));
        }
        app.refresh();
        app
    }
    fn record(&mut self, text: &str) {
        let entry = self.preview_record(text);
        if let Some(log) = &self.program_log {
            log.record(entry, logs::GuiSource::Program);
        }
    }
    fn record_receiver(&mut self, text: &str) {
        let entry = self.preview_record(text);
        self.receiver_log.push(&entry);
        if let Some(log) = &self.program_log {
            let source = if self.demo { logs::GuiSource::Program } else { logs::GuiSource::Receiver };
            log.record(entry, source);
        }
    }
    fn refresh_diagnostics(&mut self) {
        self.diagnostics.refresh(
            self.gui_log_directories.clone(), self.program_log.clone(), self.log.clone(), self.receiver_log.clone(),
            self.service_log.clone(), self.demo,
        );
    }
    fn preview_record(&mut self, text: &str) -> String {
        let entry = format!("[{}] {text}", backend::timestamp());
        self.log.push(&entry);
        self.logs_dirty = true;
        entry
    }
    fn poll_log_writer(&mut self) {
        if let Some(error) = self.program_log.as_ref().and_then(logs::GuiLog::take_error) {
            self.writer_error = Some(error.clone());
            self.status = format!("程序日志写入异常: {error}");
            self.status_level = Level::Warning;
            self.receiver_status = false;
            self.preview_record(&format!("[WARN] {}", self.status));
        }
    }
    fn failure(&mut self, summary: &str, detail: String, popup: bool) {
        self.status = summary.into();
        self.status_level = Level::Error;
        self.receiver_status = false;
        self.record(&format!("[ERROR] {detail}"));
        if popup {
            self.error_popup = Some(detail);
        }
    }
    fn receiver_failure(&mut self, summary: &str, detail: &str) {
        self.adapter_status(summary, Level::Error);
        self.record_receiver(&format!("[ERROR] {detail}"));
    }
    fn busy_status(&mut self, message: &str) {
        self.status = message.into();
        self.status_level = Level::Info;
        self.receiver_status = false;
    }
    fn adapter_status(&mut self, message: &str, level: Level) {
        self.status = message.into();
        self.status_level = level;
        self.receiver_status = true;
    }
    fn refresh(&mut self) {
        if self.receiver.is_some() {
            return;
        }
        self.selected = None;
        self.adapters.clear();
        self.device_status = None;
        self.confirm = None;
        self.adapter_status("正在查找 Steam Frame 适配器…", Level::Info);
        self.record_receiver("开始枚举 Steam Frame 接收器。");
        self.next_service_refresh = Instant::now();
        let (tx, rx) = mpsc::channel();
        self.receiver = Some(rx);
        self.refreshing = true;
        let demo = self.demo;
        let demo_state = self.auto_state.unwrap_or_default();
        thread::spawn(move || {
            let devices = if demo {
                Ok(vec![demo_adapter()])
            } else {
                backend::enumerate()
            };
            let auto = if demo {
                Ok(demo_state)
            } else {
                service::state()
            };
            let _ = tx.send(Event::Devices(devices, auto));
        });
    }
    fn reset_service_snapshot(&mut self) {
        self.service_epoch += 1;
        self.service_revision = None;
        self.next_service_refresh = Instant::now();
    }
    fn set_auto(&mut self, action: AutoAction) {
        if self.receiver.is_some() {
            return;
        }
        self.confirm_auto = None;
        self.reset_service_snapshot();
        self.busy_status(match action {
            AutoAction::Install => "正在安装自动应用服务…",
            AutoAction::Uninstall => "正在停止并卸载服务，请稍候…",
            AutoAction::Cleanup => "正在清理服务残留…",
        });
        self.record(&self.status.clone());
        let (tx, rx) = mpsc::channel();
        self.receiver = Some(rx);
        let demo = self.demo;
        thread::spawn(move || {
            if demo {
                let install = matches!(action, AutoAction::Install);
                let _ = tx.send(Event::AutoApply(
                    Ok("演示模式：未修改系统。".into()),
                    Ok(service::State {
                        installed: install,
                        enabled: install,
                        ..Default::default()
                    }),
                ));
                return;
            }
            let result = match action {
                AutoAction::Install => service::install(),
                AutoAction::Uninstall => service::uninstall(),
                AutoAction::Cleanup => service::cleanup_pending_uninstall(),
            };
            let _ = tx.send(Event::AutoApply(result, service::state()));
        });
    }
    fn update_service(&mut self) {
        if self.receiver.is_some() {
            return;
        }
        self.confirm_service_update = false;
        let retry_start = self.auto_state.is_some_and(|s| s.needs_start);
        let (status, log) = if retry_start {
            ("正在重试启动自动应用服务…", "用户确认重试启动自动应用服务")
        } else {
            ("正在更新自动应用服务…", "用户确认更新自动应用服务副本")
        };
        self.busy_status(status);
        self.record(log);
        let (tx, rx) = mpsc::channel();
        self.receiver = Some(rx);
        thread::spawn(move || {
            let _ = tx.send(Event::AutoApply(service::update(), service::state()));
        });
    }
    fn update_auto_state(&mut self, result: protocol::Result<service::State>) {
        match result {
            Ok(state) => {
                if state.paused {
                    self.device_status = None;
                    self.confirm = None;
                }
                self.auto_state = Some(state);
                self.auto_error = None;
            }
            Err(e) => {
                if self.auto_error.as_ref() != Some(&e) {
                    self.record(&format!("[ERROR] 读取服务状态失败：{e}"));
                }
                self.auto_state = None;
                self.auto_error = Some(e);
            }
        }
    }
    fn can_set_us(&self) -> bool {
        self.receiver.is_none()
            && !self.auto_state.is_some_and(|state| state.paused)
            && self.selected.is_some()
            && self.device_status.as_ref().is_some_and(|status| !status.manual_us_supported())
    }
    fn start(&mut self, adapter: Adapter, set_us: bool) {
        if self.receiver.is_some() || (set_us && !self.can_set_us()) {
            return;
        }
        if self.auto_state.is_some_and(|state| state.paused) {
            self.adapter_status("自动应用已暂停，暂不查询设备。请查看服务日志。", Level::Warning);
            return;
        }
        self.confirm = None;
        self.record_receiver(&format!(
            "{}：{} [{}]",
            if set_us {
                "用户确认设置 US"
            } else {
                "查询状态"
            },
            adapter.name,
            adapter.id
        ));
        self.adapter_status(if set_us {
            "正在设置 US 并复查…"
        } else {
            "正在读取设备状态…"
        }, Level::Info);
        let (tx, rx) = mpsc::channel();
        self.receiver = Some(rx);
        let demo = self.demo;
        thread::spawn(move || {
            let result = if demo {
                Report {
                    status: Ok(protocol::Status { country: if set_us { "US" } else { "CN" }.into(),
                        info: if set_us { "[6G Info]\n6G Support (domain:05), due to REGU_RSN_MANUAL" }
                        else { "[6G Info]\n6G NOT Support\n[Hint] domain (00), country (CN), wwsku rsn REGU_RSN_11D" }.into() }),
                    logs: vec!["演示数据：未调用设备 API。".into()],
                    outcome: backend::Outcome::Normal,
                }
            } else {
                backend::operate(&adapter, set_us)
            };
            let _ = tx.send(Event::Operation(result));
        });
    }
    fn select(&mut self, selected: Option<usize>) {
        if self.receiver.is_some() || self.selected == selected {
            return;
        }
        self.selected = selected;
        self.device_status = None;
        self.confirm = None;
        self.adapter_status("请选择适配器。", Level::Info);
        if let Some(adapter) = selected.and_then(|i| self.adapters.get(i)).cloned() {
            match adapter.compatibility.as_ref() {
                Ok(_) => self.start(adapter, false),
                Err(reason) => {
                    self.receiver_failure(&format!("当前无法设置。{reason}"), reason);
                }
            }
        }
    }
    fn save(&mut self) {
        if self.export_receiver.is_some() { return; }
        self.export_notice = None;
        let program = self.program_log.clone();
        let program_preview = self.log.clone();
        let service_preview = self.service_log.clone();
        let demo = self.demo;
        let dir = self.log_dir.clone();
        let (tx, rx) = mpsc::channel();
        self.export_receiver = Some(rx);
        thread::spawn(move || {
            let result = std::panic::catch_unwind(|| {
                let mut dialog = rfd::FileDialog::new()
                    .add_filter("日志", &["txt"])
                    .set_file_name("steam-frame-log.txt");
                if let Some(dir) = &dir { dialog = dialog.set_directory(dir); }
                let Some(path) = dialog.save_file() else { return Ok(None) };
                let complete = logs::write_export(&path, |output| {
                    writeln!(output, "\u{feff}{} 日志（UTC）", crate::APP_NAME)
                        .map_err(|e| e.to_string())?;
                    writeln!(output, "程序日志")
                        .map_err(|e| e.to_string())?;
                    let program_complete = logs::GuiLog::export(program.as_ref(), false, &program_preview, output)?;
                    writeln!(output, "\n服务日志")
                        .map_err(|e| e.to_string())?;
                    let service_complete = if demo {
                        service_preview.write_to(output).map_err(|e| e.to_string())?;
                        true
                    } else {
                        service::LogDirectories::resolve().export(output)?
                    };
                    Ok(program_complete && service_complete)
                })?;
                Ok(Some((path, complete)))
            }).unwrap_or_else(|_| Err("保存对话框意外终止".into()));
            let _ = tx.send(result);
        });
    }
    fn poll_export(&mut self) -> bool {
        let result = match self.export_receiver.as_ref().map(Receiver::try_recv) {
            Some(Ok(result)) => result,
            Some(Err(mpsc::TryRecvError::Disconnected)) => Err("保存对话框线程意外结束".into()),
            _ => return false,
        };
        self.export_receiver = None;
        match result {
            Ok(Some((path, complete))) => {
                let message = logs::export_message(&path, complete);
                self.status_level = if complete { Level::Info } else { Level::Warning };
                self.export_notice = Some((message.clone(), self.status_level));
                self.error_popup = Some(message.clone());
                self.record(&message);
            }
            Ok(None) => {}
            Err(error) => {
                self.export_notice = Some((format!("日志导出失败。{error}"), Level::Error));
                self.failure("日志导出失败。", error, true);
            }
        }
        true
    }
    fn poll_background(&mut self) -> bool {
        let previous_service_state = self.auto_state;
        let logs_were_dirty = self.logs_dirty;
        let device_changed = self.poll();
        let diagnosis_directory_changed = self.diagnostics.poll_directory_open();
        let diagnosis_changed = self.diagnostics.poll_logs();
        if diagnosis_changed {
            self.diagnosis_previews = Default::default();
        }
        let export_changed = self.poll_export();
        self.poll_service();
        for line in crate::gpui_frame::take_shared_logs() {
            self.preview_record(&line);
        }
        self.poll_log_writer();
        if let Some(error) = self.error_popup.take() {
            self.status = error;
            self.receiver_status = false;
            return true;
        }
        let logs_changed = self.logs_dirty && !logs_were_dirty;
        device_changed || diagnosis_changed || diagnosis_directory_changed || export_changed || logs_changed
            || self.auto_state != previous_service_state
    }

    fn poll(&mut self) -> bool {
        match self.receiver.as_ref().map(|r| r.try_recv()) {
            Some(Ok(event)) => {
                self.receiver = None;
                match event {
                    Event::Devices(result, auto) => {
                        self.refreshing = false;
                        self.update_auto_state(auto);
                        match result {
                            Ok(items) => {
                                self.adapter_status(if items.is_empty() {
                                    "未发现适配器。请插入设备，然后刷新。"
                                } else {
                                    "请选择适配器，选中后自动读取状态。"
                                }, Level::Info);
                                self.record_receiver(&format!("枚举完成，发现 {} 个接收器。", items.len()));
                                for a in &items {
                                    self.record_receiver(&format!(
                                        "发现 {} [{}] / {} / {:?}",
                                        a.name, a.id, a.pnp, a.compatibility
                                    ));
                                }
                                self.adapters = items;
                                if self.adapters.len() == 1 {
                                    self.select(Some(0));
                                }
                            }
                            Err(e) => self.receiver_failure(
                                "无法读取适配器，请查看日志。",
                                &e,
                            ),
                        }
                    }
                    Event::AutoApply(result, state) => {
                        self.reset_service_snapshot();
                        self.update_auto_state(state);
                        match result {
                            Ok(message) => {
                                self.record(&message);
                                match self.auto_state {
                                    Some(state) if state.installed =>
                                        self.busy_status("自动应用已安装，启动和运行状态见上方。"),
                                    Some(_) => self.busy_status("自动应用已关闭，日志已保留。"),
                                    None => {
                                        self.status = "操作已完成，但服务状态读取失败，请查看上方状态。".into();
                                        self.status_level = Level::Warning;
                                        self.receiver_status = false;
                                    }
                                }
                            }
                            Err(e) => {
                                let summary = if e.starts_with("权限不足") {
                                    "权限不足，请以管理员身份重新运行。"
                                } else {
                                    "自动应用配置失败。"
                                };
                                self.failure(summary, e, true);
                            }
                        }
                    }
                    Event::Operation(report) => {
                        for line in report.logs {
                            self.record_receiver(&line);
                        }
                        self.uncertain = report.outcome == backend::Outcome::Uncertain;
                        match report.status {
                            Ok(status) => {
                                self.record_receiver(&format!(
                                    "{}\n{}",
                                    status_summary(&status),
                                    status.info
                                ));
                                self.device_status = Some(status);
                                self.adapter_status("设备状态已更新。", Level::Info);
                            }
                            Err(e) => {
                                self.device_status = None;
                                let summary = if self.uncertain {
                                    "设置结果待确认，请刷新设备复查。".into()
                                } else {
                                    e.lines().next().unwrap_or("设备操作未完成，请查看日志。")
                                        .chars().take(160).collect::<String>()
                                };
                                self.receiver_failure(&summary, &e);
                            }
                        }
                    }
                }
                true
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.receiver = None;
                self.refreshing = false;
                self.uncertain = true;
                self.failure(
                    "操作中断，设备状态未知。",
                    "工作线程意外终止；不自动重试。".into(),
                    true,
                );
                true
            }
            _ => false,
        }
    }
    fn apply_snapshot(&mut self, snapshot: ServiceSnapshot) {
        if snapshot.epoch != self.service_epoch {
            return;
        }
        let finished = self.auto_state.is_some_and(|s| s.running)
            && snapshot.state.as_ref().is_ok_and(|s| !s.running && !s.paused && s.startup_failure.is_none());
        self.update_auto_state(snapshot.state);
        match snapshot.logs {
            Ok((revision, text, dir)) => {
                self.service_revision = Some(revision);
                self.log_dir = Some(dir);
                if let Some(text) = text {
                    self.service_log = text;
                    self.logs_dirty = true;
                }
                self.log_error = None;
            }
            Err(e) => {
                if self.log_error.as_ref() != Some(&e) {
                    self.record(&format!("[ERROR] 读取服务日志失败：{e}"));
                }
                self.log_error = Some(e); // Keep the last good log snapshot visible.
            }
        }
        if finished
            && self.receiver.is_none()
            && !self.confirming()
            && let Some(adapter) = self.selected.and_then(|i| self.adapters.get(i)).cloned()
            && adapter.supported()
        {
            self.start(adapter, false);
        }
    }
    fn poll_service(&mut self) {
        if self.demo {
            return;
        }
        match self.service_receiver.as_ref().map(|r| r.try_recv()) {
            Some(Ok(snapshot)) => {
                self.service_receiver = None;
                self.apply_snapshot(snapshot);
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.service_receiver = None;
                let message = "服务日志读取线程意外终止".to_string();
                if self.log_error.as_ref() != Some(&message) {
                    self.record(&format!("[ERROR] {message}"));
                }
                self.log_error = Some(message);
            }
            _ => {}
        }
        if self.service_receiver.is_none() && Instant::now() >= self.next_service_refresh {
            self.next_service_refresh = Instant::now() + Duration::from_secs(2);
            let (tx, rx) = mpsc::channel();
            self.service_receiver = Some(rx);
            let previous = self.service_revision;
            let epoch = self.service_epoch;
            thread::spawn(move || {
                let state = service::poll_state();
                let logs = (|| {
                    let dir = service::log_directory()?;
                    let (revision, text) = logs::service_preview(&dir, previous)?;
                    Ok((revision, text, dir))
                })();
                let _ = tx.send(ServiceSnapshot { epoch, state, logs });
            });
        }
    }
    fn confirming(&self) -> bool {
        self.confirm.is_some()
            || self.confirm_auto.is_some()
            || self.confirm_service_update
            || self.error_popup.is_some()
    }
    fn rebuild_logs(&mut self) {
        if !self.logs_dirty {
            return;
        }
        self.rows = ui_log::merge(&self.log, &self.service_log);
        self.visible_rows = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                self.filter.matches(row.source) && (!self.errors_only || row.level == Level::Error)
            })
            .map(|(i, _)| i)
            .collect();
        self.logs_dirty = false;
    }
}

fn adapter_label(adapter: &Adapter, all: &[Adapter]) -> String {
    let name = if !adapter.name.contains("模拟") {
        "Steam Frame USB 适配器"
    } else {
        "Steam Frame USB 适配器（演示）"
    };
    if all.len() > 1 {
        format!(
            "{name} · {}",
            &adapter.id[adapter.id.len().saturating_sub(8)..]
        )
    } else {
        name.into()
    }
}
fn six_status(status: &protocol::Status) -> &'static str {
    match status.six_ghz() {
        Some(protocol::SixGhz::Unavailable) => "不可用",
        Some(protocol::SixGhz::Available { .. }) => "可用",
        None => "未知（见日志）",
    }
}
fn status_summary(status: &protocol::Status) -> String {
    format!("国家：{}     6 GHz：{}", status.country, six_status(status))
}
fn demo_adapter() -> Adapter {
    Adapter {
        id: "DEMO-ONLY-NOT-A-REAL-INTERFACE".into(),
        name: "Valve USB Adapter（模拟）".into(),
        pnp: "DEMO — 不访问硬件".into(),
        service: "模拟".into(),
        driver_pending: false,
        compatibility: Ok("演示设备；非真实兼容性检查".into()),
    }
}

include!("gpui_main_view.rs");
include!("gpui_diagnostics_view.rs");

#[cfg(test)]
mod state_tests {
    use super::{App, Dashboard, Duration, Event, Instant, MainModal, Page, ServiceSnapshot, demo_adapter};
    use crate::{service, ui_log};
    use crate::ui_log::Filter;
    use std::sync::mpsc;

    #[test]
    fn one_adapter_is_selected_and_queried() {
        let mut app = App::empty(true);
        let (tx, rx) = mpsc::channel();
        app.receiver = Some(rx);
        tx.send(Event::Devices(Ok(vec![demo_adapter()]), Ok(service::State::default()))).unwrap();
        app.poll();
        assert_eq!(app.selected, Some(0));
        assert!(app.receiver.is_some(), "selection should launch exactly one status query");
    }

    #[test]
    fn only_normal_service_completion_refreshes_the_selected_adapter() {
        for paused in [true, false] {
            let mut app = App::empty(true);
            app.adapters.push(demo_adapter());
            app.selected = Some(0);
            let state = service::State { installed: true, enabled: true, ..Default::default() };
            app.auto_state = Some(service::State { running: true, ..state });
            app.apply_snapshot(ServiceSnapshot {
                epoch: app.service_epoch,
                state: Ok(service::State { paused, ..state }),
                logs: Ok((1, None, Default::default())),
            });
            assert_eq!(app.receiver.is_some(), !paused);
            if paused {
                app.selected = None;
                app.select(Some(0));
                assert!(app.receiver.is_none());
            }
        }
    }

    #[test]
    fn successful_service_operation_with_failed_readback_keeps_state_unknown() {
        let mut app = App::empty(true);
        app.auto_state = Some(service::State::default());
        let (tx, rx) = mpsc::channel();
        app.receiver = Some(rx);
        tx.send(Event::AutoApply(Ok("installed".into()), Err("query failed".into()))).unwrap();
        assert!(app.poll());
        assert!(app.auto_state.is_none());
        assert_eq!(app.auto_error.as_deref(), Some("query failed"));
        assert_eq!(app.status_level, ui_log::Level::Warning);
        assert!(app.status.contains("状态读取失败"));
        assert!(!app.status.contains("已关闭"));
    }

    #[test]
    fn background_poll_redraws_for_changes_and_skips_unchanged_service_state() {
        let mut app = App::empty(false);
        app.next_service_refresh = Instant::now() + Duration::from_secs(60);
        let stopped = service::State { installed: true, enabled: true, ..Default::default() };
        let running = service::State { running: true, ..stopped };
        app.auto_state = Some(stopped);
        app.rebuild_logs();
        assert!(!app.poll_background());

        for (state, changed) in [(stopped, false), (running, true), (running, false)] {
            let (tx, rx) = mpsc::channel();
            app.service_receiver = Some(rx);
            tx.send(ServiceSnapshot {
                epoch: app.service_epoch,
                state: Ok(state),
                logs: Ok((1, None, Default::default())),
            }).unwrap();
            assert_eq!(app.poll_background(), changed);
        }

        let (tx, rx) = mpsc::channel();
        app.receiver = Some(rx);
        app.refreshing = true;
        app.logs_dirty = true;
        tx.send(Event::Devices(Ok(vec![]), Ok(running))).unwrap();
        assert!(app.poll_background(), "an empty device refresh updates the UI even with a log redraw pending");
        assert!(app.log.iter().any(|line| line.contains("枚举完成，发现 0 个接收器。")));
        app.rebuild_logs();
        assert!(!app.poll_background());

        let (tx, rx) = mpsc::channel();
        app.service_receiver = Some(rx);
        tx.send(ServiceSnapshot {
            epoch: app.service_epoch,
            state: Ok(running),
            logs: Ok((2, Some(Default::default()), Default::default())),
        }).unwrap();
        assert!(app.poll_background(), "new logs need a redraw even without a state change");
        assert!(app.logs_dirty);
        assert!(!app.poll_background(), "the redraw is already scheduled");
    }

    #[test]
    fn setting_button_requires_a_readable_state_that_needs_a_change() {
        let mut app = App::empty(true);
        app.adapters.push(demo_adapter());
        app.selected = Some(0);
        assert!(!app.can_set_us());

        app.device_status = Some(crate::protocol::Status {
            country: "CN".into(),
            info: "[6G Info]\n6G NOT Support".into(),
        });
        assert!(app.can_set_us());

        app.device_status = Some(crate::protocol::Status {
            country: "US".into(),
            info: "[6G Info]\n6G Support (domain:05), due to REGU_RSN_MANUAL".into(),
        });
        assert!(!app.can_set_us());
    }

    #[test]
    fn canceled_confirmation_does_not_issue_device_operation() {
        let mut app = App::empty(true);
        app.adapters.push(demo_adapter());
        app.selected = Some(0);
        let mut view = Dashboard { data: app, modal: Some(MainModal::SetUs), page: Page::Local, frame: None, adapter_selector: None, close_blocked: false, log_scroll: gpui_kit::ScrollHandle::new() };
        view.modal = None;
        assert!(view.data.receiver.is_none());
        assert!(view.data.device_status.is_none());
    }

    #[test]
    fn watcher_result_refreshes_local_logs_only_when_entering_diagnostics() {
        use crate::diagnostics::{Source, WatcherResult};

        let mut view = Dashboard {
            data: App::empty(true), modal: None, page: Page::Headset, frame: None,
            adapter_selector: None, close_blocked: false, log_scroll: gpui_kit::ScrollHandle::new(),
        };
        view.data.log.push("local program entry");
        view.apply_watcher_diagnosis(Ok(WatcherResult {
            target: "192.0.2.1".into(), checked_at: String::new(), status: "ready".into(), view: Default::default(),
        }));
        assert_eq!(view.page, Page::Diagnostics);
        assert!(view.data.diagnostics.source == Source::Watcher);
        assert!(view.data.diagnostics.refreshing());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !view.data.diagnostics.poll_logs() {
            assert!(Instant::now() < deadline, "local diagnostic refresh timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(view.data.diagnostics.watcher.as_ref().unwrap().status, "ready");
        view.data.diagnostics.source = Source::Program;
        assert!(view.data.diagnostics.view().history.raw.iter().any(|line| line == "local program entry"));

        view.apply_watcher_diagnosis(Err("connection lost".into()));
        assert!(!view.data.diagnostics.refreshing());
        assert!(view.data.diagnostics.source == Source::Watcher);
        view.page = Page::Local;
        view.apply_watcher_diagnosis(Err("late reply".into()));
        assert_eq!(view.page, Page::Local);
        assert!(!view.data.diagnostics.refreshing());
        view.page = Page::Headset;
        view.apply_watcher_diagnosis(Err("offline".into()));
        assert_eq!(view.page, Page::Diagnostics);
        assert!(view.data.diagnostics.refreshing());
        assert_eq!(view.data.diagnostics.watcher_error.as_deref(), Some("offline"));
    }

    #[test]
    fn service_and_error_filters_do_not_hide_retained_logs() {
        let mut app = App::empty(true);
        app.log.push("[2026-09-28T00:00:00Z] normal");
        app.service_log.push("[2026-09-28T00:00:01Z] [ERROR] failed");
        app.filter = Filter::Service;
        app.errors_only = true;
        app.rebuild_logs();
        assert_eq!(app.visible_rows.len(), 1);
        assert_eq!(app.rows[app.visible_rows[0]].source, ui_log::Source::Service);
        assert!(app.log.iter().any(|line| line.contains("normal")));
    }
}
