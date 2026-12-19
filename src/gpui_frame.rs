use crate::frame::{self, Candidate, Credentials, Network, Outcome, Probe, Scan};
use crate::logs::{self, RecentLines};
use crate::ssh_credentials::{self, Target};
use std::{net::Ipv4Addr, path::PathBuf, sync::atomic::Ordering, sync::mpsc::{self, Receiver}, thread};
use zeroize::Zeroize;
use std::sync::{Mutex, OnceLock};

static FRAME_LOGS: OnceLock<Mutex<RecentLines>> = OnceLock::new();
pub(crate) fn take_shared_logs() -> Vec<String> {
    FRAME_LOGS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
        .drain().collect()
}
fn share_logs(lines: Vec<String>) {
    if lines.is_empty() { return; }
    let mut shared = FRAME_LOGS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    for line in lines {
        shared.push(&line);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameAction { Setup, Uninstall, Diagnose }

enum Event {
    Probe(FrameAction, Ipv4Addr, String, Result<Probe, String>),
    Log(String),
    Execute(Outcome),
    Uninstall(Result<(), frame::CommandError>),
    Diagnose(Result<Box<crate::diagnostics::WatcherResult>, String>),
    PasswordSaved(std::io::Result<()>),
    ServiceLogExport(Result<(PathBuf, bool), String>),
}

fn login_and_save(
    ip: Ipv4Addr, trust: frame::HostTrust<'_>, credentials: &Credentials,
    saved_fingerprint: Option<&str>, report: impl FnOnce(Event),
) -> Result<ssh2::Session, String> {
    let (session, verified_fingerprint) = frame::login(ip, trust, credentials, saved_fingerprint)?;
    if let Some(fingerprint) = verified_fingerprint {
        let target = Target { ip, username: credentials.username.clone() };
        report(Event::PasswordSaved(ssh_credentials::save(&target, &fingerprint, &credentials.password)));
    }
    Ok(session)
}

pub struct FrameUi {
    scan: Option<Scan>,
    rescan_pending: bool,
    networks: Vec<Network>,
    large_scan: bool,
    scan_error: Option<String>,
    candidates: Vec<Candidate>,
    ip: String,
    username: String,
    password: String,
    password_fingerprint: Option<String>,
    restore_password: bool,
    receiver: Option<Receiver<Event>>,
    service_log_export: Option<Receiver<Event>>,
    preview: Option<(FrameAction, Ipv4Addr, String, Probe)>,
    trust_new: bool,
    status: String,
    status_error: bool,
    error_dialog: Option<String>,
    service_export_dialog: Option<String>,
    lines: RecentLines,
    pending_logs: RecentLines,
    log: Option<logs::GuiLog>,
    log_directory: Result<PathBuf, String>,
    demo: bool,
    result: Option<frame::SetupResult>,
    diagnosis: Option<Result<crate::diagnostics::WatcherResult, String>>,
}
impl Drop for FrameUi {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}
impl FrameUi {
    pub fn new(demo: bool, log_directory: Result<PathBuf, String>) -> Self {
        let mut this = Self {
            scan: None,
            rescan_pending: false,
            networks: vec![],
            large_scan: false,
            scan_error: None,
            candidates: vec![],
            ip: String::new(),
            username: "steamos".into(),
            password: String::new(),
            password_fingerprint: None,
            restore_password: false,
            receiver: None,
            service_log_export: None,
            preview: None,
            trust_new: false,
            status: String::new(),
            status_error: false,
            error_dialog: None,
            service_export_dialog: None,
            lines: RecentLines::default(),
            pending_logs: RecentLines::default(),
            log: None,
            log_directory,
            demo,
            result: None,
            diagnosis: None,
        };
        if demo {
            this.status = "演示模式：不会连接网络或修改头显。".into();
        } else {
            this.scan();
        }
        this
    }
    fn clear_password(&mut self) {
        self.password.zeroize();
        self.password_fingerprint = None;
    }
    fn scan(&mut self) {
        if self.demo {
            return;
        }
        if let Some(old) = &self.scan {
            old.cancel.store(true, Ordering::Relaxed);
            self.rescan_pending = true;
            return;
        }
        self.candidates.clear();
        self.large_scan = false;
        self.scan_error = None;
        self.status_error = false;
        match frame::networks() {
            Ok(nets) if nets.is_empty() => {
                self.status = "未找到活动的局域网 IPv4 网段，请手动输入 Steam Frame 的 IP 地址。".into()
            }
            Ok(nets) => {
                let count: u64 = nets.iter().map(|n| n.host_count()).sum();
                self.networks = nets;
                if count > frame::MAX_SCAN_HOSTS as u64 {
                    self.large_scan = true;
                    self.set_large_scan_status();
                } else {
                    self.start_scan();
                }
            }
            Err(error) => self.scan_failed(error),
        }
    }
    fn set_large_scan_status(&mut self) {
        let limit = frame::MAX_SCAN_HOSTS;
        self.status = format!("网段较大。扫描从本机 IP 附近开始，最多探测 {limit} 个地址。也可手动输入 Steam Frame 的 IP 地址。");
    }
    fn start_scan(&mut self) {
        if self.demo || self.scan.is_some() {
            return;
        }
        self.large_scan = false;
        self.scan_error = None;
        self.status_error = false;
        match frame::start_scan(self.networks.clone()) {
            Ok(scan) => {
                self.scan = Some(scan);
                self.status.clear();
            }
            Err(error) => self.scan_failed(error),
        }
    }
    fn scan_failed(&mut self, error: String) {
        self.record(format!("[ERROR] 扫描失败。 {error}"));
        self.scan_error = Some(error);
    }
    fn cancel_scan(&mut self) {
        self.rescan_pending = false;
        if let Some(scan) = &self.scan {
            scan.cancel.store(true, Ordering::Relaxed);
        }
    }
    fn poll(&mut self) -> bool {
        let mut changed = self.scan.is_some();
        if let Some(scan) = &self.scan {
            let done = scan.done.load(Ordering::Acquire);
            while let Ok(item) = scan.results.try_recv() {
                if let Some(old) = self.candidates.iter_mut().find(|old| old.ip == item.ip) {
                    old.ssh_open |= item.ssh_open;
                } else {
                    self.candidates.push(item);
                }
            }
            if done {
                let cancelled = scan.cancel.load(Ordering::Relaxed);
                let error = scan.error.get().filter(|_| !cancelled).cloned();
                let summary = if cancelled {
                    "扫描已取消，可手动输入 IP。"
                } else if scan.timed_out.load(Ordering::Relaxed) {
                    "扫描已达到时间上限，可手动输入 IP。"
                } else if scan.truncated {
                    "扫描已达到地址上限，可手动输入 IP。"
                } else {
                    ""
                };
                if let Some(error) = error {
                    self.scan_failed(error);
                } else {
                    let show_summary = self.receiver.is_none() && self.preview.is_none() && self.lines.is_empty();
                    self.record(format!("头显扫描完成，发现 {} 个候选。{summary}", self.candidates.len()));
                    if show_summary {
                        self.status = summary.into();
                    }
                }
                self.scan = None;
                if std::mem::take(&mut self.rescan_pending) {
                    self.scan();
                }
            }
        }
        loop {
            match self.receiver.as_ref().or(self.service_log_export.as_ref()).map(|rx| rx.try_recv()) {
                Some(Ok(Event::Probe(action, ip, username, result))) => {
                    self.receiver = None;
                    match result {
                        Ok(probe)
                            if self.ip.trim() == ip.to_string() && self.username.trim() == username =>
                        {
                            if self.password_fingerprint.as_ref().is_some_and(|key| key != &probe.fingerprint) {
                                self.connection_error(action, "SSH 主机指纹已更改，请重新输入密码并核对指纹。".into());
                                changed = true;
                                continue;
                            }
                            self.trust_new = probe.previous.as_deref() == Some(probe.fingerprint.as_str());
                            self.preview = Some((action, ip, username, probe));
                            self.status_error = false;
                            self.status = "请核对并信任主机指纹。".into();
                            if self.trust_new && action != FrameAction::Uninstall { self.execute(); }
                        }
                        Ok(_) => self.connection_error(action, "连接信息已变化，请重新确认。".into()),
                        Err(e) => {
                            let error = if action == FrameAction::Diagnose { format!("头显 {ip}：{e}") } else { e };
                            self.connection_error(action, error);
                        }
                    }
                }
                Some(Ok(Event::Log(line))) => {
                    self.record(line);
                }
                Some(Ok(Event::PasswordSaved(result))) => match result {
                    Ok(()) => self.restore_password = true,
                    Err(error) => self.record(format!("[WARN] 无法将 SSH 密码保存到 Windows 凭据管理器：{error}")),
                },
                Some(Ok(Event::Execute(outcome))) => {
                    self.receiver = None;
                    self.clear_password();
                    self.result = Some(outcome.result);
                    self.status = outcome.result.message().into();
                    self.status_error = outcome.error.is_some();
                    self.error_dialog = Some(match outcome.error {
                        Some(error) => format!("{}\n{error}", self.status),
                        None => self.status.clone(),
                    });
                }
                Some(Ok(Event::Uninstall(result))) => {
                    self.receiver = None;
                    self.clear_password();
                    match result {
                        Ok(()) => {
                            self.status = "头显自启服务已卸载，服务文件和独立日志已清理。".into();
                            self.status_error = false;
                            self.record(self.status.clone());
                        }
                        Err(frame::CommandError::Unconfirmed) => {
                            self.error(String::from(frame::CommandError::Unconfirmed));
                            self.result = Some(frame::SetupResult::Unconfirmed);
                        }
                        Err(error) => self.error(format!("卸载未完成。{}", String::from(error))),
                    }
                }
                Some(Ok(Event::Diagnose(result))) => {
                    self.receiver = None;
                    self.finish_diagnosis(result.map(|snapshot| *snapshot));
                }
                Some(Ok(Event::ServiceLogExport(result))) => {
                    self.service_log_export = None;
                    self.clear_password();
                    match result {
                        Ok((path, complete)) => self.service_export_dialog = Some(logs::export_message(&path, complete)),
                        Err(error) => self.service_export_error(format!("导出头显日志失败。{error}")),
                    }
                }
                Some(Err(mpsc::TryRecvError::Disconnected)) => {
                    if self.service_log_export.take().is_some() {
                        self.clear_password();
                        self.service_export_error("日志导出线程意外结束。".into());
                    } else {
                        self.receiver = None;
                        self.error("连接线程意外结束；结果未知，请在头显上检查。".into());
                    }
                }
                _ => break,
            }
            changed = true;
        }
        changed
    }
    fn error(&mut self, error: String) {
        self.preview = None;
        self.clear_password();
        self.result = Some(frame::SetupResult::Failed);
        self.error_dialog = Some(error.clone());
        self.status = error.clone();
        self.status_error = true;
        self.record(format!("[ERROR] {error}"));
    }
    fn connection_error(&mut self, action: FrameAction, error: String) {
        if action == FrameAction::Diagnose {
            self.finish_diagnosis(Err(error));
        } else {
            self.error(error);
        }
    }
    fn finish_diagnosis(&mut self, result: Result<crate::diagnostics::WatcherResult, String>) {
        self.preview = None;
        self.clear_password();
        self.status = "头显自启诊断已返回，详情见「运行诊断」。".into();
        self.status_error = result.is_err();
        let message = match &result {
            Ok(snapshot) => format!("已读取 {} 的 SteamOS 自启诊断。", snapshot.target),
            Err(error) => format!("[ERROR] 读取 SteamOS 自启诊断失败：{error}"),
        };
        self.record(message);
        self.diagnosis = Some(result);
    }
    fn probe(&mut self, action: FrameAction) {
        if self.busy() { return; }
        if action != FrameAction::Diagnose { self.result = None; }
        self.error_dialog = None;
        let Ok(ip) = self.ip.trim().parse::<Ipv4Addr>() else {
            self.connection_error(action, "请输入有效的 IPv4 地址。".into());
            return;
        };
        if self.username.trim().is_empty() || self.password.is_empty() {
            self.connection_error(action, "请填写用户名和 SSH 密码。".into());
            return;
        }
        self.status = "正在读取 SSH 主机密钥；尚未发送密码…".into();
        self.status_error = false;
        let operation = match action {
            FrameAction::Setup => "设置",
            FrameAction::Uninstall => "卸载自启服务",
            FrameAction::Diagnose => "诊断自启服务状态",
        };
        self.record(format!("连接头显 {ip}，操作：{operation}。"));
        let username = self.username.trim().to_owned();
        let (tx, rx) = mpsc::channel();
        self.receiver = Some(rx);
        thread::spawn(move || {
            let _ = tx.send(Event::Probe(action, ip, username, frame::probe(ip)));
        });
    }
    fn execute(&mut self) {
        let Some((action, ip, username, preview)) = self.preview.take() else {
            return;
        };
        if self.ip.trim() != ip.to_string() || self.username.trim() != username {
            self.connection_error(action, "连接信息已变化，请重新确认。".into());
            return;
        }
        let credentials = Credentials {
            username,
            password: std::mem::take(&mut self.password),
            sudo_password: String::new(),
        };
        let saved_fingerprint = self.password_fingerprint.take();
        self.status = match action {
            FrameAction::Setup => "正在通过 SSH 设置并复查…",
            FrameAction::Uninstall => "正在卸载头显自启服务…",
            FrameAction::Diagnose => "正在读取头显自启状态和日志…",
        }.into();
        self.status_error = false;
        let (tx, rx) = mpsc::sync_channel(256);
        self.receiver = Some(rx);
        let log_directory = self.log_directory.clone();
        thread::spawn(move || {
            let trust = frame::HostTrust::Confirmed {
                expected: &preview.fingerprint, previous: preview.previous.as_deref(),
            };
            let session = login_and_save(ip, trust, &credentials, saved_fingerprint.as_deref(), |event| {
                let _ = tx.send(event);
            });
            let result = match action {
                FrameAction::Setup => Event::Execute(frame::execute(session, &credentials,
                    |line| { let _ = tx.send(Event::Log(line)); })),
                FrameAction::Uninstall => Event::Uninstall(session.map_err(frame::CommandError::Failed)
                    .and_then(|session| frame::uninstall(&session, &credentials))),
                FrameAction::Diagnose => Event::Diagnose(session.map(|session| {
                        let snapshot = frame::diagnose_watcher(&session, &credentials);
                        Box::new(crate::diagnostics::WatcherResult::collect(ip.to_string(), snapshot, log_directory))
                    }).map_err(|error| format!("头显 {ip}：{error}"))),
            };
            let _ = tx.send(result);
        });
    }
    fn export_service_log(&mut self, path: PathBuf) {
        if self.busy() { return; }
        let Ok(ip) = self.ip.trim().parse::<Ipv4Addr>() else {
            self.service_export_error("请输入有效的 IPv4 地址。".into());
            self.clear_password();
            return;
        };
        if self.username.trim().is_empty() || self.password.is_empty() {
            self.service_export_error("请填写用户名和 SSH 密码。".into());
            self.clear_password();
            return;
        }
        let credentials = Credentials {
            username: self.username.trim().to_owned(),
            password: std::mem::take(&mut self.password),
            sudo_password: String::new(),
        };
        let saved_fingerprint = self.password_fingerprint.take();
        let (tx, rx) = mpsc::channel();
        self.service_log_export = Some(rx);
        thread::spawn(move || {
            let result = login_and_save(
                ip, frame::HostTrust::PreviouslyTrusted, &credentials, saved_fingerprint.as_deref(),
                |event| { let _ = tx.send(event); },
            ).and_then(|session| {
                let snapshot = frame::diagnose_watcher(&session, &credentials);
                crate::diagnostics::export_watcher_snapshot(&path, &ip.to_string(), &snapshot)
                    .map(|complete| (path, complete))
            });
            let _ = tx.send(Event::ServiceLogExport(result));
        });
    }
    fn service_export_error(&mut self, error: String) {
        self.record(format!("[ERROR] {error}"));
        self.service_export_dialog = Some(error);
    }
    fn record(&mut self, line: String) {
        self.lines.push(&line);
        self.pending_logs.push(&line);
        if let Some(log) = &self.log {
            let entry = format!("[{}] {line}", crate::backend::timestamp());
            log.record(entry, logs::GuiSource::Headset);
        }
    }
    pub fn take_log(&mut self) -> Vec<String> {
        self.pending_logs.drain().collect()
    }
    pub fn busy(&self) -> bool {
        self.receiver.is_some() || self.preview.is_some() || self.service_log_export.is_some()
    }
}

#[cfg(test)]
mod error_tests {
    use super::{Event, FrameAction, FrameUi, Outcome, mpsc, frame};

    fn demo_ui() -> FrameUi {
        FrameUi::new(true, Err("测试模式".into()))
    }

    #[test]
    fn demo_never_enters_either_scan_path() {
        let mut ui = demo_ui();
        let status = ui.status.clone();
        ui.large_scan = true;
        ui.scan();
        ui.start_scan();
        assert_eq!(ui.status, status);
        assert!(ui.large_scan);
        assert!(ui.scan.is_none());
        assert!(!ui.rescan_pending);
    }

    #[test]
    fn every_final_result_opens_a_dialog_and_retains_logs() {
        for result in [frame::SetupResult::AlreadySet, frame::SetupResult::Success, frame::SetupResult::NeedsRestart,
            frame::SetupResult::Partial, frame::SetupResult::Unconfirmed, frame::SetupResult::Failed] {
            let mut ui = demo_ui();
            let (tx, rx) = mpsc::channel();
            ui.receiver = Some(rx);
            tx.send(Event::Log("execution details".into())).unwrap();
            let failed = matches!(result, frame::SetupResult::Partial | frame::SetupResult::Unconfirmed | frame::SetupResult::Failed);
            tx.send(Event::Execute(Outcome {
                result, error: failed.then(|| "failure details".into()),
            })).unwrap();
            assert!(ui.poll());
            assert!(ui.error_dialog.as_ref().unwrap().contains(result.message()));
            assert_eq!(ui.status_error, failed);
            assert!(ui.lines.iter().any(|line| line == "execution details"));
            assert!(!ui.busy());
            ui.error_dialog = None;
            assert!(!ui.poll());
            assert!(ui.error_dialog.is_none());
        }
    }

    #[test]
    fn service_log_export_failure_does_not_replace_setup_result() {
        let mut ui = demo_ui();
        ui.result = Some(frame::SetupResult::Success);
        ui.password = "secret".into();
        let (tx, rx) = mpsc::channel();
        ui.service_log_export = Some(rx);
        tx.send(Event::ServiceLogExport(Err("unavailable".into()))).unwrap();
        ui.poll();
        assert_eq!(ui.result, Some(frame::SetupResult::Success));
        assert!(ui.password.is_empty());
        assert!(ui.service_export_dialog.as_ref().unwrap().contains("unavailable"));
        assert!(ui.lines.iter().next_back().unwrap().contains("[ERROR]"));
        assert!(!ui.busy());
    }

    #[test]
    fn first_connection_waits_for_trust_and_blocks_repeat_clicks() {
        let mut ui = demo_ui();
        ui.ip = "192.0.2.1".into();
        ui.password = "secret".into();
        let (tx, rx) = mpsc::channel();
        ui.receiver = Some(rx);
        tx.send(Event::Probe(FrameAction::Setup, ui.ip.parse().unwrap(), "steamos".into(), Ok(frame::Probe {
            fingerprint: "SHA256:test".into(), previous: None,
        }))).unwrap();
        ui.poll();
        assert!(ui.preview.is_some() && ui.busy());
        assert!(!ui.trust_new);
        ui.probe(FrameAction::Setup);
        assert!(ui.receiver.is_none());
        assert_eq!(ui.password, "secret");
        ui.error("changed fingerprint".into());
        assert!(ui.password.is_empty() && ui.preview.is_none());
    }

    #[test]
    fn changed_host_key_waits_for_retrust_without_sending_password() {
        let mut ui = demo_ui();
        ui.ip = "192.0.2.1".into();
        ui.password = "secret".into();
        let (tx, rx) = mpsc::channel();
        ui.receiver = Some(rx);
        tx.send(Event::Probe(FrameAction::Setup, ui.ip.parse().unwrap(), "steamos".into(), Ok(frame::Probe {
            fingerprint: "SHA256:new".into(), previous: Some("SHA256:old".into()),
        }))).unwrap();
        ui.poll();
        assert!(ui.preview.is_some() && ui.busy());
        assert!(!ui.trust_new);
        assert_eq!(ui.password, "secret");
        ui.probe(FrameAction::Setup);
        assert!(ui.receiver.is_none());
    }

    #[test]
    fn autofilled_password_is_discarded_when_host_key_changes() {
        let mut ui = demo_ui();
        ui.ip = "192.0.2.1".into();
        ui.password = "saved-secret".into();
        ui.password_fingerprint = Some("SHA256:old".into());
        let (tx, rx) = mpsc::channel();
        ui.receiver = Some(rx);
        tx.send(Event::Probe(FrameAction::Setup, ui.ip.parse().unwrap(), "steamos".into(), Ok(frame::Probe {
            fingerprint: "SHA256:new".into(),
            previous: Some("SHA256:old".into()),
        }))).unwrap();
        ui.poll();
        assert!(!ui.busy());
        assert!(ui.password.is_empty() && ui.password_fingerprint.is_none());
        assert!(ui.error_dialog.as_deref().unwrap().contains("重新输入密码"));
    }

    #[test]
    fn uninstall_waits_for_confirmation_even_with_a_trusted_host() {
        let mut ui = demo_ui();
        ui.ip = "192.0.2.1".into();
        ui.password = "secret".into();
        let (tx, rx) = mpsc::channel();
        ui.receiver = Some(rx);
        tx.send(Event::Probe(FrameAction::Uninstall, ui.ip.parse().unwrap(), "steamos".into(), Ok(frame::Probe {
            fingerprint: "SHA256:test".into(),
            previous: Some("SHA256:test".into()),
        }))).unwrap();
        ui.poll();
        assert!(matches!(ui.preview, Some((FrameAction::Uninstall, ..))));
        assert!(ui.trust_new && ui.busy());
        assert!(ui.receiver.is_none());
        assert_eq!(ui.password, "secret");
    }

    #[test]
    fn validation_and_partial_failure_show_dialog_and_keep_logs() {
        let mut ui = demo_ui();
        ui.ip = "invalid".into();
        ui.probe(FrameAction::Setup);
        let validation = ui.error_dialog.take().expect("validation dialog");
        assert!(ui.lines.iter().next_back().unwrap().contains(&validation));
        assert!(ui.take_log().last().unwrap().contains(&validation));

        let (tx, rx) = mpsc::channel();
        ui.receiver = Some(rx);
        tx.send(Event::Log("Runtime setting applied".into())).unwrap();
        tx.send(Event::Log("[ERROR] Config write failed".into())).unwrap();
        tx.send(Event::Execute(Outcome {
            result: frame::SetupResult::Partial,
            error: Some("Config write failed".into()),
        })).unwrap();
        ui.poll();
        assert!(ui.error_dialog.is_some());
        assert!(ui.status_error);
        assert!(ui.lines.iter().any(|line| line == "Runtime setting applied"));
        assert!(ui.take_log().iter().any(|line| line == "[ERROR] Config write failed"));
    }
}

include!("gpui_frame_view.rs");
