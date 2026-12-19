//! One selectable document per log pane; selection, copy and scrolling belong to GPUI Kit.
use crate::ui_log::Level;
use gpui_kit::{base::{InteractiveElementExt, Tab, Tabs, TextView, TextViewStyle, text::TextViewState}, App, AppContext, HighlightStyle, SharedString, StyleRefinement, Styled, rgb};
use std::ops::Range;
use gpui_kit::{Div, ElementId, ParentElement, ScrollHandle, StatefulInteractiveElement, InteractiveElement, div, px};
use gpui_kit::component::scroll::ScrollableElement;

pub fn filter_tabs(id: &'static str) -> Tabs {
    Tabs::new(id).flex().items_center().gap_1().border_b_1().border_color(rgb(0xd8e4ea))
}

pub fn filter_tab(id: impl Into<ElementId>, label: &'static str, selected: bool) -> Tab {
    Tab::new(id).selected(selected).h(px(32.)).px_2().text_sm()
        .border_b_2().border_color(rgb(0xffffff)).text_color(rgb(0x526c7c))
        .styles(|styles| styles.selected(|style| {
            style.border_color(rgb(0x176b91)).text_color(rgb(0x176b91)).bg(rgb(0xe7f4fb))
        }))
        .hover(|style| style.bg(rgb(0xf0f4f7)))
        .child(label)
}

pub fn pane(id: &'static str, scroll: &ScrollHandle, content: TextView) -> Div {
    // Check the previous layout, then let GPUI apply the new bottom during layout.
    // A fresh or non-scrollable pane has both offsets at zero.
    if scroll.offset().y + scroll.max_offset().y <= px(0.5) {
        scroll.scroll_to_bottom();
    }
    // The native scrollbar overlays the fixed viewport, not its translated content.
    let wheel_scroll = scroll.clone();
    div().relative().min_h(px(0.)).flex_1().overflow_hidden()
        .rounded_md().border_1().border_color(rgb(0x718c9b)).bg(rgb(0xffffff))
        .child(div().id(id).absolute().inset_0().pl_2().pr_4()
            .overflow_y_scroll().lock_scroll_axis().track_scroll(scroll)
            .on_scroll_wheel(move |_, _, cx| {
                // GPUI updates the log offset before this listener runs.
                // Consume wheel events within the log's range and let them reach the page at either end.
                let offset = wheel_scroll.offset().y;
                if offset < px(0.) && offset > -wheel_scroll.max_offset().y {
                    cx.stop_propagation();
                }
            })
            .child(content))
        .vertical_scrollbar(scroll)
}

struct LogDocument {
    source: SharedString,
    body: Range<usize>,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
}

fn document(rows: impl IntoIterator<Item = (impl AsRef<str>, Level)>) -> LogDocument {
    let mut text = String::new();
    let mut highlights = Vec::new();
    for (line, level) in rows {
        let start = text.len();
        let line = line.as_ref();
        if line.contains('\r') {
            text.push_str(&line.replace("\r\n", "\n").replace('\r', "\n"));
        } else {
            text.push_str(line);
        }
        let color = match level {
            Level::Info => None,
            Level::Warning => Some(rgb(0x916000).into()),
            Level::Error => Some(rgb(0xb42318).into()),
        };
        if let Some(color) = color.filter(|_| text.len() > start) {
            highlights.push((start..text.len(), HighlightStyle { color: Some(color), ..Default::default() }));
        }
        text.push('\n');
    }
    // Fence literal log text, including arbitrary commands and markup, without interpreting it.
    let fence = "~".repeat(text.split(|c| c != '~').map(str::len).max().unwrap_or(0).max(2) + 1);
    let start = fence.len() + 1;
    let body = start..start + text.strip_suffix('\n').unwrap_or(&text).len();
    LogDocument { source: format!("{fence}\n{text}{fence}").into(), body, highlights }
}

fn style(view: TextView, document: LogDocument) -> TextView {
    view
        .selectable(true)
        .selection_format(gpui_kit::base::text::SelectionFormat::Plain)
        .style(TextViewStyle::default()
            .with_foreground(rgb(0x1f3445).into())
            .with_code_background(rgb(0xffffff).into())
            .with_code_block(StyleRefinement::default().p_0().text_sm()))
        .code_block_highlighter(move |block| {
            // TextView can render the previous block while it parses a long replacement.
            // These byte offsets are only valid for the text they were computed from.
            if block.code().as_ref() == &document.source[document.body.clone()] {
                document.highlights.clone()
            } else {
                Vec::new()
            }
        })
}

pub fn text(id: &'static str, rows: impl IntoIterator<Item = (impl AsRef<str>, Level)>) -> TextView {
    let document = document(rows);
    style(TextView::markdown(id, document.source.clone()), document)
}

pub fn retained_text(cx: &mut App, rows: impl IntoIterator<Item = (impl AsRef<str>, Level)>) -> TextView {
    let document = document(rows);
    let state = cx.new(|cx| TextViewState::markdown(&document.source, cx));
    style(TextView::new(&state), document)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{AppContext, TestAppContext};
    #[test]
    fn logs_are_literal_and_severity_highlights_use_utf8_bytes() {
        let LogDocument { source, body, highlights } = document([
            ("<tag> ~~~ `command`", Level::Info),
            ("[WARN] 警告", Level::Warning),
            ("[ERROR] 错误", Level::Error),
        ]);
        assert!(source.starts_with("~~~~\n<tag> ~~~ `command`\n"));
        let body = &source[body];
        assert_eq!(highlights.len(), 2);
        assert_eq!(&body[highlights[0].0.clone()], "[WARN] 警告");
        assert_eq!(highlights[0].1.color, Some(rgb(0x916000).into()));
        assert_eq!(&body[highlights[1].0.clone()], "[ERROR] 错误");
        assert_eq!(highlights[1].1.color, Some(rgb(0xb42318).into()));
    }

    #[gpui_kit::test]
    fn select_all_preserves_multiline_plain_text(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            let document = document([("first <&>", Level::Info), ("[ERROR] 中文", Level::Error)]);
            let state = cx.new(|cx| gpui_kit::base::text::TextViewState::markdown(&document.source, cx)
                .selection_format(gpui_kit::base::text::SelectionFormat::Plain));
            state.update(cx, |state, cx| {
                state.select_all(cx);
                assert_eq!(state.selected_text().trim_end(), "first <&>\n[ERROR] 中文");
            });
        });
    }

    #[gpui_kit::test]
    fn keyboard_select_all_and_copy(cx: &mut TestAppContext) {
        use gpui_kit::{Context, IntoElement, Modifiers, MouseButton, ParentElement, Render, Window, div, point, px};
        struct Pane;
        impl Render for Pane {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(gpui_kit::base::TextSelectionLayer)
                    .child(super::text("test-log", [("first <&>", Level::Info), ("[ERROR] 中文", Level::Error)]))
            }
        }
        cx.update(gpui_kit::init);
        let (_, cx) = cx.add_window_view(|_, _| Pane);
        cx.update(|window, cx| { let _ = window.draw(cx); });
        cx.simulate_mouse_down(point(px(12.), px(8.)), MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(point(px(12.), px(8.)), MouseButton::Left, Modifiers::default());
        let copy_all = if cfg!(target_os = "macos") { "cmd-a cmd-c" } else { "ctrl-a ctrl-c" };
        cx.simulate_keystrokes(copy_all);
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).unwrap(), "first <&>\n[ERROR] 中文");
    }

    #[gpui_kit::test]
    fn long_log_replacement_uses_highlights_for_the_parsed_text(cx: &mut TestAppContext) {
        use gpui_kit::{Context, IntoElement, Modifiers, MouseButton, ParentElement, Render, Window, div, point};

        struct Pane(bool);

        impl Render for Pane {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let rows = if self.0 {
                    // Force a background parse. The first highlight ends inside "中" in the old block.
                    let mut rows = vec![("X", Level::Warning)];
                    rows.extend(std::iter::repeat_n(("replacement log entry", Level::Info), 300));
                    rows
                } else {
                    vec![("中文", Level::Info)]
                };
                div().size_full().child(gpui_kit::base::TextSelectionLayer)
                    .child(super::text("switching-log", rows))
            }
        }

        cx.update(gpui_kit::init);
        let (pane, cx) = cx.add_window_view(|_, _| Pane(false));
        cx.update(|window, cx| { let _ = window.draw(cx); });
        cx.update(|window, cx| {
            pane.update(cx, |pane, cx| {
                pane.0 = true;
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| { let _ = window.draw(cx); });
        cx.simulate_mouse_down(point(px(8.), px(8.)), MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(point(px(8.), px(8.)), MouseButton::Left, Modifiers::default());
        let copy_all = if cfg!(target_os = "macos") { "cmd-a cmd-c" } else { "ctrl-a ctrl-c" };
        cx.simulate_keystrokes(copy_all);
        let copied = cx.read_from_clipboard().and_then(|item| item.text()).unwrap();
        assert!(copied.starts_with("X\nreplacement log entry\n"));
        assert_eq!(copied.lines().count(), 301);
    }

    #[gpui_kit::test]
    fn log_scroll_follows_new_entries_only_at_the_bottom(cx: &mut TestAppContext) {
        use gpui_kit::{Context, IntoElement, Modifiers, MouseButton, Render, Window, point};
        struct Pane {
            scroll: ScrollHandle,
            line_count: usize,
        }
        impl Render for Pane {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().w(px(300.)).h(px(200.)).flex().flex_col()
                    .child(super::pane("test-scroll", &self.scroll,
                        super::text("long-log", (0..self.line_count).map(|i| {
                            (format!("line {i}: log content long enough to use background parsing"), Level::Info)
                        }))))
            }
        }
        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::component::Theme::set_scrollbar_mode(gpui_kit::component::scroll::ScrollbarMode::Always, cx);
        });
        let scroll = ScrollHandle::new();
        let (pane, cx) = cx.add_window_view(|_, _| Pane { scroll: scroll.clone(), line_count: 100 });
        cx.update(|window, cx| { let _ = window.draw(cx); });
        cx.run_until_parked();
        cx.update(|window, cx| { let _ = window.draw(cx); });
        assert!(scroll.max_offset().y > px(200.));
        let bounds = cx.debug_bounds("scrollbar-overlay").expect("native scrollbar layer");
        assert_eq!(bounds.size.height, px(198.));
        assert_eq!(bounds.size.width, px(298.));
        let first_bottom = scroll.max_offset().y;
        assert_eq!(scroll.offset().y, -first_bottom, "first draw must show the latest logs");
        let append = |pane: &gpui_kit::Entity<Pane>, cx: &mut gpui_kit::VisualTestContext| {
            cx.update(|window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.line_count += 20;
                    cx.notify();
                });
                let _ = window.draw(cx);
            });
            cx.run_until_parked();
            cx.update(|window, cx| { let _ = window.draw(cx); });
        };
        append(&pane, cx);
        assert!(scroll.max_offset().y > first_bottom);
        assert_eq!(scroll.offset().y, -scroll.max_offset().y, "following continues after append");

        scroll.set_offset(point(px(0.), px(0.)));
        cx.update(|window, cx| { let _ = window.draw(cx); });
        cx.simulate_mouse_move(point(px(292.), px(10.)), None, Modifiers::default());
        cx.simulate_mouse_down(point(px(292.), px(10.)), MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(point(px(292.), px(150.)), Some(MouseButton::Left), Modifiers::default());
        cx.simulate_mouse_up(point(px(292.), px(150.)), MouseButton::Left, Modifiers::default());
        cx.update(|window, cx| { let _ = window.draw(cx); });
        assert!(scroll.offset().y < px(-1.), "dragging the thumb down must advance through the log");
        assert_eq!(cx.debug_bounds("scrollbar-overlay").unwrap(), bounds);
        let lower_offset = scroll.offset().y;
        cx.simulate_mouse_down(point(px(292.), px(150.)), MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(point(px(292.), px(10.)), Some(MouseButton::Left), Modifiers::default());
        cx.simulate_mouse_up(point(px(292.), px(10.)), MouseButton::Left, Modifiers::default());
        cx.update(|window, cx| { let _ = window.draw(cx); });
        assert!(scroll.offset().y > lower_offset, "dragging up must return toward earlier log entries: before {lower_offset:?}, after {:?}", scroll.offset());
        let history_offset = scroll.offset();
        let old_max = scroll.max_offset().y;
        append(&pane, cx);
        assert!(scroll.max_offset().y > old_max);
        assert_eq!(scroll.offset(), history_offset, "appending must preserve the reader's position");

        scroll.set_offset(point(px(0.), -scroll.max_offset().y));
        append(&pane, cx);
        assert_eq!(scroll.offset().y, -scroll.max_offset().y, "following resumes at the bottom");
        assert_eq!(cx.debug_bounds("scrollbar-overlay").unwrap(), bounds);
    }
}
