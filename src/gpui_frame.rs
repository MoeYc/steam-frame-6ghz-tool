use crate::frame::{self, Candidate, Credentials, Network, Outcome, Probe, Scan};
use crate::i18n::{self, t};
use crate::logs::{self, RecentLines};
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

enum Event {
    Probe(Ipv4Addr, String, Result<Probe, String>),
    Log(String),
    Execute(Outcome),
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
    receiver: Option<Receiver<Event>>,
    service_log_export: Option<Receiver<Result<PathBuf, String>>>,
    preview: Option<(Ipv4Addr, String, Probe)>,
    trust_new: bool,
    status: String,
    status_error: bool,
    error_dialog: Option<String>,
    service_export_dialog: Option<String>,
    lines: RecentLines,
    pending_logs: RecentLines,
    log: Option<logs::GuiLog>,
    demo: bool,
    result: Option<frame::SetupResult>,
}
impl Drop for FrameUi {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}
impl FrameUi {
    pub fn new(demo: bool) -> Self {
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
            demo,
            result: None,
        };
        if demo {
            this.status = t(
                "演示模式：不会连接网络或修改头显。",
                "Demo mode: no network connection or headset changes.",
            )
            .into();
        } else {
            this.scan();
        }
        this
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
                self.status = t(
                    "未找到活动的局域网 IPv4 网段，请手动输入 Frame IP。",
                    "No active local IPv4 subnet found. Enter the Frame IP manually.",
                )
                .into()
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
        self.status = if i18n::is_english() {
            format!("Large network. The scan checks up to {limit} addresses, starting near your local IP. You can also enter the Frame IP manually.")
        } else {
            format!("网段较大。扫描从本机 IP 附近开始，最多探测 {limit} 个地址。也可手动输入 Frame IP。")
        };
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
        self.record(format!("[ERROR] {} {error}", t("扫描失败。", "Scan failed.")));
        self.scan_error = Some(error);
    }
    fn cancel_scan(&mut self) {
        self.rescan_pending = false;
        if let Some(scan) = &self.scan {
            scan.cancel.store(true, Ordering::Relaxed);
        }
    }
    fn relocalize_status(&mut self) {
        self.status = if self.demo {
            t("演示模式：不会连接网络或修改头显。", "Demo mode: no network connection or headset changes.").into()
        } else if self.scan.is_some() {
            String::new()
        } else if self.large_scan {
            self.set_large_scan_status();
            return;
        } else if self.preview.is_some() {
            t("请核对并信任主机指纹。", "Verify and trust the host fingerprint.").into()
        } else if self.receiver.is_some() {
            t("正在连接或执行，请稍候…", "Connecting or applying settings…").into()
        } else if let Some(result) = self.result {
            result.message().into()
        } else { String::new() };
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
                    t("扫描已取消，可手动输入 IP。", "Scan cancelled. Enter an IP manually.")
                } else if scan.timed_out.load(Ordering::Relaxed) {
                    t("扫描已达到时间上限，可手动输入 IP。", "Scan time limit reached. Enter an IP manually.")
                } else if scan.truncated {
                    t("扫描已达到地址上限，可手动输入 IP。", "Scan address limit reached. Enter an IP manually.")
                } else {
                    ""
                };
                if let Some(error) = error {
                    self.scan_failed(error);
                } else if self.receiver.is_none() && self.lines.is_empty() {
                    self.status = summary.into();
                }
                self.scan = None;
                if std::mem::take(&mut self.rescan_pending) {
                    self.scan();
                }
            }
        }
        loop {
            match self.receiver.as_ref().map(|rx| rx.try_recv()) {
                Some(Ok(Event::Probe(ip, username, result))) => {
                    self.receiver = None;
                    match result {
                        Ok(probe)
                            if self.ip.trim() == ip.to_string() && self.username.trim() == username =>
                        {
                            self.trust_new = probe.previous.as_deref() == Some(probe.fingerprint.as_str());
                            self.preview = Some((ip, username, probe));
                            self.status_error = false;
                            self.status = t(
                                "请核对并信任主机指纹。",
                                "Verify and trust the host fingerprint.",
                            )
                            .into();
                            if self.trust_new { self.execute(); }
                        }
                        Ok(_) => self.error(
                            t(
                                "连接信息已变化，请重新确认。",
                                "Connection details changed. Please confirm again.",
                            )
                            .into(),
                        ),
                        Err(e) => self.error(e),
                    }
                }
                Some(Ok(Event::Log(line))) => {
                    self.record(line);
                }
                Some(Ok(Event::Execute(outcome))) => {
                    self.receiver = None;
                    self.password.zeroize();
                    self.result = Some(outcome.result);
                    self.status = outcome.result.message().into();
                    self.status_error = outcome.error.is_some();
                    self.error_dialog = Some(match outcome.error {
                        Some(error) => format!("{}\n{error}", self.status),
                        None => self.status.clone(),
                    });
                }
                Some(Err(mpsc::TryRecvError::Disconnected)) => {
                    self.receiver = None;
                    self.error(
                        t(
                            "连接线程意外结束；结果未知，请在头显上检查。",
                            "Connection thread ended unexpectedly. Result unknown; check the headset.",
                        )
                        .into(),
                    );
                }
                _ => break,
            }
            changed = true;
        }
        let exported = self.service_log_export.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(t(
                "日志导出线程意外结束。", "The log export thread ended unexpectedly.",
            ).into())),
            Err(mpsc::TryRecvError::Empty) => None,
        });
        if let Some(result) = exported {
            self.service_log_export = None;
            self.password.zeroize();
            match result {
                Ok(path) => self.service_export_dialog = Some(logs::export_message(&path, true)),
                Err(error) => self.service_export_error(format!("{}: {error}", t(
                    "导出头显服务日志失败", "Could not export headset service log",
                ))),
            }
            changed = true;
        }
        changed
    }
    fn error(&mut self, error: String) {
        self.preview = None;
        self.password.zeroize();
        self.result = Some(frame::SetupResult::Failed);
        self.error_dialog = Some(error.clone());
        self.status = if i18n::is_english() {
            "Headset operation failed. See the diagnostic log below.".into()
        } else {
            error.clone()
        };
        self.status_error = true;
        self.record(format!("[ERROR] {error}"));
    }
    fn probe(&mut self) {
        if self.busy() { return; }
        self.result = None;
        self.error_dialog = None;
        let Ok(ip) = self.ip.trim().parse::<Ipv4Addr>() else {
            self.error(t("请输入有效的 IPv4 地址。", "Enter a valid IPv4 address.").into());
            return;
        };
        if self.username.trim().is_empty() || self.password.is_empty() {
            self.error(
                t(
                    "请填写用户名和 SSH 密码。",
                    "Enter a username and SSH password.",
                )
                .into(),
            );
            return;
        }
        self.status = t(
            "正在读取 SSH 主机密钥；尚未发送密码…",
            "Reading SSH host key; password not sent yet…",
        )
        .into();
        self.status_error = false;
        let username = self.username.trim().to_owned();
        let (tx, rx) = mpsc::channel();
        self.receiver = Some(rx);
        thread::spawn(move || {
            let _ = tx.send(Event::Probe(ip, username, frame::probe(ip)));
        });
    }
    fn execute(&mut self) {
        let Some((ip, username, preview)) = self.preview.take() else {
            return;
        };
        if self.ip.trim() != ip.to_string() || self.username.trim() != username {
            self.error(
                t(
                    "连接信息已变化，请重新确认。",
                    "Connection details changed. Please confirm again.",
                )
                .into(),
            );
            return;
        }
        let credentials = Credentials {
            username,
            password: std::mem::take(&mut self.password),
            sudo_password: String::new(),
        };
        self.status = t(
            "正在通过 SSH 设置并复查…",
            "Applying settings over SSH and verifying…",
        )
        .into();
        self.status_error = false;
        let (tx, rx) = mpsc::sync_channel(256);
        self.receiver = Some(rx);
        thread::spawn(move || {
            let _ = tx.send(Event::Execute(frame::execute(
                ip,
                &preview.fingerprint,
                preview.previous.as_deref(),
                credentials,
                |line| { let _ = tx.send(Event::Log(line)); },
            )));
        });
    }
    fn export_service_log(&mut self, path: PathBuf) {
        if self.busy() { return; }
        let Ok(ip) = self.ip.trim().parse::<Ipv4Addr>() else {
            self.service_export_error(t("请输入有效的 IPv4 地址。", "Enter a valid IPv4 address.").into());
            self.password.zeroize();
            return;
        };
        if self.username.trim().is_empty() || self.password.is_empty() {
            self.service_export_error(t("请填写用户名和 SSH 密码。", "Enter a username and SSH password.").into());
            self.password.zeroize();
            return;
        }
        let credentials = Credentials {
            username: self.username.trim().to_owned(),
            password: std::mem::take(&mut self.password),
            sudo_password: String::new(),
        };
        let (tx, rx) = mpsc::channel();
        self.service_log_export = Some(rx);
        thread::spawn(move || {
            let result = frame::headset_service_log(ip, credentials).and_then(|log| {
                logs::write_export(&path, |output| {
                    output.write_all("\u{feff}".as_bytes())
                        .and_then(|()| output.write_all(log.as_bytes()))
                        .map_err(|error| error.to_string())
                }).map(|()| path)
            });
            let _ = tx.send(result);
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
            log.record(line, true);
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
    use super::{Event, FrameUi, Outcome, mpsc, frame};

    #[test]
    fn demo_never_enters_either_scan_path() {
        let mut ui = FrameUi::new(true);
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
            frame::SetupResult::Partial, frame::SetupResult::Failed] {
            let mut ui = FrameUi::new(true);
            let (tx, rx) = mpsc::channel();
            ui.receiver = Some(rx);
            tx.send(Event::Log("execution details".into())).unwrap();
            let failed = matches!(result, frame::SetupResult::Partial | frame::SetupResult::Failed);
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
        let mut ui = FrameUi::new(true);
        ui.result = Some(frame::SetupResult::Success);
        ui.password = "secret".into();
        let (tx, rx) = mpsc::channel();
        ui.service_log_export = Some(rx);
        tx.send(Err("unavailable".into())).unwrap();
        ui.poll();
        assert_eq!(ui.result, Some(frame::SetupResult::Success));
        assert!(ui.password.is_empty());
        assert!(ui.service_export_dialog.as_ref().unwrap().contains("unavailable"));
        assert!(ui.lines.iter().next_back().unwrap().contains("[ERROR]"));
        assert!(!ui.busy());
    }

    #[test]
    fn first_connection_waits_for_trust_and_blocks_repeat_clicks() {
        let mut ui = FrameUi::new(true);
        ui.ip = "192.0.2.1".into();
        ui.password = "secret".into();
        let (tx, rx) = mpsc::channel();
        ui.receiver = Some(rx);
        tx.send(Event::Probe(ui.ip.parse().unwrap(), "steamos".into(), Ok(frame::Probe {
            fingerprint: "SHA256:test".into(), previous: None,
        }))).unwrap();
        ui.poll();
        assert!(ui.preview.is_some() && ui.busy());
        assert!(!ui.trust_new);
        ui.probe();
        assert!(ui.receiver.is_none());
        assert_eq!(ui.password, "secret");
        ui.error("changed fingerprint".into());
        assert!(ui.password.is_empty() && ui.preview.is_none());
    }

    #[test]
    fn changed_host_key_waits_for_retrust_without_sending_password() {
        let mut ui = FrameUi::new(true);
        ui.ip = "192.0.2.1".into();
        ui.password = "secret".into();
        let (tx, rx) = mpsc::channel();
        ui.receiver = Some(rx);
        tx.send(Event::Probe(ui.ip.parse().unwrap(), "steamos".into(), Ok(frame::Probe {
            fingerprint: "SHA256:new".into(), previous: Some("SHA256:old".into()),
        }))).unwrap();
        ui.poll();
        assert!(ui.preview.is_some() && ui.busy());
        assert!(!ui.trust_new);
        assert_eq!(ui.password, "secret");
        ui.probe();
        assert!(ui.receiver.is_none());
    }

    #[test]
    fn validation_and_partial_failure_show_dialog_and_keep_logs() {
        let mut ui = FrameUi::new(true);
        ui.ip = "invalid".into();
        ui.probe();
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
