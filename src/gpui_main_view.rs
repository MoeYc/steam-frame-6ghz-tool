use gpui_kit::{prelude::*, *};
use gpui_kit::component::{Disableable, Icon, IndexPath, Root, Sizable, TitleBar, button::{Button, ButtonVariants}, checkbox::Checkbox, scroll::{ScrollableElement, ScrollbarMode}};
use gpui_kit::base::{Tab, Tabs};
use gpui_kit::component::select::{Select, SelectEvent, SelectItem, SelectState};
use gpui_kit::component::theme::{Theme, ThemeMode};
use std::sync::Arc;
use windows_sys::Win32::Foundation::ERROR_SERVICE_NEVER_STARTED;

const INK: u32 = 0x1f3445;
const MUTED: u32 = 0x526c7c;
const BORDER: u32 = 0x718c9b;
const ERROR: u32 = 0xb42318;
const WARNING: u32 = 0x8a4b08;
const SUCCESS: u32 = 0x176b43;
const ACCENT: u32 = 0x176b91;

#[derive(Clone, PartialEq, Eq)]
struct AdapterChoice {
    id: String,
    label: SharedString,
}

impl SelectItem for AdapterChoice {
    type Value = String;

    fn title(&self) -> SharedString { self.label.clone() }

    fn value(&self) -> &String { &self.id }
}

struct AdapterSelector {
    choices: Vec<AdapterChoice>,
    state: Entity<SelectState<Vec<AdapterChoice>>>,
}

pub(crate) struct Dashboard {
    data: App,
    modal: Option<MainModal>,
    page: Page,
    frame: Option<Entity<crate::gpui_frame::FrameView>>,
    adapter_selector: Option<AdapterSelector>,
    close_blocked: bool,
    log_scroll: ScrollHandle,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MainModal { SetUs, EnableAuto, DisableAuto, CleanupAuto, UpdateService, ExitDuringExport }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page { Local, Headset, Diagnostics }

impl Dashboard {
    fn new(
        demo: bool, program_log: Option<logs::GuiLog>, directories: logs::GuiDirectories, cx: &mut Context<Self>,
    ) -> Self {
        cx.spawn(async move |this, cx| loop {
            let Some(this) = this.upgrade() else { break };
            let interval = this.update(cx, |view, cx| {
                let changed = view.data.poll_background();
                let watcher_changed = view.poll_watcher_diagnosis(cx);
                let animating = view.page == Page::Local && view.data.refreshing;
                let close_unblocked = view.close_blocked && !view.operations_pending(cx);
                if close_unblocked {
                    view.close_blocked = false;
                }
                if changed || watcher_changed || animating || close_unblocked {
                    cx.notify();
                }
                if animating { Duration::from_millis(16) } else { Duration::from_millis(180) }
            });
            cx.background_executor().timer(interval).await;
        }).detach();
        Self { data: App::new(demo, program_log, directories), modal: None, page: Page::Local, frame: None, adapter_selector: None, close_blocked: false, log_scroll: ScrollHandle::new() }
    }
    fn show_headset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(frame) = &self.frame {
            frame.update(cx, |view, cx| view.show(window, cx));
        } else {
            self.frame = Some(cx.new(|cx| crate::gpui_frame::FrameView::new(
                self.data.demo, self.data.program_log.clone(), self.data.gui_log_directories.active.clone(), window, cx,
            )));
        }
        self.page = Page::Headset;
        self.modal = None;
        cx.notify();
    }
    fn show_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(frame) = &self.frame {
            frame.update(cx, |view, cx| view.hide(window, cx));
        }
        self.page = Page::Local;
        cx.notify();
    }
    fn operations_pending(&self, cx: &Context<Self>) -> bool {
        self.data.receiver.is_some()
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
            frame.update(cx, |view, cx| view.hide(window, cx));
        }
    }
    fn confirmation_blocked(&self, modal: MainModal) -> bool {
        match modal {
            MainModal::SetUs => !self.data.can_set_us(),
            MainModal::EnableAuto | MainModal::DisableAuto | MainModal::CleanupAuto =>
                self.data.receiver.is_some() || self.data.auto_state.is_none_or(|auto| Self::auto_toggle(auto).1 != modal),
            MainModal::UpdateService => self.data.receiver.is_some() || self.data.auto_state.is_none_or(|auto| {
                !auto.needs_update && !auto.needs_repair && !auto.needs_start
            }),
            MainModal::ExitDuringExport => false,
        }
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
        if let Some(failure) = auto.startup_failure {
            let detail = match failure {
                service::StartupFailure::Initialization =>
                    "请在事件查看器的“Windows 日志 → 应用程序”中查看 SteamFrame6GHzAutoApply 事件。",
                service::StartupFailure::Scm(_) =>
                    "请在事件查看器的“Windows 日志 → 系统”中查看 Service Control Manager 事件。",
                service::StartupFailure::WlanDisabled =>
                    "请在 Windows 的“服务”中启用 WLAN AutoConfig（WlanSvc）。",
            };
            return ("启动失败", detail);
        }
        if auto.starting {
            return ("正在启动", "正在初始化自动应用服务。");
        }
        let label = if auto.needs_start {
            "待启动"
        } else if auto.installed && !auto.running && !auto.paused
            && matches!(auto.exit_code, 0 | ERROR_SERVICE_NEVER_STARTED)
        {
            "等待设备触发"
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
    fn set_log_filter(&mut self, filter: Filter, errors_only: bool, cx: &mut Context<Self>) {
        if (self.data.filter, self.data.errors_only) != (filter, errors_only) {
            self.data.filter = filter;
            self.data.errors_only = errors_only;
            self.data.logs_dirty = true;
            self.log_scroll.scroll_to_bottom();
            cx.notify();
        }
    }

    fn auto_toggle(auto: service::State) -> (&'static str, MainModal) {
        if auto.needs_cleanup {
            ("清理残留", MainModal::CleanupAuto)
        } else if auto.installed {
            ("关闭并卸载", MainModal::DisableAuto)
        } else {
            ("开启自动应用", MainModal::EnableAuto)
        }
    }

    fn automation_card(&self, cx: &mut Context<Self>) -> Div {
        let heading = div().flex().items_center().gap_3()
            .child(Self::label("自动应用").text_lg());
        let Some(auto) = self.data.auto_state else {
            let (label, detail, color) = if self.data.auto_error.is_some() {
                ("状态读取失败", "将自动重试。可在运行诊断中查看服务错误。", ERROR)
            } else {
                ("正在读取状态…", "正在查询 Windows 服务，请稍候。", MUTED)
            };
            return Self::card()
                .child(heading
                    .child(Self::label(label).text_color(rgb(color)))
                    .child(div().flex_1())
                    .child(Button::new("toggle-auto").label("开启自动应用").disabled(true)))
                .child(Self::muted(detail));
        };
        let (auto_label, service_detail) = Self::automation_status(auto);
        let service_error_code = match auto.startup_failure {
            Some(service::StartupFailure::Scm(code)) => Some(code),
            None if !matches!(auto.exit_code, 0 | ERROR_SERVICE_NEVER_STARTED) => Some(auto.exit_code),
            _ => None,
        };
        let worker_busy = self.data.receiver.is_some();
        let (auto_button, auto_modal) = Self::auto_toggle(auto);
        let service_update_label = if auto.needs_repair { "修复服务" }
            else if auto.needs_start { "重试启动" }
            else { "更新服务" };
        Self::card()
            .child(heading
                .child(Self::label(auto_label).text_color(rgb(if auto.paused || auto.needs_repair || auto.needs_start || auto.needs_cleanup || auto.startup_failure.is_some() { ERROR } else { INK })))
                .child(div().flex_1())
                .child(Button::new("toggle-auto").label(auto_button).disabled(worker_busy)
                    .on_click(cx.listener(move |this, _, _, cx| { this.modal = Some(auto_modal); cx.notify(); })))
                .when(auto.needs_update || auto.needs_repair || auto.needs_start, |row| row.child(Button::new("update-service").label(service_update_label).primary().disabled(worker_busy)
                    .on_click(cx.listener(|this, _, _, cx| { this.modal = Some(MainModal::UpdateService); cx.notify(); })))))
            .child(Self::muted(service_detail))
            .when_some(service_error_code, |card, code| card.child(Self::muted(format!("Windows 错误码 {code}"))))
            .when(auto.paused, |card| card.child(div().text_color(rgb(ERROR)).child("已暂停，请查看日志。")))
    }

    fn log_panel(&self, cx: &mut Context<Self>) -> Div {
        let log_rows = self.data.visible_rows.iter().map(|&index| {
            let row = &self.data.rows[index];
            let source = row.source.label();
            (format!("{}  {}  {}", ui_log::local_time(&row.time), source, row.text), row.level)
        });
        let filters = crate::gpui_log::filter_tabs("activity-sources")
            .child(crate::gpui_log::filter_tab("all-logs", "全部", self.data.filter == Filter::All)
                .on_click(cx.listener(|this, _, _, cx| this.set_log_filter(Filter::All, this.data.errors_only, cx))))
            .child(crate::gpui_log::filter_tab("app-logs", "程序", self.data.filter == Filter::Program)
                .on_click(cx.listener(|this, _, _, cx| this.set_log_filter(Filter::Program, this.data.errors_only, cx))))
            .child(crate::gpui_log::filter_tab("service-logs", "服务", self.data.filter == Filter::Service)
                .on_click(cx.listener(|this, _, _, cx| this.set_log_filter(Filter::Service, this.data.errors_only, cx))));
        Self::card().min_h(px(0.))
            .child(Self::label("运行记录").text_lg())
            .child(div().flex().items_center().gap_3()
                .child(filters)
                .child(div().flex_1())
                .child(Checkbox::new("errors-only").label("仅错误").small().text_color(rgb(MUTED))
                    .checked(self.data.errors_only)
                    .on_change(cx.listener(|this, checked, _, cx| this.set_log_filter(this.data.filter, *checked, cx))))
                .child(Button::new("export-log").label("导出日志").outline().small().disabled(self.data.export_receiver.is_some())
                    .on_click(cx.listener(|this, _, _, cx| { this.data.save(); cx.notify(); }))))
            .child(crate::gpui_log::pane("log-scroll", &self.log_scroll,
                crate::gpui_log::text("activity-text", log_rows)))
    }
    fn modal_view(&self, cx: &mut Context<Self>) -> Option<Div> {
        let exiting = matches!(self.modal, Some(MainModal::ExitDuringExport));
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
        };
        Some(div().absolute().inset_0().occlude().bg(rgba(0x1f3445b0)).flex().items_center().justify_center()
            .child(Self::card().w(px(470.)).gap_4()
                .child(Self::label(title).text_xl())
                .child(Self::muted(detail))
                .when(blocked, |card| card.child(Self::muted(if matches!(modal, MainModal::SetUs)
                    && self.data.receiver.is_none() {
                    "当前设备状态无法设置，请关闭对话框并刷新设备。"
                } else if self.data.receiver.is_none() {
                    "服务状态已变化或无法读取，请取消后重新确认。"
                } else {
                    "当前操作尚未完成，请稍候再确认。"
                }).id("confirm-wait").test_support()))
                .child(div().flex().gap_2().justify_end()
                    .child(Button::new("cancel-confirm").label("取消")
                        .on_click(cx.listener(|this, _, _, cx| { this.modal = None; cx.notify(); })))
                    .child(Button::new("accept-confirm").label(if exiting { "仍然退出" } else { "确认" }).primary().disabled(blocked)
                        .on_click(cx.listener(|this, _, window, cx| this.confirm(window, cx)))))))
    }

    fn adapter_select(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Select<Vec<AdapterChoice>> {
        let choices: Vec<_> = self.data.adapters.iter().map(|adapter| AdapterChoice {
            id: adapter.id.clone(),
            label: adapter_label(adapter, &self.data.adapters).into(),
        }).collect();
        let selected = self.data.selected.and_then(|index| choices.get(index).map(|choice| (index, &choice.id)));
        let selected_index = selected.map(|(index, _)| IndexPath::new(index));
        let selected_id = selected.map(|(_, id)| id);
        let selector = self.adapter_selector.get_or_insert_with(|| {
            let state = cx.new(|cx| SelectState::new(choices.clone(), selected_index, window, cx).searchable(false));
            cx.subscribe(&state, |this, _, event, cx| {
                let SelectEvent::Confirm(Some(id)) = event else { return };
                if let Some(index) = this.data.adapters.iter().position(|adapter| &adapter.id == id) {
                    this.data.select(Some(index));
                    cx.notify();
                }
            }).detach();
            AdapterSelector { choices: choices.clone(), state }
        });
        let choices_changed = selector.choices != choices;
        if choices_changed || selector.state.read(cx).selected_value() != selected_id {
            selector.state.update(cx, |state, cx| {
                if choices_changed {
                    state.set_items(choices.clone(), window, cx);
                }
                state.set_selected_index(selected_index, window, cx);
            });
            selector.choices = choices;
        }
        Select::new(&selector.state).id("adapter-select").w_full()
            .accessibility_label("Steam Frame USB 适配器")
            .placeholder(if selector.choices.is_empty() { "" } else { "请选择 USB 适配器" })
            .disabled(selector.choices.is_empty() || self.data.receiver.is_some())
    }

    fn local_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let adapter_select = self.adapter_select(window, cx);
        let state = self.data.device_status.as_ref().map(status_summary)
            .unwrap_or_else(|| "国家：—　6 GHz：未读取".into());
        let refresh_angle = if self.data.refreshing {
            (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default().as_millis() % 840) as f32 * std::f32::consts::TAU / 840.0
        } else { 0.0 };
        let notice_color = match self.data.status_level {
            Level::Error => ERROR,
            Level::Warning => WARNING,
            Level::Info if self.data.receiver_status && self.data.device_status.is_some() => SUCCESS,
            Level::Info => MUTED,
        };
        let device = Self::card()
            .child(div().flex().justify_between().items_center()
                .child(Self::label("USB 适配器").text_lg())
                .child(Button::new("refresh").icon(Icon::default().data(include_bytes!("../assets/refresh.svg")).rotate(radians(refresh_angle))).outline()
                    .accessibility_label("刷新设备")
                    .tooltip("刷新设备")
                    .on_click(cx.listener(|this, _, _, cx| { this.data.refresh(); cx.notify(); }))))
            .child(adapter_select)
            .child(div().flex().items_center().gap_3()
                .child(div().flex_1().flex().flex_wrap().items_center().gap_x_3()
                    .child(Self::label(state))
                    .when(self.data.receiver_status, |row| row.child(
                        Self::muted(self.data.status.clone()).text_color(rgb(notice_color)))))
                .child(Button::new("set-us").label("设置 US").primary().flex_shrink_0()
                    .disabled(!self.data.can_set_us())
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.data.can_set_us() { this.modal = Some(MainModal::SetUs); cx.notify(); }
                    }))));
        div().size_full().p_4().flex().flex_col().gap_3()
            .overflow_y_scrollbar().id("local-content")
            .child(device.flex_shrink_0())
            .child(self.automation_card(cx).flex_shrink_0())
            .when(!self.data.receiver_status, |page| page.child(
                Self::muted(self.data.status.clone()).text_color(rgb(notice_color))))
            .child(self.log_panel(cx).min_h(px(300.)).flex_1())
    }
}

impl Render for Dashboard {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.data.rebuild_logs();
        let titlebar = div().w_full().h(px(58.)).flex_shrink_0().bg(rgb(0xffffff))
            .flex().items_center().gap_2()
            .child(div().id("chrome-drag").h_full().flex_1().flex().items_center().gap_3().pl_5()
                .child(img(Arc::new(Image::from_bytes(ImageFormat::Ico, include_bytes!("../assets/icon.ico").to_vec()))).size(px(34.)))
                .child(Self::label(crate::window_title(self.data.demo)).text_lg())
                .child(Self::muted(format!("v{}", env!("CARGO_PKG_VERSION"))))
                .window_control_area(WindowControlArea::Drag))
            .child(Button::new("chrome-minimize").label("−").outline().small().accessibility_label("最小化")
                .on_click(|_, window, _| window.minimize_window()))
            .child(Button::new("chrome-close").label("×").outline().small().accessibility_label("关闭")
                .on_click(cx.listener(|this, _, window, cx| {
                    if this.can_close(window, cx) {
                        window.remove_window();
                    }
                })))
            .child(div().w(px(4.)));
        let tab = |id, label, page| Tab::new(id).selected(self.page == page)
            .px_4().h_full().border_b_2().border_color(rgb(0xffffff)).text_color(rgb(MUTED))
            .styles(|styles| styles.selected(|style| style.border_color(rgb(ACCENT)).text_color(rgb(INK))))
            .hover(|style| style.bg(rgb(0xf0f4f7)))
            .child(label);
        let tabs = Tabs::new("settings-tabs").w_full().h(px(48.)).flex_shrink_0().bg(rgb(0xffffff))
            .border_b_1().border_color(rgb(0xd8e4ea)).px_5().flex().gap_2()
            .child(tab("local-tab", "本机设置", Page::Local).set_position(1, 3)
                .on_click(cx.listener(|this, _, window, cx| this.show_local(window, cx))))
            .child(tab("headset-tab", "头显设置", Page::Headset).set_position(2, 3)
                .on_click(cx.listener(|this, _, window, cx| this.show_headset(window, cx))))
            .child(tab("diagnostics-tab", "运行诊断", Page::Diagnostics).set_position(3, 3)
                .on_click(cx.listener(|this, _, window, cx| this.show_diagnostics(window, cx))));
        let page = match self.page {
            Page::Local => self.local_page(window, cx).into_any_element(),
            Page::Headset => self.frame.as_ref().expect("headset page initialized").clone().into_any_element(),
            Page::Diagnostics => self.diagnostics_page(cx).into_any_element(),
        };
        self.close_blocked = self.close_blocked && self.operations_pending(cx);
        let mut view = div().size_full().relative().bg(rgb(0xf7fafc)).text_color(rgb(INK))
            .flex().flex_col()
            .child(titlebar)
            .when(self.close_blocked, |view| view.child(
                div().id("close-wait").px_5().py_2().bg(rgb(0xe7f4fb))
                    .child(Self::muted("操作正在进行。请等待结果，再关闭窗口。"))
                    .test_support()
            ))
            .child(tabs)
            .child(div().flex_1().min_h(px(0.)).overflow_hidden().child(page));
        if let Some(modal) = self.modal_view(cx) { view = view.child(modal); }
        view
    }
}

pub(crate) fn open(demo: bool, portable_logs: bool, title: &'static str) {
    let directories = logs::GuiDirectories::resolve(portable_logs);
    let (worker, startup_error) = match logs::GuiLog::start(directories.active.clone()) {
        Ok(worker) => (Some(worker), None),
        Err(error) => (None, Some(error.to_string())),
    };
    let logger = worker.as_ref().map(|(log, _)| log.clone());
    gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(move |cx| {
        gpui_kit::init(cx);
        Theme::change(ThemeMode::Light, None, cx);
        let theme = Theme::global_mut(cx);
        let colors = &mut theme.colors;
        colors.button_primary = rgb(ACCENT).into();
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
            titlebar: Some(TitlebarOptions { title: Some(title.into()), ..TitleBar::title_bar_options() }),
            ..TitleBar::window_options()
        };
        cx.open_window(options, |window, cx| {
            let view = cx.new(|cx| {
                let mut view = Dashboard::new(demo, logger, directories, cx);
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
    if let Some((log, worker)) = worker {
        log.record(format!("[{}] 程序正常退出。", backend::timestamp()), logs::GuiSource::Program);
        if let Err(error) = log.finish(worker) {
            rfd::MessageDialog::new()
                .set_title("退出时日志可能未保存完整")
                .set_description(error)
                .set_level(rfd::MessageLevel::Warning)
                .show();
        }
    }
}

#[cfg(test)]
mod interaction_tests {
    use super::{App, Dashboard, Event, MainModal, Page, demo_adapter, mpsc};
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{AppContext, PlatformInput, ScrollDelta, ScrollHandle, ScrollWheelEvent, TestAppContext, point, px, size};
    static UI_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[gpui_kit::test]
    fn only_supported_tabs_are_shown(cx: &mut TestAppContext) {
        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(720.), px(840.)), |_, _| {
            let data = App::empty(true);
            Dashboard { data, modal: None, page: Page::Local, frame: None, adapter_selector: None, close_blocked: false, log_scroll: ScrollHandle::new() }
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            for id in ["language", "create-desktop", "create-start-menu", "remove-start-menu",
                "settings-adapter-select", "read-power", "disable-power",
                "github", "guide-tab", "check-updates", "settings-release", "settings-tab"] {
                assert!(window.try_find(id).is_none(), "{id} must be absent");
            }
            for id in ["local-tab", "headset-tab", "diagnostics-tab"] {
                let element = window.find(id);
                assert!(element.visible(), "{id} must be visible");
                assert!(element.bounds().right() <= px(720.), "{id} extends past the window");
                assert!(element.bounds().bottom() <= px(840.), "{id} extends below the window");
            }
        }).unwrap();
    }

    #[gpui_kit::test]
    fn unknown_service_state_blocks_install_until_a_successful_read(cx: &mut TestAppContext) {
        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(720.), px(840.)), |_, _| {
            let mut data = App::empty(true);
            data.update_auto_state(Err("query failed".into()));
            Dashboard { data, modal: None, page: Page::Local, frame: None, adapter_selector: None, close_blocked: false, log_scroll: ScrollHandle::new() }
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            // GPUI's accessibility snapshot can omit the disabled flag.
            window.click("toggle-auto", cx);
        }).unwrap();
        handle.update(cx, |view, window, cx| {
            assert!(view.modal.is_none());
            assert!(view.data.receiver.is_none());

            // A confirmation opened before the failed read must also be blocked.
            view.modal = Some(MainModal::EnableAuto);
            view.confirm(window, cx);
            assert!(view.data.receiver.is_none());
            view.data.update_auto_state(Ok(crate::service::State { installed: true, ..Default::default() }));
            assert!(view.confirmation_blocked(MainModal::EnableAuto));
            view.modal = None;
            view.data.update_auto_state(Ok(Default::default()));
            cx.notify();
        }).unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            window.click("toggle-auto", cx);
        }).unwrap();
        handle.update(cx, |view, _, _| {
            assert!(matches!(view.modal, Some(MainModal::EnableAuto)));
            assert!(!view.confirmation_blocked(MainModal::EnableAuto));
        }).unwrap();
    }

    #[gpui_kit::test]
    fn orphaned_service_offers_cleanup(cx: &mut TestAppContext) {
        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(720.), px(840.)), |_, _| {
            let mut data = App::empty(true);
            data.auto_state = Some(crate::service::State { needs_cleanup: true, ..Default::default() });
            Dashboard { data, modal: None, page: Page::Local, frame: None, adapter_selector: None, close_blocked: false, log_scroll: ScrollHandle::new() }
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
            Dashboard { data, modal: None, page: Page::Local, frame: None, adapter_selector: None, close_blocked: false, log_scroll: ScrollHandle::new() }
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
    fn startup_failure_is_visible_when_an_installed_service_needs_to_start() {
        let (label, detail) = Dashboard::automation_status(crate::service::State {
            installed: true,
            enabled: true,
            startup_failure: Some(crate::service::StartupFailure::Initialization),
            needs_start: true,
            ..Default::default()
        });
        assert_eq!(label, "启动失败");
        assert!(detail.contains("SteamFrame6GHzAutoApply"));
    }

    #[test]
    fn scm_startup_failure_is_visible_without_an_update_marker() {
        use windows_sys::Win32::Foundation::{ERROR_SERVICE_DEPENDENCY_FAIL, ERROR_SERVICE_NEVER_STARTED};

        let mut auto = crate::service::State {
            installed: true,
            enabled: true,
            exit_code: ERROR_SERVICE_NEVER_STARTED,
            ..Default::default()
        };
        assert_eq!(Dashboard::automation_status(auto).0, "等待设备触发");
        auto.startup_failure = Some(crate::service::StartupFailure::WlanDisabled);
        let (label, detail) = Dashboard::automation_status(auto);
        assert_eq!(label, "启动失败");
        assert!(detail.contains("WlanSvc"));
        auto.startup_failure = Some(crate::service::StartupFailure::Scm(ERROR_SERVICE_DEPENDENCY_FAIL));
        let (label, detail) = Dashboard::automation_status(auto);
        assert_eq!(label, "启动失败");
        assert!(detail.contains("Windows 日志 → 系统"));
    }

    #[test]
    fn cleanly_stopped_automation_service_waits_for_a_device_trigger() {
        let mut auto = crate::service::State {
            installed: true,
            enabled: true,
            ..Default::default()
        };
        assert_eq!(Dashboard::automation_status(auto).0, "等待设备触发");

        auto.running = true;
        assert_eq!(Dashboard::automation_status(auto), ("已开启", "正在处理设备"));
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
            Dashboard { data, modal: Some(MainModal::EnableAuto), page: Page::Local, frame: None, adapter_selector: None, close_blocked: false, log_scroll: ScrollHandle::new() }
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
            Dashboard { data, modal: Some(MainModal::SetUs), page: Page::Local, frame: None, adapter_selector: None, close_blocked: false, log_scroll: ScrollHandle::new() }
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
            Dashboard { data, modal: None, page: Page::Local, frame: None, adapter_selector: None, close_blocked: false, log_scroll: ScrollHandle::new() }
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
            Dashboard { data, modal: None, page: Page::Local, frame: None, adapter_selector: None, close_blocked: false, log_scroll: ScrollHandle::new() }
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
            data: App::empty(true), modal: None, page: Page::Local, frame: None, adapter_selector: None, close_blocked: false, log_scroll: ScrollHandle::new(),
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("headset-tab", cx);
        }).unwrap();
        handle.update(cx, |view, _, _| {
            assert_eq!(view.page, Page::Headset);
            assert!(view.frame.is_some());
        }).unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("diagnostics-tab", cx);
        }).unwrap();
        handle.update(cx, |view, _, _| {
            assert_eq!(view.page, Page::Diagnostics);
            assert!(view.data.diagnostics.refreshing());
        }).unwrap();
    }

    #[gpui_kit::test]
    fn diagnostic_sources_reuse_their_previews_during_rapid_switches(cx: &mut TestAppContext) {
        use crate::diagnostics::Source;
        use gpui_kit::Element;

        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(720.), px(900.)), |_, _| Dashboard {
            data: App::empty(true), modal: None, page: Page::Diagnostics, frame: None,
            adapter_selector: None, close_blocked: false, log_scroll: ScrollHandle::new(),
        });
        let mut ids = std::collections::HashSet::new();
        let mut previews: [[Option<_>; 2]; Source::ALL.len()] = Default::default();
        for pass in 0..3 {
            for source in Source::ALL {
                let index = source as usize;
                for filter in [1, 0] {
                    cx.update_window(handle.into(), |_, window, cx| {
                        window.render_frame(cx);
                        window.click(("diagnostic-source", index), cx);
                        window.render_frame(cx);
                        assert_eq!(window.find(("diagnostic-source", index)).role(), Some(gpui_kit::Role::Tab));
                        assert_eq!(window.find(("diagnostic-source", index)).selected(), Some(true));
                        window.click("diagnostics-issues", cx);
                        window.render_frame(cx);
                    }).unwrap();
                    handle.update(cx, |view, _, _| {
                        assert!(view.data.diagnostics.source == source);
                        assert_eq!(view.data.diagnostics.issues_only, filter == 1);
                        let id = view.data.diagnosis_previews[index][filter].as_ref().unwrap().id().unwrap();
                        if pass == 0 {
                            assert!(ids.insert(id.clone()), "each source and filter needs its own document");
                            previews[index][filter] = Some(id);
                        } else {
                            assert_eq!(previews[index][filter].as_ref(), Some(&id));
                        }
                    }).unwrap();
                }
            }
        }
    }

    #[gpui_kit::test]
    fn diagnostic_log_path_can_be_selected_with_the_mouse(cx: &mut TestAppContext) {
        use crate::diagnostics::{LogView, Source, WatcherResult};
        use gpui_kit::{Modifiers, MouseButton, VisualTestContext};

        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let sample = r"C:\Logs\watcher-test.log";
        let handle = cx.open_window(size(px(720.), px(840.)), |window, cx| {
            let mut data = App::empty(true);
            data.diagnostics.source = Source::Watcher;
            data.diagnostics.watcher = Some(WatcherResult {
                target: "192.0.2.1".into(), checked_at: String::new(), status: "ready".into(),
                view: LogView { latest_file: Some(sample.into()), ..Default::default() },
            });
            let view = cx.new(|_| Dashboard {
                data, modal: None, page: Page::Diagnostics, frame: None,
                adapter_selector: None, close_blocked: false, log_scroll: ScrollHandle::new(),
            });
            gpui_kit::component::Root::new(view, window, cx)
        });
        let mut cx = VisualTestContext::from_window(handle.into(), cx);
        let bounds = cx.update(|window, cx| {
            window.render_frame(cx);
            window.find("diagnostic-path-text").bounds()
        });
        let start = point(bounds.left() + px(1.), bounds.center().y);
        let end = point(bounds.right() - px(1.), bounds.center().y);
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-c" } else { "ctrl-c" });
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(sample));
    }

    #[gpui_kit::test]
    fn short_window_scrolls_local_and_headset_pages_independently_of_the_log(cx: &mut TestAppContext) {
        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let window_size = size(px(640.), px(480.));
        let log_scroll = ScrollHandle::new();
        let handle = cx.open_window(window_size, |_, _| {
            let mut data = App::empty(true);
            for index in 0..100 {
                data.log.push(&format!("test log line {index}"));
            }
            Dashboard { data, modal: None, page: Page::Local, frame: None, adapter_selector: None, close_blocked: false, log_scroll: log_scroll.clone() }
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
        }).unwrap();
    }

    #[gpui_kit::test]
    fn adapter_selector_is_empty_when_disabled_and_opens_with_one_adapter(cx: &mut TestAppContext) {
        let _lock = UI_TEST_LOCK.lock().unwrap();
        cx.update(gpui_kit::init);
        let handle = cx.open_window(size(px(720.), px(840.)), |_, _| Dashboard {
            data: App::empty(true), modal: None, page: Page::Local, frame: None,
            adapter_selector: None, close_blocked: false, log_scroll: ScrollHandle::new(),
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("adapter-select", cx);
            window.render_frame(cx);
            assert_eq!(window.find("adapter-select").expanded(), Some(false));
        }).unwrap();
        handle.update(cx, |view, _, cx| {
            view.data.adapters.push(demo_adapter());
            view.data.selected = Some(0);
            cx.notify();
        }).unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("adapter-select", cx);
            window.render_frame(cx);
            assert_eq!(window.find("adapter-select").expanded(), Some(true));
        }).unwrap();
    }
}
