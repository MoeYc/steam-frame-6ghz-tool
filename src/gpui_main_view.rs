use gpui_kit::{prelude::*, *};
use gpui_kit::component::{Disableable, Icon, Root, Sizable, TitleBar, button::{Button, ButtonVariants}, checkbox::Checkbox, scroll::{ScrollableElement, ScrollbarMode}};
use gpui_kit::component::theme::{Theme, ThemeMode};
use std::sync::Arc;

const INK: u32 = 0x1f3445;
const MUTED: u32 = 0x526c7c;
const BORDER: u32 = 0x718c9b;
const ERROR: u32 = 0xb42318;

pub(crate) struct Dashboard {
    data: App,
    modal: Option<MainModal>,
    page: Page,
    frame: Option<Entity<crate::gpui_frame::FrameView>>,
    adapter_menu: bool,
    close_blocked: bool,
    log_scroll: ScrollHandle,
}

#[derive(Clone, Copy)]
enum MainModal { SetUs, EnableAuto, DisableAuto, CleanupAuto, UpdateService, UpdateApp, DisablePower, ExitDuringExport }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page { Local, Headset, Settings }

impl Dashboard {
    fn new(demo: bool, program_log: Option<logs::GuiLog>, cx: &mut Context<Self>) -> Self {
        cx.spawn(async move |this, cx| loop {
            let Some(this) = this.upgrade() else { break };
            let interval = this.update(cx, |view, cx| {
                let changed = view.data.poll_background();
                let animating = view.page == Page::Local && view.data.refreshing;
                let close_unblocked = view.close_blocked && !view.operations_pending(cx);
                if close_unblocked {
                    view.close_blocked = false;
                }
                if changed || animating || close_unblocked {
                    cx.notify();
                }
                if animating { Duration::from_millis(16) } else { Duration::from_millis(180) }
            });
            cx.background_executor().timer(interval).await;
        }).detach();
        Self { data: App::new(demo, program_log), modal: None, page: Page::Local, frame: None, adapter_menu: false, close_blocked: false, log_scroll: ScrollHandle::new() }
    }
    fn show_headset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.frame.is_none() {
            self.frame = Some(cx.new(|cx| crate::gpui_frame::FrameView::new(self.data.demo, self.data.program_log.clone(), window, cx)));
        }
        self.page = Page::Headset;
        self.adapter_menu = false;
        self.modal = None;
        cx.notify();
    }
    fn show_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(frame) = &self.frame {
            frame.update(cx, |view, cx| view.cancel_preview(window, cx));
        }
        self.page = Page::Local;
        self.adapter_menu = false;
        cx.notify();
    }
    fn operations_pending(&self, cx: &Context<Self>) -> bool {
        self.data.receiver.is_some()
            || self.data.settings.busy()
            || self.data.settings.multilink_busy()
            || self.frame.as_ref().is_some_and(|frame| frame.read(cx).operation_pending())
    }

    fn can_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.operations_pending(cx) {
            self.close_blocked = true;
            cx.notify();
            return false;
        }
        let exporting = self.data.export_receiver.is_some()
            || self.frame.as_ref().is_some_and(|frame| frame.read(cx).export_pending());
        if exporting {
            self.modal = Some(MainModal::ExitDuringExport);
            cx.notify();
            return false;
        }
        self.clear_headset_secrets(window, cx);
        true
    }

    fn clear_headset_secrets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(frame) = &self.frame {
            frame.update(cx, |view, cx| view.cancel_preview(window, cx));
        }
    }
    fn confirmation_blocked(&self, modal: MainModal) -> bool {
        self.data.receiver.is_some()
            && matches!(modal, MainModal::SetUs | MainModal::EnableAuto | MainModal::DisableAuto
                | MainModal::CleanupAuto | MainModal::UpdateService)
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(modal) = self.modal else { return };
        if self.confirmation_blocked(modal) {
            cx.notify();
            return;
        }
        self.modal = None;
        match modal {
            MainModal::SetUs => {
                if let Some(adapter) = self.data.selected.and_then(|i| self.data.adapters.get(i)).cloned() {
                    self.data.start(adapter, true);
                }
            }
            MainModal::EnableAuto => self.data.set_auto(AutoAction::Install),
            MainModal::DisableAuto => self.data.set_auto(AutoAction::Uninstall),
            MainModal::CleanupAuto => self.data.set_auto(AutoAction::Cleanup),
            MainModal::UpdateService => self.data.update_service(),
            MainModal::UpdateApp => {
                if let Some(release) = &self.data.available_update { cx.open_url(&release.page); }
            }
            MainModal::DisablePower => {
                let target = self.data.settings.target.take();
                self.data.settings.start(crate::settings::Action::DisablePower, target, self.data.demo);
            }
            MainModal::ExitDuringExport => {
                if self.operations_pending(cx) {
                    self.close_blocked = true;
                } else {
                    self.clear_headset_secrets(window, cx);
                    window.remove_window();
                }
            }
        }
        cx.notify();
    }
    fn automation_status(auto: service::State) -> (&'static str, &'static str) {
        if auto.needs_cleanup {
            return (
                "待清理",
                "自动应用已关闭，安装目录仍需清理。",
            );
        }
        if auto.installed && !auto.enabled {
            return (
                "已禁用",
                "已安装但未启用，可继续卸载服务。",
            );
        }
        if auto.needs_repair {
            return (
                "需要修复",
                "服务程序副本缺失，自动应用不可用。",
            );
        }
        let label = if auto.needs_start {
            "待启动"
        } else if auto.installed {
            "已开启"
        } else {
            "未开启"
        };
        let detail = if auto.installed && auto.running {
            "正在处理设备"
        } else {
            "开启后，程序将会在必要时自动重设国家码，避免重启等情况导致国家码恢复"
        };
        (label, detail)
    }

    fn card() -> Div {
        div().w_full().rounded_lg().border_1().border_color(rgb(BORDER))
            .bg(rgb(0xffffff)).p_4().flex().flex_col().gap_3()
    }
    fn label(text: impl Into<SharedString>) -> Div {
        div().text_color(rgb(INK)).child(text.into())
    }
    fn muted(text: impl Into<SharedString>) -> Div {
        div().text_color(rgb(MUTED)).text_sm().child(text.into())
    }
    fn settings_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::settings::Action;
        let busy = self.data.settings.busy();
        let multilink_busy = self.data.settings.multilink_busy();
        let adapter = self.data.selected.and_then(|i| self.data.adapters.get(i));
        let power = adapter.and_then(|a| self.data.settings.power.as_ref().filter(|(id, _)| *id == a.id)).map(|(_, enabled)| *enabled);
        let power_label = if busy { "正在处理…" } else { match power {
            Some(true) => "节能已开启",
            Some(false) => "节能已关闭",
            None => "状态未读取或不可用",
        }};
        let selected_adapter = adapter.map(|a| adapter_label(a, &self.data.adapters))
            .unwrap_or_else(|| "请选择 USB 适配器".into());
        let mut adapters = div().flex().flex_col().gap_1();
        for (index, item) in self.data.adapters.iter().enumerate() {
            let selected = self.data.selected == Some(index);
            let label = format!("{}{}", if selected { "● " } else { "○ " }, adapter_label(item, &self.data.adapters));
            adapters = adapters.child(Button::new(format!("settings-adapter-{index}"))
                .label(label).w_full().disabled(busy || self.data.receiver.is_some())
                .on_click(cx.listener(move |this, _, _, cx| {
                    let adapter = this.data.adapters.get(index).cloned();
                    this.adapter_menu = false;
                    this.data.select(Some(index));
                    this.data.settings.start(Action::ReadPower, adapter, this.data.demo);
                    cx.notify();
                })));
        }
        if self.data.adapters.is_empty() {
            adapters = adapters.child(Self::muted("未发现适配器，请在本机设置中刷新设备。"));
        }
        div().size_full().p_4().flex().flex_col().gap_3()
            .overflow_y_scrollbar().id("settings-content")
            .child(Self::card().flex_shrink_0()
                .child(Self::label("快捷方式").text_lg())
                .child(Self::muted("为当前用户创建快捷方式，指向当前程序。创建后请保持程序位置不变。"))
                .child(div().flex().items_center().justify_between()
                    .child(Self::label("桌面图标"))
                    .child(Button::new("create-desktop").label("创建").disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| { this.data.settings.start(Action::Desktop, None, this.data.demo); cx.notify(); }))))
                .child(div().flex().items_center().justify_between()
                    .child(Self::label("开始菜单快捷方式"))
                    .child(div().flex().gap_2()
                        .child(Button::new("create-start-menu").label("创建").disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| { this.data.settings.start(Action::StartMenu, None, this.data.demo); cx.notify(); })))
                        .child(Button::new("remove-start-menu").label("卸载").disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| { this.data.settings.start(Action::RemoveStartMenu, None, this.data.demo); cx.notify(); }))))))
            .child(Self::card().flex_shrink_0()
                .child(div().flex().items_center().justify_between()
                    .child(Self::label("程序更新").text_lg())
                    .child(Button::new("check-updates").label(if self.data.update_receiver.is_some() { "检查中…" } else { "检查更新" })
                        .disabled(self.data.update_receiver.is_some() || busy)
                        .on_click(cx.listener(|this, _, _, cx| { this.data.check_updates(true); cx.notify(); }))))
                .child(Self::muted(format!("当前版本 v{}", env!("CARGO_PKG_VERSION"))))
                .when(!self.data.update_status.is_empty(), |card| card.child(Self::muted(self.data.update_status.clone())))
                .child(Self::muted("发现更新后，打开 Release 页面自行下载替换；不会自动覆盖程序。"))
                .when(self.data.available_update.is_some(), |card| card.child(Button::new("settings-release").label("打开 Release 页面 ↗").primary()
                    .on_click(cx.listener(|this, _, _, cx| { if let Some(release) = &this.data.available_update { cx.open_url(&release.page); } })))))
            .child(Self::card().flex_shrink_0()
                .child(Self::label("网卡节能").text_lg())
                .child(div().w_full().relative()
                    .child(Button::new("settings-adapter-select").label(format!("{selected_adapter}  ▾")).w_full()
                        .disabled(busy || self.data.receiver.is_some())
                        .on_click(cx.listener(|this, _, _, cx| { this.adapter_menu = !this.adapter_menu; cx.notify(); })))
                    .when(self.adapter_menu, |area| area.child(deferred(
                        div().absolute().top_full().left_0().w_full().mt_1().rounded_md()
                            .border_1().border_color(rgb(BORDER)).bg(rgb(0xffffff)).p_1().shadow_md()
                            .occlude().child(adapters)))))
                .child(Self::muted("对应设备管理器 → 网卡属性 → 电源管理中的“允许计算机关闭此设备以节约电源”。关闭后可能增加耗电，不会修改高级属性或全局电源计划。"))
                .child(div().flex().items_center().justify_between().gap_2()
                    .child(Self::label(power_label))
                    .child(div().flex().gap_2()
                        .child(Button::new("read-power").label("刷新状态").disabled(busy || adapter.is_none())
                            .on_click(cx.listener(|this, _, _, cx| {
                                let adapter = this.data.selected.and_then(|i| this.data.adapters.get(i)).cloned();
                                this.data.settings.start(Action::ReadPower, adapter, this.data.demo); cx.notify();
                            })))
                        .child(Button::new("disable-power").label("关闭节能").primary()
                            .disabled(busy || power != Some(true) || self.data.receiver.is_some())
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.data.settings.busy() || this.data.receiver.is_some() { return; }
                                this.data.settings.target = this.data.selected.and_then(|i| this.data.adapters.get(i)).cloned();
                                this.modal = Some(MainModal::DisablePower); cx.notify();
                            })))))
                .when_some(self.data.settings.power_error.as_ref(), |card, error| card.child(Self::muted(error.clone()).text_color(rgb(ERROR)))))
            .child(Self::card().flex_shrink_0()
                .child(Self::label("多链路串流").text_lg())
                .child(Self::muted("允许 SteamVR 同时使用 Frame USB 适配器和普通 Wi-Fi。请先关闭 SteamVR；修改前会备份配置，重新启动 SteamVR 后生效。"))
                .child(div().flex().items_center().justify_between().gap_2()
                    .child(Self::label(if multilink_busy { "正在读取或设置…" } else { match self.data.settings.multilink {
                        Some(true) => "已保存：开启", Some(false) => "已保存：关闭", None => "状态未读取或不可用",
                    }}))
                    .child(div().flex().gap_2()
                        .child(Button::new("refresh-multilink").label("刷新状态").disabled(multilink_busy)
                            .on_click(cx.listener(|this, _, _, cx| { this.data.settings.start_multilink(None, this.data.demo); cx.notify(); })))
                        .child(Button::new("toggle-multilink").label(if self.data.settings.multilink == Some(true) { "关闭" } else { "开启" })
                            .primary().disabled(multilink_busy || self.data.settings.multilink.is_none())
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(enabled) = this.data.settings.multilink {
                                    this.data.settings.start_multilink(Some(!enabled), this.data.demo); cx.notify();
                                }
                            }))))
                .when_some(self.data.settings.multilink_error.as_ref(), |card, error| card.child(Self::muted(error.clone()).text_color(rgb(ERROR))))))
    }
    fn log_panel(&self, cx: &mut Context<Self>) -> Div {
        let log_rows = self.data.visible_rows.iter().map(|&index| {
            let row = &self.data.rows[index];
            let source = row.source.label();
            (format!("{}  {}  {}", ui_log::local_time(&row.time), source, row.text), row.level == Level::Error)
        });
        let filter = |active| div().rounded_md().bg(rgb(if active { 0xffffff } else { 0xf0f4f7 }));
        Self::card().min_h(px(0.))
            .child(Self::label("运行记录").text_lg())
            .child(div().flex().items_center().gap_3()
                .child(div().rounded_md().bg(rgb(0xf0f4f7)).p_1().flex().gap_1()
                    .child(filter(self.data.filter == Filter::All).child(Button::new("all-logs").label("全部").ghost()
                        .on_click(cx.listener(|this, _, _, cx| { this.data.filter = Filter::All; this.data.logs_dirty = true; cx.notify(); }))))
                    .child(filter(self.data.filter == Filter::Program).child(Button::new("app-logs").label("程序").ghost()
                        .on_click(cx.listener(|this, _, _, cx| { this.data.filter = Filter::Program; this.data.logs_dirty = true; cx.notify(); }))))
                    .child(filter(self.data.filter == Filter::Service).child(Button::new("service-logs").label("服务").ghost()
                        .on_click(cx.listener(|this, _, _, cx| { this.data.filter = Filter::Service; this.data.logs_dirty = true; cx.notify(); })))))
                .child(div().flex_1())
                .child(Checkbox::new("errors-only").label("仅错误").small().text_color(rgb(MUTED))
                    .checked(self.data.errors_only)
                    .on_change(cx.listener(|this, checked, _, cx| { this.data.errors_only = *checked; this.data.logs_dirty = true; cx.notify(); })))
                .child(Button::new("export-log").label("导出日志").ghost().small().text_color(rgb(MUTED))
                    .on_click(cx.listener(|this, _, _, cx| { this.data.save(); cx.notify(); }))))
            .child(crate::gpui_log::pane("log-scroll", &self.log_scroll,
                crate::gpui_log::text("activity-text", log_rows)))
    }
    fn modal_view(&self, cx: &mut Context<Self>) -> Option<Div> {
        let exiting = matches!(self.modal, Some(MainModal::ExitDuringExport));
        if !exiting && let Some(notice) = &self.data.settings.notice {
            let (message, failed) = match notice { Ok(message) => (message, false), Err(message) => (message, true) };
            return Some(div().absolute().inset_0().occlude().bg(rgba(0x1f3445b0)).flex().items_center().justify_center()
                .child(Self::card().w(px(500.)).gap_4()
                    .child(Self::label(if failed { "操作未完成" } else { "提示" }).text_xl())
                    .child(Self::label(message.clone()).text_color(rgb(if failed { ERROR } else { INK })))
                    .child(div().flex().justify_end().child(Button::new("dismiss-settings-notice").label("知道了").primary()
                        .on_click(cx.listener(|this, _, _, cx| { this.data.settings.notice = None; cx.notify(); }))))));
        }
        let modal = self.modal?;
        let blocked = self.confirmation_blocked(modal);
        let (title, detail) = match modal {
            MainModal::ExitDuringExport => ("日志正在导出", "退出可能中断日志导出。"),
            MainModal::SetUs => ("设置 US？", "只向当前适配器提交一次设置，然后复查状态。"),
            MainModal::EnableAuto => ("开启自动应用？", "安装 Windows 服务；需要管理员权限。"),
            MainModal::DisableAuto => ("关闭自动应用？", "卸载服务，保留日志。"),
            MainModal::CleanupAuto => ("继续清理服务残留？", "清理上次留下的安装文件，保留原程序旁的日志。"),
            MainModal::UpdateService if self.data.auto_state.is_some_and(|s| s.needs_repair) => ("修复自动应用服务？", "服务程序副本缺失。核对服务和安装目录归属后补齐副本，保留现有配置和日志。"),
            MainModal::UpdateService if self.data.auto_state.is_some_and(|s| s.needs_start) => ("重试启动服务？", "启动已更新的自动应用服务，处理当前连接的适配器。"),
            MainModal::UpdateService => ("更新服务副本？", "替换服务程序副本，保留现有配置和日志。"),
            MainModal::UpdateApp => ("发现新版本", "打开对应 Release 页面。下载后请自行替换程序。"),
            MainModal::DisablePower => ("关闭网卡节能？", "仅取消此网卡的“允许计算机关闭此设备以节约电源”。可能增加耗电；需要管理员权限。不修改其他网卡或全局电源计划。"),
        };
        Some(div().absolute().inset_0().occlude().bg(rgba(0x1f3445b0)).flex().items_center().justify_center()
            .child(Self::card().w(px(470.)).gap_4()
                .child(Self::label(title).text_xl())
                .child(Self::muted(detail))
                .when(matches!(modal, MainModal::DisablePower), |card| card.child(Self::muted(
                    self.data.settings.target.as_ref().map(|a| format!("{} · {}", a.name, a.id)).unwrap_or_default())))
                .when(blocked, |card| card.child(Self::muted("当前操作尚未完成，请稍候再确认。").id("confirm-wait")))
                .child(div().flex().gap_2().justify_end()
                    .child(Button::new("cancel-confirm").label("取消")
                        .on_click(cx.listener(|this, _, _, cx| { this.modal = None; this.data.settings.target = None; cx.notify(); })))
                    .child(Button::new("accept-confirm").label(if exiting { "仍然退出" } else { "确认" }).primary().disabled(blocked)
                        .on_click(cx.listener(|this, _, window, cx| this.confirm(window, cx)))))))
    }
}

impl Render for Dashboard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.data.logs_dirty { self.log_scroll.scroll_to_bottom(); }
        self.data.rebuild_logs();
        let mut adapters = div().flex().flex_col().gap_1();
        for (index, adapter) in self.data.adapters.iter().enumerate() {
            let selected = self.data.selected == Some(index);
            let text = format!("{}{}", if selected { "● " } else { "○ " }, adapter_label(adapter, &self.data.adapters));
            adapters = adapters.child(Button::new(format!("adapter-{index}")).label(text).w_full()
                .on_click(cx.listener(move |this, _, _, cx| { this.data.select(Some(index)); this.adapter_menu = false; cx.notify(); })));
        }
        if self.data.adapters.is_empty() { adapters = adapters.child(Self::muted("未发现适配器。")); }
        let selected_adapter = self.data.selected.and_then(|i| self.data.adapters.get(i))
            .map(|adapter| adapter_label(adapter, &self.data.adapters))
            .unwrap_or_else(|| "请选择 USB 适配器".into());
        let state = self.data.device_status.as_ref().map(status_summary)
            .unwrap_or_else(|| "国家：—　6 GHz：未读取".into());
        let driver_notice = self.data.selected.and_then(|i| self.data.adapters.get(i))
            .filter(|adapter| adapter.unverified_driver)
            .map(|_| "驱动版本未验证，结果可能不适用。");
        let refresh_angle = if self.data.refreshing {
            (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default().as_millis() % 840) as f32 * std::f32::consts::TAU / 840.0
        } else { 0.0 };
        let auto = self.data.auto_state.unwrap_or_default();
        let (auto_label, service_detail) = Self::automation_status(auto);
        let worker_busy = self.data.receiver.is_some();
        let (auto_button, auto_modal) = if auto.needs_cleanup {
            ("清理残留", MainModal::CleanupAuto)
        } else if auto.installed {
            ("关闭并卸载", MainModal::DisableAuto)
        } else {
            ("开启自动应用", MainModal::EnableAuto)
        };
        let service_update_label = if auto.needs_repair { "修复服务" }
            else if auto.needs_start { "重试启动" }
            else { "更新服务" };
        let titlebar = div().w_full().h(px(58.)).flex_shrink_0().bg(rgb(0xffffff))
            .flex().items_center()
            .child(div().id("chrome-drag").h_full().flex_1().flex().items_center().gap_3().pl_5()
                .child(img(Arc::new(Image::from_bytes(ImageFormat::Ico, include_bytes!("../assets/icon.ico").to_vec()))).size(px(34.)))
                .child(Self::label(crate::window_title(self.data.demo)).text_lg())
                .child(Self::muted(format!("v{}", env!("CARGO_PKG_VERSION"))))
                .window_control_area(WindowControlArea::Drag))
            .child(Button::new("github").icon(Icon::default().data(include_bytes!("../assets/github.svg"))).ghost()
                .accessibility_label("GitHub").tooltip("GitHub")
                .on_click(cx.listener(|_, _, _, cx| cx.open_url(crate::frame::REPO))))
            .child(div().w(px(12.)))
            .child(Button::new("chrome-minimize").label("−").ghost().on_click(|_, window, _| window.minimize_window()))
            .child(Button::new("chrome-close").label("×").ghost()
                .on_click(cx.listener(|this, _, window, cx| {
                    if this.can_close(window, cx) {
                        window.remove_window();
                    }
                })))
            .child(div().w(px(8.)));
        let tab = |selected| div().h_full().px_2().flex().items_center()
            .border_b_2().border_color(rgb(if selected { 0x176b91 } else { 0xffffff }))
            .text_color(rgb(if selected { INK } else { MUTED }));
        let tabs = div().w_full().h(px(48.)).flex_shrink_0().bg(rgb(0xffffff))
            .border_b_1().border_color(rgb(0xd8e4ea)).px_5().flex().gap_2()
            .child(tab(self.page == Page::Local)
                .child(Button::new("local-tab").label("本机设置").ghost()
                    .on_click(cx.listener(|this, _, window, cx| this.show_local(window, cx)))))
            .child(tab(self.page == Page::Headset)
                .child(Button::new("headset-tab").label("头显设置").ghost()
                    .on_click(cx.listener(|this, _, window, cx| this.show_headset(window, cx)))))
            .child(tab(self.page == Page::Settings)
                .child(Button::new("settings-tab").label("其他设置").ghost()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.clear_headset_secrets(window, cx);
                        this.modal = None;
                        this.adapter_menu = false;
                        this.page = Page::Settings;
                        let adapter = this.data.selected.and_then(|i| this.data.adapters.get(i)).cloned();
                        this.data.settings.start(crate::settings::Action::ReadPower, adapter, this.data.demo);
                        this.data.settings.start_multilink(None, this.data.demo);
                        cx.notify();
                    }))))
            .child(div().h_full().px_2().flex().items_center()
                .child(Button::new("guide-tab").label("使用教程 ↗").ghost()
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.open_url("https://github.com/toorux/steam-frame-6ghz-tool/blob/main/README.md");
                    }))));
        let device = Self::card()
            .child(div().flex().justify_between().items_center()
                .child(Self::label("USB 适配器").text_lg())
                .child(Button::new("refresh").icon(Icon::default().data(include_bytes!("../assets/refresh.svg")).rotate(radians(refresh_angle))).ghost()
                    .accessibility_label("刷新设备")
                    .tooltip("刷新设备")
                    .on_click(cx.listener(|this, _, _, cx| { this.adapter_menu = false; this.data.refresh(); cx.notify(); }))))
            .child(div().w_full().relative()
                .child(Button::new("adapter-select").label(format!("{selected_adapter}  ▾")).w_full()
                    .on_click(cx.listener(|this, _, _, cx| { this.adapter_menu = !this.adapter_menu; cx.notify(); })))
                .when(self.adapter_menu, |area| area.child(deferred(
                    div().absolute().top_full().left_0().w_full().mt_1().rounded_md()
                        .border_1().border_color(rgb(BORDER)).bg(rgb(0xffffff)).p_1().shadow_md()
                        .occlude().child(adapters)))))
            .child(div().flex().items_center().justify_between().gap_3()
                .child(Self::label(state))
                .child(Button::new("set-us").label("设置 US").primary()
                    .disabled(self.data.selected.is_none() || worker_busy)
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.data.selected.is_some() && this.data.receiver.is_none() { this.modal = Some(MainModal::SetUs); cx.notify(); }
                    }))))
            .when_some(driver_notice, |card, notice| card.child(Self::muted(notice)));
        let automation = Self::card()
            .child(div().flex().items_center().gap_3()
                .child(Self::label("自动应用").text_lg())
                .child(Self::label(auto_label).text_color(rgb(if auto.paused || auto.needs_repair || auto.needs_start || auto.needs_cleanup { ERROR } else { INK })))
                .child(div().flex_1())
                .child(Button::new("toggle-auto").label(auto_button).disabled(worker_busy)
                    .on_click(cx.listener(move |this, _, _, cx| { this.modal = Some(auto_modal); cx.notify(); })))
                .when(auto.needs_update || auto.needs_repair || auto.needs_start, |row| row.child(Button::new("update-service").label(service_update_label).primary().disabled(worker_busy)
                    .on_click(cx.listener(|this, _, _, cx| { this.modal = Some(MainModal::UpdateService); cx.notify(); })))))
            .child(Self::muted(service_detail))
            .when(auto.exit_code != 0, |card| card.child(Self::muted(format!("服务退出码: {}", auto.exit_code))))
            .when(auto.paused, |card| card.child(div().text_color(rgb(ERROR)).child("已暂停，请查看日志。")));
        let mut content = div().size_full().p_4().flex().flex_col().gap_3()
            .overflow_y_scrollbar().id("local-content")
            .child(device.flex_shrink_0())
            .child(automation.flex_shrink_0())
            .child(div().text_color(rgb(if self.data.status_level == Level::Error { ERROR } else { MUTED })).child(self.data.status.clone()))
            .child(self.log_panel(cx).min_h(px(300.)).flex_1());
        if let Some(release) = &self.data.available_update {
            content = content.child(Button::new("new-version").label(format!("发现新版本 {}", release.version))
                .on_click(cx.listener(|this, _, _, cx| { this.modal = Some(MainModal::UpdateApp); cx.notify(); })));
        }
        let page = match self.page {
            Page::Local => content.into_any_element(),
            Page::Headset => self.frame.as_ref().expect("headset page initialized").clone().into_any_element(),
            Page::Settings => self.settings_page(cx).into_any_element(),
        };
        self.close_blocked = self.close_blocked && self.operations_pending(cx);
        let mut view = div().size_full().relative().bg(rgb(0xf7fafc)).text_color(rgb(INK))
            .flex().flex_col()
            .child(titlebar)
            .when(self.close_blocked, |view| view.child(
                div().id("close-wait").px_5().py_2().bg(rgb(0xe7f4fb)).child(Self::muted("操作正在进行。请等待结果，再关闭窗口。"))
            ))
            .child(tabs)
            .child(div().flex_1().min_h(px(0.)).overflow_hidden().child(page));
        if let Some(modal) = self.modal_view(cx) { view = view.child(modal); }
        view
    }
}

pub(crate) fn open(demo: bool) {
    let (worker, startup_error) = match logs::GuiLog::start() {
        Ok(worker) => (Some(worker), None),
        Err(error) => (None, Some(error.to_string())),
    };
    let logger = worker.as_ref().map(|(log, _)| log.clone());
    gpui_kit::application().run(move |cx| {
        gpui_kit::init(cx);
        Theme::change(ThemeMode::Light, None, cx);
        let theme = Theme::global_mut(cx);
        let colors = &mut theme.colors;
        colors.button_primary = rgb(0x176b91).into();
        colors.button_primary_hover = rgb(0x125577).into();
        colors.button_primary_active = rgb(0x0f4663).into();
        colors.button_primary_foreground = rgb(0xffffff).into();
        colors.border = rgb(BORDER).into();
        theme.tokens = theme.colors.into();
        // Windows UI font overrides can contain a visible space glyph (issue #5).
        theme.font_family = "Segoe UI".into();
        Theme::sync_base(cx);
        Theme::set_scrollbar_mode(ScrollbarMode::Always, cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(720.), px(840.)), cx))),
            is_resizable: true,
            window_min_size: Some(size(px(640.), px(480.))),
            titlebar: Some(TitlebarOptions { title: Some(crate::window_title(demo).into()), ..TitleBar::title_bar_options() }),
            ..TitleBar::window_options()
        };
        cx.open_window(options, |window, cx| {
            let view = cx.new(|cx| {
                let mut view = Dashboard::new(demo, logger, cx);
                if let Some(error) = startup_error {
                    view.data.error_popup = Some(format!("无法启动日志写入: {error}"));
                }
                view
            });
            let closing_view = view.downgrade();
            window.on_window_should_close(cx, move |window, cx| {
                closing_view.upgrade().is_none_or(|view| {
                    view.update(cx, |view, cx| view.can_close(window, cx))
                })
            });
            cx.new(|cx| Root::new(view, window, cx))
        }).expect("could not open GPUI window");
    });
    if let Some((log, worker)) = worker
        && let Err(error) = log.finish(worker)
    {
        rfd::MessageDialog::new()
            .set_title("退出时日志可能未保存完整")
            .set_description(error)
            .set_level(rfd::MessageLevel::Warning)
            .show();
    }
}

#[cfg(test)]
mod interaction_tests {
    use super::{App, Dashboard, Event, MainModal, Page, demo_adapter, mpsc};
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{AppContext, PlatformInput, ScrollDelta, ScrollHandle, ScrollWheelEvent, TestAppContext, point, px, size};
    static UI_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[gpui_kit::test]
    fn settings_fit_and_power_cancel_is_safe(cx: &mut TestAppContext) {
        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(720.), px(840.)), |_, _| {
            let mut data = App::empty(true);
            data.adapters.push(demo_adapter());
            data.selected = Some(0);
            data.settings.power = Some((demo_adapter().id, true));
            Dashboard { data, modal: None, page: Page::Settings, frame: None, adapter_menu: false, close_blocked: false, log_scroll: ScrollHandle::new() }
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("language").is_none());
            for id in ["settings-tab", "guide-tab", "create-desktop", "remove-start-menu", "check-updates", "settings-adapter-select", "disable-power"] {
                let element = window.find(id);
                assert!(element.visible(), "{id} must be visible");
                assert!(element.bounds().right() <= px(720.), "{id} extends past the window");
                assert!(element.bounds().bottom() <= px(840.), "{id} extends below the window");
            }
            window.click("disable-power", cx);
            window.click("cancel-confirm", cx);
        }).unwrap();
        handle.update(cx, |view, _, _| {
            assert!(view.modal.is_none());
            assert!(view.data.settings.target.is_none());
            assert!(!view.data.settings.busy());
            assert_eq!(view.data.settings.power.as_ref().map(|p| p.1), Some(true));
        }).unwrap();
    }

    #[gpui_kit::test]
    fn settings_adapter_selector_changes_the_target_and_refreshes_power(cx: &mut TestAppContext) {
        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(720.), px(840.)), |_, _| {
            let mut data = App::empty(true);
            let first = demo_adapter();
            let mut second = demo_adapter();
            second.id = "SECOND-DEMO-INTERFACE".into();
            second.name = "Second Steam Frame adapter".into();
            data.settings.power = Some((first.id.clone(), true));
            data.adapters = vec![first, second];
            data.selected = Some(0);
            Dashboard { data, modal: None, page: Page::Settings, frame: None, adapter_menu: false, close_blocked: false, log_scroll: ScrollHandle::new() }
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("settings-adapter-select", cx);
            window.render_frame(cx);
            assert!(window.find("settings-adapter-1").visible());
            window.click("settings-adapter-1", cx);
        }).unwrap();
        handle.update(cx, |view, _, _| {
            assert_eq!(view.data.selected, Some(1));
            assert!(!view.adapter_menu);
            assert!(view.data.settings.power.is_none());
        }).unwrap();
    }

    #[gpui_kit::test]
    fn orphaned_service_offers_cleanup(cx: &mut TestAppContext) {
        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(720.), px(840.)), |_, _| {
            let mut data = App::empty(true);
            data.auto_state = Some(crate::service::State { needs_cleanup: true, ..Default::default() });
            Dashboard { data, modal: None, page: Page::Local, frame: None, adapter_menu: false, close_blocked: false, log_scroll: ScrollHandle::new() }
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("toggle-auto", cx);
        }).unwrap();
        handle.update(cx, |view, _, _| {
            assert!(matches!(view.modal, Some(MainModal::CleanupAuto)));
        }).unwrap();
    }

    #[gpui_kit::test]
    fn updated_service_with_pending_start_offers_retry(cx: &mut TestAppContext) {
        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(720.), px(840.)), |_, _| {
            let mut data = App::empty(false);
            data.auto_state = Some(crate::service::State {
                installed: true, enabled: true, needs_start: true, ..Default::default()
            });
            Dashboard { data, modal: None, page: Page::Local, frame: None, adapter_menu: false, close_blocked: false, log_scroll: ScrollHandle::new() }
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("update-service", cx);
        }).unwrap();
        handle.update(cx, |view, _, _| {
            assert!(matches!(view.modal, Some(MainModal::UpdateService)));
        }).unwrap();
    }

    #[test]
    fn disabled_service_status_remains_visible_after_incomplete_uninstall() {
        let _lock = UI_TEST_LOCK.lock().unwrap();
        let (label, detail) = Dashboard::automation_status(crate::service::State {
            installed: true,
            running: true,
            needs_repair: true,
            ..Default::default()
        });

        assert_eq!(label, "已禁用");
        assert_eq!(detail, "已安装但未启用，可继续卸载服务。");
    }

    #[gpui_kit::test]
    fn service_confirmation_waits_for_device_refresh(cx: &mut TestAppContext) {
        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let (tx, rx) = mpsc::channel();
        let handle = cx.open_window(size(px(720.), px(840.)), |_, _| {
            let mut data = App::empty(true);
            data.receiver = Some(rx);
            data.refreshing = true;
            Dashboard { data, modal: Some(MainModal::EnableAuto), page: Page::Local, frame: None, adapter_menu: false, close_blocked: false, log_scroll: ScrollHandle::new() }
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.find("confirm-wait").visible());
        }).unwrap();
        handle.update(cx, |view, window, cx| {
            for modal in [
                MainModal::DisableAuto,
                MainModal::CleanupAuto,
                MainModal::UpdateService,
                MainModal::EnableAuto,
            ] {
                view.modal = Some(modal);
                view.confirm(window, cx);
                assert!(view.modal.is_some());
                assert!(view.data.refreshing);
            }
        }).unwrap();

        tx.send(Event::Devices(Ok(vec![]), Ok(Default::default()))).unwrap();
        handle.update(cx, |view, _, cx| {
            view.data.poll();
            assert!(view.data.receiver.is_none());
            cx.notify();
        }).unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("accept-confirm", cx);
        }).unwrap();
        handle.update(cx, |view, _, _| {
            assert!(view.modal.is_none());
            assert!(view.data.receiver.is_some());
        }).unwrap();
    }

    #[gpui_kit::test]
    fn cancel_does_not_start_a_device_operation(cx: &mut TestAppContext) {
        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(800.), px(700.)), |_, _| {
            let mut data = App::empty(true);
            data.adapters.push(demo_adapter());
            data.selected = Some(0);
            Dashboard { data, modal: Some(MainModal::SetUs), page: Page::Local, frame: None, adapter_menu: false, close_blocked: false, log_scroll: ScrollHandle::new() }
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("cancel-confirm", cx);
        }).unwrap();
        handle.update(cx, |view, _, _| {
            assert!(view.modal.is_none());
            assert!(view.data.receiver.is_none());
        }).unwrap();
    }

    #[gpui_kit::test]
    fn titlebar_close_waits_for_the_service_result(cx: &mut TestAppContext) {
        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let (tx, rx) = mpsc::channel();
        let handle = cx.open_window(size(px(720.), px(840.)), |_, _| {
            let mut data = App::empty(true);
            data.receiver = Some(rx);
            Dashboard { data, modal: None, page: Page::Local, frame: None, adapter_menu: false, close_blocked: false, log_scroll: ScrollHandle::new() }
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("chrome-close", cx);
            window.render_frame(cx);
            assert!(window.find("close-wait").visible());
        }).unwrap();

        tx.send(Event::AutoApply(
            Ok("service installed".into()),
            Ok(crate::service::State { installed: true, ..Default::default() }),
        )).unwrap();
        handle.update(cx, |view, window, cx| {
            view.data.poll();
            assert!(view.data.auto_state.is_some_and(|state| state.installed));
            assert!(view.can_close(window, cx));
        }).unwrap();
    }

    #[gpui_kit::test]
    fn titlebar_can_close_while_log_export_is_pending(cx: &mut TestAppContext) {
        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let (export, rx) = mpsc::channel();
        let handle = cx.open_window(size(px(720.), px(840.)), |_, _| {
            let mut data = App::empty(true);
            data.export_receiver = Some(rx);
            Dashboard { data, modal: None, page: Page::Local, frame: None, adapter_menu: false, close_blocked: false, log_scroll: ScrollHandle::new() }
        });
        handle.update(cx, |view, window, cx| {
            assert!(!view.can_close(window, cx));
            assert!(matches!(view.modal, Some(MainModal::ExitDuringExport)));
            assert!(!view.close_blocked);
            view.confirm(window, cx);
        }).unwrap();
        assert!(cx.windows().is_empty());
        drop(export);
    }

    #[gpui_kit::test]
    fn tabs_switch_within_one_window(cx: &mut TestAppContext) {
        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(720.), px(900.)), |_, _| Dashboard {
            data: App::empty(true), modal: None, page: Page::Local, frame: None, adapter_menu: false, close_blocked: false, log_scroll: ScrollHandle::new(),
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("headset-tab", cx);
        }).unwrap();
        handle.update(cx, |view, _, _| {
            assert_eq!(view.page, Page::Headset);
            assert!(view.frame.is_some());
        }).unwrap();
    }

    #[gpui_kit::test]
    fn short_window_scrolls_each_page_and_keeps_log_scrolling_independent(cx: &mut TestAppContext) {
        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let window_size = size(px(640.), px(480.));
        let log_scroll = ScrollHandle::new();
        let handle = cx.open_window(window_size, |_, _| {
            let mut data = App::empty(true);
            for index in 0..100 {
                data.log.push(&format!("test log line {index}"));
            }
            Dashboard { data, modal: None, page: Page::Local, frame: None, adapter_menu: false, close_blocked: false, log_scroll: log_scroll.clone() }
        });
        cx.update_window(handle.into(), |_, window, cx| {
            let scroll = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App, position, dy| {
                window.dispatch_event(PlatformInput::ScrollWheel(ScrollWheelEvent {
                    position,
                    delta: ScrollDelta::Pixels(point(px(0.), px(dy))),
                    ..Default::default()
                }), cx);
                window.render_frame(cx);
            };
            let page_margin = point(px(8.), px(260.));
            window.render_frame(cx);
            scroll(window, cx, page_margin, -2000.);
            let log_bounds = log_scroll.bounds();
            let export_bounds = window.find("export-log").bounds();
            assert!(window.find("export-log").visible());
            assert!(log_bounds.bottom() <= window_size.height);
            assert!(log_bounds.size.height > px(100.));
            assert!(log_scroll.max_offset().y > px(100.));
            let before = log_scroll.offset().y;
            scroll(window, cx, log_bounds.center(), 60.);
            assert!(log_scroll.offset().y > before);
            assert_eq!(window.find("export-log").bounds(), export_bounds);

            window.click("headset-tab", cx);
            scroll(window, cx, page_margin, -2000.);
            assert!(window.find("export-headset-log").visible());

            window.click("settings-tab", cx);
            scroll(window, cx, page_margin, -2000.);
            assert!(window.find("toggle-multilink").visible());
            assert!(window.find("settings-tab").visible());
        }).unwrap();
    }

    #[gpui_kit::test]
    fn one_adapter_still_opens_the_selector(cx: &mut TestAppContext) {
        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(720.), px(840.)), |_, _| {
            let mut data = App::empty(true);
            data.adapters.push(demo_adapter());
            data.selected = Some(0);
            Dashboard { data, modal: None, page: Page::Local, frame: None, adapter_menu: false, close_blocked: false, log_scroll: ScrollHandle::new() }
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("adapter-select", cx);
        }).unwrap();
        handle.update(cx, |view, _, _| assert!(view.adapter_menu)).unwrap();
    }
}
