use crate::diagnostics::{self, Source as DiagnosticSource};

impl Dashboard {
    fn show_diagnostics(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_headset_secrets(window, cx);
        self.modal = None;
        self.enter_diagnostics();
        cx.notify();
    }

    fn enter_diagnostics(&mut self) {
        self.page = Page::Diagnostics;
        self.data.refresh_diagnostics();
    }

    fn poll_watcher_diagnosis(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(frame) = self.frame.as_ref().filter(|frame| frame.read(cx).diagnosis_ready()) else {
            return false;
        };
        let Some(result) = frame.update(cx, |view, _| view.take_diagnosis()) else {
            return false;
        };
        self.apply_watcher_diagnosis(result);
        true
    }

    fn apply_watcher_diagnosis(&mut self, result: Result<diagnostics::WatcherResult, String>) {
        if self.page == Page::Headset {
            self.enter_diagnostics();
        }
        let diagnostics = &mut self.data.diagnostics;
        match result {
            Ok(snapshot) => {
                diagnostics.watcher = Some(snapshot);
                diagnostics.watcher_error = None;
                self.data.diagnosis_previews[DiagnosticSource::Watcher as usize] = Default::default();
            }
            Err(error) => diagnostics.watcher_error = Some(error),
        }
        if self.page == Page::Diagnostics && diagnostics.source != DiagnosticSource::Watcher {
            diagnostics.source = DiagnosticSource::Watcher;
            self.data.diagnosis_scroll.scroll_to_bottom();
        }
    }

    fn diagnostic_status(&self, source: DiagnosticSource, cx: &Context<Self>) -> String {
        match source {
            DiagnosticSource::Program => {
                let writer = match &self.data.writer_error {
                    Some(error) => format!("日志写入异常：{error}"),
                    None if self.data.program_log.is_none() => "日志写入器不可用".into(),
                    None => "日志写入器已启动".into(),
                };
                format!("版本 {} · 程序正在运行 · {writer}。程序日志含操作汇总。", env!("CARGO_PKG_VERSION"))
            }
            DiagnosticSource::Receiver => {
                self.data.device_status.as_ref().map_or_else(|| {
                    format!("发现 {} 个接收器 · {}", self.data.adapters.len(), self.data.status)
                }, |status| format!("发现 {} 个接收器 · {}", self.data.adapters.len(), status_summary(status)))
            }
            DiagnosticSource::WindowsService => {
                if let Some(state) = self.data.auto_state {
                    let (label, detail) = Self::automation_status(state);
                    let mut status = if state.installed || state.needs_cleanup {
                        format!("{label} · {detail}")
                    } else {
                        "当前未安装 Windows 自启服务。曾安装时留下的日志仍可查看。".into()
                    };
                    if state.paused { status.push_str(" · 自动应用已暂停"); }
                    if !matches!(state.exit_code, 0 | ERROR_SERVICE_NEVER_STARTED) {
                        status.push_str(&format!(" · Windows 错误码 {}", state.exit_code));
                    }
                    status
                } else {
                    self.data.auto_error.clone().unwrap_or_else(|| "正在确认 Windows 自启服务状态…".into())
                }
            }
            DiagnosticSource::Headset => {
                let frame = self.frame.as_ref().map(|frame| frame.read(cx));
                if frame.is_some_and(crate::gpui_frame::FrameView::operation_pending) {
                    "正在处理头显操作…".into()
                } else {
                    frame.and_then(crate::gpui_frame::FrameView::setup_result)
                        .map_or_else(|| "本机记录的头显操作历史。实时状态可在 SteamOS 自启脚本中读取。".into(),
                            |result| format!("本次最后一次头显设置 · {}", result.message()))
                }
            }
            DiagnosticSource::Watcher => self.data.diagnostics.watcher.as_ref().map_or_else(|| {
                if self.data.diagnostics.view().history.raw.is_empty() {
                    "请先通过 SSH 连接头显。".into()
                } else {
                    "显示最近保存的本地快照。连接头显后可刷新状态和日志。".into()
                }
            }, |result| {
                let prefix = if self.data.diagnostics.watcher_error.is_some() { "上次成功读取 · " } else { "" };
                format!("{prefix}头显 {} · {}\n{}", result.target, ui_log::local_time(&result.checked_at), result.status)
            }),
        }
    }

    fn diagnostics_page(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let state = &self.data.diagnostics;
        let source = state.source;
        let view = state.view();
        let history = &view.history;
        let scroll = &self.data.diagnosis_scroll;
        let status = self.diagnostic_status(source, cx);
        let sources = crate::gpui_log::filter_tabs("diagnostic-sources").flex_wrap()
            .children(DiagnosticSource::ALL.into_iter().enumerate().map(|(index, item)| {
                crate::gpui_log::filter_tab(("diagnostic-source", index), item.label(), item == source)
                    .set_position(index + 1, DiagnosticSource::ALL.len())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.data.diagnostics.source != item {
                            this.data.diagnostics.source = item;
                            this.data.diagnosis_scroll.scroll_to_bottom();
                        }
                        this.data.diagnostics.action_error = None;
                        cx.notify();
                    }))
            }));
        let lines = if state.issues_only { &history.issues } else { &history.raw };
        // Retain an independent parsed document for each source and filter across switches.
        let preview = self.data.diagnosis_previews[source as usize][usize::from(state.issues_only)]
            .get_or_insert_with(|| crate::gpui_log::retained_text(cx, lines.iter().map(|line| {
                (line.as_str(), diagnostics::severity(line))
            })))
            .clone();
        let summary = if state.refreshing() {
            "正在读取本地日志".into()
        } else if history.raw.is_empty() {
            "暂无可预览的日志".into()
        } else if history.errors == 0 && history.warnings == 0 {
            "已读日志中未发现匹配的错误或警告".into()
        } else {
            format!("已读日志中识别到 {} 条错误、{} 条警告", history.errors, history.warnings)
        };
        let opening = state.opening_directory();
        let logs_panel = Self::card().min_h(px(280.)).flex_1()
            .child(div().flex().flex_wrap().items_center().gap_2()
                .child(Self::label("日志预览").text_lg().flex_1())
                .when(source == DiagnosticSource::WindowsService, |row| row
                    .child(Button::new("diagnostics-export").label("导出程序和服务日志").small().outline()
                        .disabled(self.data.export_receiver.is_some())
                        .on_click(cx.listener(|this, _, _, cx| { this.data.save(); cx.notify(); }))))
                .child(Checkbox::new("diagnostics-issues").label("只看异常").small()
                    .checked(state.issues_only)
                    .on_change(cx.listener(|this, checked, _, cx| this.set_diagnostic_filter(*checked, cx))))
                .child(Button::new("diagnostics-folder")
                    .label(if opening { "正在打开日志…" } else { "在资源管理器中打开" }).small().outline()
                    .disabled(view.directory.is_none() || opening)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.data.diagnostics.open_directory(None);
                        cx.notify();
                    }))))
            .child(Self::muted(format!("{summary}（预览最多显示最近 1,000 行、256 KiB）")))
            .children(history.notes.iter().map(|note| Self::muted(note.clone()).text_color(rgb(0x8a4b08))))
            .when(source == DiagnosticSource::WindowsService, |panel| panel
                .when_some(self.data.export_notice.as_ref(), |panel, (message, level)| {
                    panel.child(Self::muted(message.clone())
                        .when(*level == Level::Error, |text| text.text_color(rgb(ERROR)))
                        .when(*level == Level::Warning, |text| text.text_color(rgb(0x8a4b08))))
                }))
            .when_some(state.action_error.as_ref(), |panel, error| panel.child(Self::muted(error.clone()).text_color(rgb(ERROR))))
            .child(div().flex().items_start().gap_1()
                .child(Self::muted("日志文件：").flex_shrink_0())
                .child(div().id("diagnostic-path-text").test_support().flex_1().min_w(px(0.))
                    .child(crate::gpui_log::text("diagnostic-log-path", [
                        (view.latest_file.as_ref().map_or_else(|| "—".into(), |path| path.display().to_string()), Level::Info),
                    ]))))
            .when(source != DiagnosticSource::WindowsService, |panel| panel
                .children(state.legacy_directories().iter().enumerate().map(|(index, dir)| {
                    let location = dir.clone();
                    Button::new(("diagnostic-legacy-folder", index)).small().outline()
                        .label(format!("打开旧日志目录：{}", dir.display()))
                        .disabled(opening)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.data.diagnostics.open_directory(Some(&location));
                            cx.notify();
                        }))
                })))
            .child(crate::gpui_log::pane("diagnostics-log-scroll", scroll, preview));
        div().size_full().p_4().flex().flex_col().gap_3().overflow_y_scrollbar().id("diagnostics-content")
            .child(Self::card().flex_shrink_0()
                .child(div().flex().items_center().justify_between().gap_2()
                    .child(Self::label("运行诊断").text_lg())
                    .child(Button::new("refresh-diagnostics").label("刷新本地日志").small().disabled(state.refreshing())
                        .on_click(cx.listener(|this, _, _, cx| { this.data.refresh_diagnostics(); cx.notify(); }))))
                .child(sources)
                .child(Self::label(status))
                .when(self.data.demo, |card| card.child(Self::muted("演示模式 · 日志与状态为示例。")))
                .when(source == DiagnosticSource::Receiver, |card| card.child(
                    Button::new("diagnostics-refresh-receiver").label("刷新接收器状态").small()
                        .disabled(self.data.receiver.is_some())
                        .on_click(cx.listener(|this, _, _, cx| { this.data.refresh(); cx.notify(); }))))
                .when(source == DiagnosticSource::Watcher, |card| card
                    .when_some(state.watcher_error.as_ref(), |card, error| card.child(Self::muted(error.clone()).text_color(rgb(ERROR))))
                    .child(Self::muted("在头显设置中填写 SSH 信息，选择「诊断自启服务状态」。"))
                    .child(Button::new("diagnostics-connect-headset").label("连接Steam Frame").small()
                        .disabled(self.data.demo)
                        .on_click(cx.listener(|this, _, window, cx| this.show_headset(window, cx))))))
            .child(logs_panel)
    }

    fn set_diagnostic_filter(&mut self, issues_only: bool, cx: &mut Context<Self>) {
        if self.data.diagnostics.issues_only != issues_only {
            self.data.diagnostics.issues_only = issues_only;
            self.data.diagnosis_scroll.scroll_to_bottom();
            cx.notify();
        }
    }
}
