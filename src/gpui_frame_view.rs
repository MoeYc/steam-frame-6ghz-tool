use gpui_kit::{prelude::*, *};
use std::io::Write;
use gpui_kit::component::{Disableable, Icon, Sizable, button::{Button, ButtonVariants}, checkbox::Checkbox, input::{Input, InputEvent, InputState}, scroll::ScrollableElement};

const INK: u32 = 0x1f3445;
const MUTED: u32 = 0x526c7c;
const BORDER: u32 = 0x718c9b;
const ERROR: u32 = 0xb42318;

pub(crate) struct FrameView {
    workflow: FrameUi,
    ip: Entity<InputState>,
    username: Entity<InputState>,
    password: Entity<InputState>,
    password_fingerprint: Option<String>,
    password_load: Option<Task<()>>,
    visible: bool,
    result_scroll: ScrollHandle,
    export_receiver: Option<Receiver<logs::ExportResult>>,
    service_export_receiver: Option<Receiver<Result<Option<std::path::PathBuf>, String>>>,
}

impl FrameView {
    pub(crate) fn new(
        demo: bool, log: Option<logs::GuiLog>, log_directory: Result<PathBuf, String>,
        window: &mut Window, cx: &mut Context<Self>,
    ) -> Self {
        cx.spawn_in(window, async move |this, cx| loop {
            let Ok(interval) = cx.update(|window, cx| this.update(cx, |view, cx| {
                let workflow_changed = view.workflow.poll();
                let export_finished = view.poll_exports();
                if !view.workflow.busy() && std::mem::take(&mut view.workflow.restore_password) {
                    view.restore_target_password(window, cx);
                }
                let lines = view.workflow.take_log();
                let logs_changed = !lines.is_empty();
                share_logs(lines);
                if workflow_changed || export_finished || logs_changed {
                    cx.notify();
                }
                if view.workflow.scan.is_some() { std::time::Duration::from_millis(16) }
                else { std::time::Duration::from_millis(180) }
            })) else { break };
            let Ok(interval) = interval else { break };
            cx.background_executor().timer(interval).await;
        }).detach();
        let mut workflow = FrameUi::new(demo, log_directory);
        workflow.log = log;
        let mut view = Self {
            workflow,
            ip: cx.new(|cx| InputState::new(window, cx)),
            username: cx.new(|cx| InputState::new(window, cx).default_value("steamos")),
            password: cx.new(|cx| InputState::new(window, cx).masked(true)),
            password_fingerprint: None,
            password_load: None,
            visible: true,
            result_scroll: ScrollHandle::new(),
            export_receiver: None,
            service_export_receiver: None,
        };
        for field in [&view.ip, &view.username] {
            cx.subscribe_in(field, window, |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.target_changed(window, cx);
                }
            }).detach();
        }
        cx.subscribe_in(&view.password, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.password_load.take();
                if this.password_is_empty(cx) {
                    this.password_fingerprint = None;
                }
            }
        }).detach();
        view.load_password(None, window, cx);
        view
    }
    fn target(&self, cx: &App) -> Option<Target> {
        Target::from_fields(self.ip.read(cx).value().as_str(), self.username.read(cx).value().as_str())
    }
    fn password_is_empty(&self, cx: &App) -> bool {
        self.password.read(cx).text().len() == 0
    }
    fn restore_target_password(&mut self, window: &Window, cx: &mut Context<Self>) {
        if let Some(target) = self.target(cx) {
            self.load_password(Some(target), window, cx);
        }
    }
    fn load_password(&mut self, target: Option<Target>, window: &Window, cx: &mut Context<Self>) {
        if !self.visible || self.workflow.demo || self.workflow.busy()
            || self.service_export_receiver.is_some() || !self.password_is_empty(cx)
        {
            return;
        }
        let last_target = target.is_none();
        self.password_load = Some(cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_executor().spawn(async move { frame::load_ssh_password(target) }).await;
            let _ = cx.update(|window, cx| this.update(cx, |view, cx| match result {
                Ok(Some(saved)) if view.password_is_empty(cx)
                    && (last_target || view.target(cx).as_ref() == Some(&saved.target)) =>
                {
                    if last_target {
                        view.ip.update(cx, |field, cx| field.set_value(saved.target.ip.to_string(), window, cx));
                        view.username.update(cx, |field, cx| field.set_value(saved.target.username, window, cx));
                    }
                    view.password.update(cx, |field, cx| field.set_value(saved.password.as_str(), window, cx));
                    view.password_fingerprint = Some(saved.fingerprint);
                }
                Err(error) => view.workflow.record(format!("[WARN] 无法从 Windows 凭据管理器读取 SSH 密码：{error}")),
                _ => {}
            }));
        }));
    }
    fn target_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.password_load.take();
        if self.password_fingerprint.is_some() {
            self.clear_password_input(window, cx);
        }
        self.restore_target_password(window, cx);
    }
    fn sync_fields(&mut self, cx: &App) {
        self.workflow.ip = self.ip.read(cx).value().to_string();
        self.workflow.username = self.username.read(cx).value().to_string();
        self.workflow.password = self.password.read(cx).unmask_value().to_string();
        self.workflow.password_fingerprint = self.password_fingerprint.take();
    }
    fn clear_password_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.password_load.take();
        self.password_fingerprint = None;
        self.password.update(cx, |field, cx| field.set_value("", window, cx));
    }
    fn choose_ip(&mut self, ip: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.workflow.busy() { return; }
        self.ip.update(cx, |field, cx| field.set_value(ip, window, cx));
        self.target_changed(window, cx);
        cx.notify();
    }
    fn run_probe(&mut self, action: FrameAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.workflow.busy() || self.workflow.demo || self.service_export_receiver.is_some() { return; }
        self.sync_fields(cx);
        self.clear_password_input(window, cx);
        self.workflow.probe(action);
        cx.notify();
    }
    fn run_execute(&mut self, cx: &mut Context<Self>) {
        if !self.workflow.trust_new { return; }
        self.workflow.execute();
        cx.notify();
    }
    pub(crate) fn operation_pending(&self) -> bool {
        self.workflow.receiver.is_some()
    }

    pub(crate) fn take_diagnosis(&mut self) -> Option<Result<crate::diagnostics::WatcherResult, String>> {
        self.workflow.diagnosis.take()
    }

    pub(crate) fn diagnosis_ready(&self) -> bool {
        self.workflow.diagnosis.is_some()
    }

    pub(crate) fn setup_result(&self) -> Option<frame::SetupResult> {
        self.workflow.result
    }

    pub(crate) fn export_pending(&self) -> bool {
        self.export_receiver.is_some()
            || self.service_export_receiver.is_some()
            || self.workflow.service_log_export.is_some()
    }

    pub(crate) fn show(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.visible {
            self.visible = true;
            self.restore_target_password(window, cx);
        }
    }
    pub(crate) fn hide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.visible = false;
        self.cancel_preview(window, cx);
    }
    fn cancel_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A pending handshake may finish after leaving the page; discard its reply.
        if !self.workflow.password.is_empty() { self.workflow.receiver = None; }
        self.workflow.preview = None;
        self.workflow.clear_password();
        if !self.workflow.busy() { self.workflow.status.clear(); }
        self.clear_password_input(window, cx);
        self.restore_target_password(window, cx);
        cx.notify();
    }
    fn export_log(&mut self) {
        if self.export_receiver.is_some() { return; }
        let log = self.workflow.log.clone();
        let preview = self.workflow.lines.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.export_receiver = Some(rx);
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(|| {
                if let Some(path) = rfd::FileDialog::new().add_filter("日志", &["txt"])
                    .set_file_name("steam-frame-headset-log.txt").save_file() {
                    let complete = logs::write_export(&path, |output| {
                        output.write_all("\u{feff}".as_bytes()).map_err(|e| e.to_string())?;
                        logs::GuiLog::export(log.as_ref(), true, &preview, output)
                    })?;
                    Ok(Some((path, complete)))
                } else { Ok(None) }
            }).unwrap_or_else(|_| Err("保存对话框意外终止".into()));
            let _ = tx.send(result);
        });
    }
    fn export_service_log(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workflow.busy() || self.workflow.demo || self.service_export_receiver.is_some() { return; }
        self.sync_fields(cx);
        self.clear_password_input(window, cx);
        let (tx, rx) = std::sync::mpsc::channel();
        self.service_export_receiver = Some(rx);
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(|| Ok(rfd::FileDialog::new()
                .add_filter("日志", &["txt"])
                .set_file_name("steam-frame-headset-logs.txt").save_file()))
                .unwrap_or_else(|_| Err("保存对话框意外终止".into()));
            let _ = tx.send(result);
        });
    }
    fn poll_exports(&mut self) -> bool {
        let mut finished = false;
        let export = self.export_receiver.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err("保存对话框线程意外结束".into())),
        });
        if let Some(result) = export {
            finished = true;
            self.export_receiver = None;
            match result {
                Ok(Some((path, complete))) => {
                    self.workflow.service_export_dialog = Some(logs::export_message(&path, complete));
                }
                Ok(None) => {}
                Err(error) => self.workflow.service_export_error(format!("日志导出失败。 {error}")),
            }
        }
        let service_export = self.service_export_receiver.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err("保存对话框线程意外结束".into())),
        });
        if let Some(result) = service_export {
            finished = true;
            self.service_export_receiver = None;
            match result {
                Ok(Some(path)) => {
                    if self.workflow.busy() {
                        self.workflow.clear_password();
                        self.workflow.service_export_error("当前操作尚未完成，请稍后重试导出。".into());
                    } else {
                        self.workflow.export_service_log(path);
                    }
                }
                Ok(None) => {
                    self.workflow.clear_password();
                    self.workflow.restore_password = true;
                }
                Err(error) => {
                    self.workflow.clear_password();
                    self.workflow.restore_password = true;
                    self.workflow.service_export_error(format!("日志导出失败。 {error}"));
                }
            }
        }
        finished
    }
    fn card() -> Div {
        div().w_full().rounded_lg().border_1().border_color(rgb(BORDER)).bg(rgb(0xffffff))
            .p_4().flex().flex_col().gap_3()
    }
    fn input(id: &'static str, state: &Entity<InputState>, disabled: bool, cx: &App) -> Div {
        let focus = state.focus_handle(cx);
        div().w_full()
            .on_mouse_down_out(move |_, window, cx| {
                if focus.is_focused(window) {
                    window.blur(cx);
                }
            })
            .child(Input::new(state).id(id).w_full().disabled(disabled))
    }

    fn label(text: impl Into<SharedString>) -> Div { div().text_color(rgb(INK)).child(text.into()) }
    fn muted(text: impl Into<SharedString>) -> Div { div().text_color(rgb(MUTED)).text_sm().child(text.into()) }
    fn action_row(label: &'static str) -> Div {
        div().flex().items_center().justify_between().gap_3()
            .child(Self::label(label))
    }

}

impl Render for FrameView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.workflow.busy() || self.service_export_receiver.is_some();
        let scan_running = self.workflow.scan.is_some();
        let scan_progress = self.workflow.scan.as_ref().map(|s| format!("{}/{}", s.progress.load(Ordering::Relaxed), s.total)).unwrap_or_default();
        let mut candidates = div().flex().flex_col().gap_1();
        for candidate in &self.workflow.candidates {
            let ip = candidate.ip.to_string();
            let label = format!("Steam Frame · {} · {}", ip, if candidate.ssh_open { "SSH 可连接" } else { "SSH 未连接" });
            candidates = candidates.child(Button::new(format!("candidate-{ip}")).label(label).h(px(32.)).disabled(busy)
                .on_click(cx.listener(move |this, _, window, cx| this.choose_ip(ip.clone(), window, cx))));
        }
        if let Some(error) = &self.workflow.scan_error {
            candidates = candidates.child(Self::label(format!("扫描失败。可在下方填写头显的局域网IP地址。\n{error}")).text_color(rgb(ERROR)));
        } else if self.workflow.candidates.is_empty() {
            candidates = candidates.child(Self::muted("未发现Steam Frame。可在下方填写头显的局域网IP地址。"));
        }
        let workflow_status = self.workflow.status.clone();
        let preview = self.workflow.preview.as_ref().map(|(action, ip, user, probe)|
            (*action, ip.to_string(), user.clone(), probe.fingerprint.clone(), probe.previous.clone()));
        let refresh_angle = if scan_running {
            (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default().as_millis() % 840) as f32 * std::f32::consts::TAU / 840.0
        } else { 0.0 };
        let scan_header = div().flex().items_center().justify_between()
            .child(div().flex().items_center().gap_2()
                .child(Self::label("连接Steam Frame").text_lg())
                .when(scan_running, |row| row
                    .child(Self::muted(format!("扫描中 {scan_progress}")))
                    .child(Button::new("cancel-scan").label("取消").outline().small()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.workflow.cancel_scan();
                            cx.notify();
                        }))))
                .when(self.workflow.large_scan && !self.workflow.demo, |row| row
                    .child(Button::new("large-scan").label("继续扫描").outline().small()
                        .on_click(cx.listener(|this, _, _, cx| { this.workflow.start_scan(); cx.notify(); })))))
            .child(Button::new("scan").disabled(busy || self.workflow.demo).icon(Icon::default().data(include_bytes!("../assets/refresh.svg")).rotate(radians(refresh_angle))).outline()
                .accessibility_label("重新扫描")
                .tooltip("重新扫描")
                .on_click(cx.listener(|this, _, _, cx| { this.workflow.scan(); cx.notify(); })));
        let body = div().size_full().text_color(rgb(INK)).flex().flex_col().items_center().p_4().gap_3()
            .overflow_y_scrollbar().id("frame-content")
            .child(Self::card().max_w(px(760.)).flex_shrink_0().gap_1()
                .child(scan_header)
                .child(div().h_auto().max_h(px(110.)).flex_shrink_0().w_full().rounded_md().border_1().border_color(rgb(0xd8e4ea))
                    .bg(rgb(0xf7fafc)).p_2().overflow_y_scrollbar().child(candidates)))
            .child(Self::card().max_w(px(760.)).flex_shrink_0().gap_1()
                .child(Self::label("Steam Frame IP 地址"))
                .child(Self::input("frame-ip", &self.ip, busy, cx))
                .child(div().flex().gap_3()
                    .child(div().flex_1().min_w(px(0.)).flex().flex_col().gap_1().child(Self::label("用户名")).child(Self::input("username", &self.username, busy, cx)))
                    .child(div().flex_1().min_w(px(0.)).flex().flex_col().gap_1().child(Self::label("SSH 密码")).child(Self::input("ssh-password", &self.password, busy, cx))))
                .child(div().mt_2().flex().flex_col().gap_2()
                    .child(Self::action_row("日志")
                        .child(Button::new("export-service-log").label("导出头显日志")
                            .outline().small().disabled(busy || self.workflow.demo)
                            .on_click(cx.listener(|this, _, window, cx| this.export_service_log(window, cx)))))
                    .child(Self::action_row("自启服务")
                        .child(div().flex().gap_2()
                            .child(Button::new("uninstall-headset-service").label("卸载头显自启服务")
                                .danger().outline().small().disabled(busy || self.workflow.demo)
                                .on_click(cx.listener(|this, _, window, cx| this.run_probe(FrameAction::Uninstall, window, cx))))
                            .child(Button::new("diagnose-watcher").label("诊断自启服务状态")
                                .outline().small().disabled(busy || self.workflow.demo)
                                .on_click(cx.listener(|this, _, window, cx| this.run_probe(FrameAction::Diagnose, window, cx))))))
                    .child(Self::action_row("一键设置")
                        .child(Button::new("probe").label("一键设置头显地区")
                            .primary().small().disabled(busy || self.workflow.demo)
                            .on_click(cx.listener(|this, _, window, cx| this.run_probe(FrameAction::Setup, window, cx)))))));
        let lines = crate::gpui_log::text("headset-log-text", self.workflow.lines.iter()
            .map(|line| (line.as_str(), crate::diagnostics::severity(line))));
        let body = body.child(Self::card().max_w(px(760.)).min_h(px(210.)).flex_1()
            .child(div().flex().items_center().justify_between()
                .child(Self::label("执行日志").text_lg())
                .child(Button::new("export-headset-log").label("导出日志").outline().small().disabled(self.export_receiver.is_some())
                    .on_click(cx.listener(|this, _, _, cx| { this.export_log(); cx.notify(); }))))
            .when(!self.workflow.status_error && !workflow_status.is_empty(), |card| card.child(Self::muted(workflow_status)))
            .child(crate::gpui_log::pane("frame-results", &self.result_scroll, lines)));
        let mut page = div().size_full().relative().bg(rgb(0xf7fafc)).child(body);
        if let Some((action, ip, user, fingerprint, previous)) = preview {
            let uninstall = action == FrameAction::Uninstall;
            let changed = previous.as_ref().is_some_and(|old| old != &fingerprint);
            let needs_trust = previous.is_none() || changed;
            let confirmation = Self::card().max_w(px(670.)).p_6().gap_5()
                .child(Self::label(if uninstall { "卸载头显自启服务？" }
                    else if changed { "SSH 主机指纹已更改" } else { "信任此头显？" }).text_xl())
                .child(Self::label(format!("目标: {user}@{ip}")))
                .when(changed, |card| card.child(Self::muted(format!("原指纹: {}", previous.as_deref().unwrap_or_default()))))
                .child(Self::label(format!("当前指纹: {fingerprint}")))
                .when(needs_trust, |card| card.child(Checkbox::new("trust-fingerprint")
                    .label(if changed { "我已通过可信渠道核对新指纹，确认重新信任此头显" } else { "首次连接：我已核对并信任此指纹" })
                    .checked(self.workflow.trust_new)
                    .on_change(cx.listener(|this, value, _, cx| { this.workflow.trust_new = *value; cx.notify(); }))))
                .when(changed, |card| card.child(Self::muted("SSH 主机指纹已更改。请核对指纹和目标设备。")))
                .child(Self::muted(if uninstall {
                    "将停止自启服务，清理新旧脚本、备份、限频状态和独立日志。US 区域设置会保留，系统 journal 由 SteamOS 管理。"
                } else if action == FrameAction::Diagnose {
                    "请通过可信渠道核对指纹。继续后将读取当前状态和自启脚本日志。"
                } else {
                    "请通过可信渠道核对指纹。继续后将设置 US 并安装自动维护服务。"
                }))
                .child(div().flex().justify_end().gap_2()
                    .child(Button::new("cancel-preview").label("取消")
                        .on_click(cx.listener(|this, _, window, cx| this.cancel_preview(window, cx))))
                    .child(Button::new("execute").label(if uninstall { "确认卸载" }
                        else if changed { "重新信任并继续" } else { "信任并继续" }).primary()
                        .disabled(!self.workflow.trust_new)
                        .on_click(cx.listener(|this, _, _, cx| this.run_execute(cx)))));
            page = page.child(div().absolute().inset_0().occlude().bg(rgba(0x1f3445b0)).px_4().flex().items_center().justify_center().child(confirmation));
        }
        if let Some(error) = self.workflow.error_dialog.clone() {
            let (title, color) = match self.workflow.result {
                Some(frame::SetupResult::AlreadySet) => ("已经是 US", INK),
                Some(frame::SetupResult::Success) => ("设置成功", INK),
                Some(frame::SetupResult::NeedsRestart) => ("请重启头显测试", 0x8a4b08),
                Some(frame::SetupResult::Partial) => ("设置部分完成", ERROR),
                Some(frame::SetupResult::Unconfirmed) => ("操作结果待确认", 0x8a4b08),
                _ => ("操作未完成", ERROR),
            };
            page = page.child(div().absolute().inset_0().occlude().bg(rgba(0x1f3445b0)).flex().items_center().justify_center()
                .child(Self::card().w(px(520.)).p_6().gap_5()
                    .child(Self::label(title).text_xl().text_color(rgb(color)))
                    .child(Self::label(error).h_auto().max_h(px(180.)).pr_3().overflow_y_scrollbar())
                    .child(div().flex().justify_end().child(Button::new("dismiss-frame-error").label("知道了").primary()
                        .on_click(cx.listener(|this, _, _, cx| { this.workflow.error_dialog = None; cx.notify(); }))))));
        }
        if let Some(message) = self.workflow.service_export_dialog.clone() {
            page = page.child(div().absolute().inset_0().occlude().bg(rgba(0x1f3445b0)).flex().items_center().justify_center()
                .child(Self::card().w(px(520.)).p_6().gap_5()
                    .child(Self::label("日志导出").text_xl())
                    .child(Self::label(message).h_auto().max_h(px(180.)).pr_3().overflow_y_scrollbar())
                    .child(div().flex().justify_end().child(Button::new("dismiss-service-export").label("知道了").primary()
                        .on_click(cx.listener(|this, _, _, cx| { this.workflow.service_export_dialog = None; cx.notify(); }))))));
        }
        page
    }
}

#[cfg(test)]
mod interaction_tests {
    use super::FrameView;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{
        AppContext, Focusable, Modifiers, MouseButton, PlatformInput, ScrollDelta,
        ScrollWheelEvent, TestAppContext, VisualTestContext, point, px, size,
    };

    #[gpui_kit::test]
    fn headset_content_fits_at_default_height_and_scrolls_in_a_short_window(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        for (height, should_scroll) in [(734., false), (374., true)] {
            let handle = cx.open_window(size(px(720.), px(height)), |window, cx| {
                let mut view = FrameView::new(true, None, Err("测试模式".into()), window, cx);
                view.workflow.candidates = (1..=4).map(|host| crate::frame::Candidate {
                    ip: std::net::Ipv4Addr::new(192, 0, 2, host),
                    ssh_open: true,
                }).collect();
                view
            });
            let view = handle.root(cx).unwrap();
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                let before = window.find("frame-ip").bounds().top();
                if !should_scroll {
                    let log_bounds = view.read(cx).result_scroll.bounds();
                    assert!(log_bounds.bottom() <= px(height));
                    assert!(log_bounds.size.height > px(100.));
                }
                window.dispatch_event(PlatformInput::ScrollWheel(ScrollWheelEvent {
                    position: point(px(8.), px(100.)),
                    delta: ScrollDelta::Pixels(point(px(0.), px(-2000.))),
                    ..Default::default()
                }), cx);
                window.render_frame(cx);
                let after = window.find("frame-ip").bounds().top();
                if should_scroll {
                    assert!(after < before);
                    assert!(window.find("export-headset-log").visible());
                } else {
                    assert_eq!(after, before);
                }
            }).unwrap();
        }
    }

    #[gpui_kit::test]
    fn clicking_outside_inputs_blurs_without_discarding_text(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(860.), px(760.)), |window, cx| {
            FrameView::new(true, None, Err("测试模式".into()), window, cx)
        });
        let view = handle.root(cx).unwrap();
        let mut cx = VisualTestContext::from_window(handle.into(), cx);
        cx.update(|window, cx| {
            let ip = view.read(cx).ip.clone();
            let username = view.read(cx).username.clone();
            window.click("frame-ip", cx);
            window.input("192.0.2.1", cx);
            assert!(ip.focus_handle(cx).is_focused(window));

            window.click("username", cx);
            assert!(!ip.focus_handle(cx).is_focused(window));
            assert!(username.focus_handle(cx).is_focused(window));
        });

        let outside = point(px(10.), px(200.));
        cx.simulate_mouse_down(outside, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(outside, MouseButton::Left, Modifiers::default());
        cx.update(|window, cx| {
            let view = view.read(cx);
            assert!(!view.username.focus_handle(cx).is_focused(window));
            assert_eq!(view.ip.read(cx).value().as_str(), "192.0.2.1");
        });
    }

    #[gpui_kit::test]
    fn cancel_clears_masked_ssh_input(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(860.), px(760.)), |window, cx| {
            FrameView::new(true, None, Err("测试模式".into()), window, cx)
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("ip-help").is_none());
            assert!(window.try_find("ssh-help").is_none());
            window.click("ssh-password", cx);
            window.input("private-ssh", cx);
        }).unwrap();
        handle.update(cx, |view, window, cx| {
            view.sync_fields(cx);
            assert_eq!(view.workflow.password, "private-ssh");
            view.cancel_preview(window, cx);
            assert!(view.workflow.password.is_empty());
            assert!(view.password.read(cx).unmask_value().is_empty());
        }).unwrap();
    }
}
