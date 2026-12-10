//! One selectable document per log pane; selection, copy and scrolling belong to GPUI Kit.
use crate::ui_log::Level;
use gpui_kit::{base::{InteractiveElementExt, TextView, TextViewStyle}, HighlightStyle, StyleRefinement, Styled, rgb};
use std::ops::Range;
use gpui_kit::{Div, ParentElement, ScrollHandle, StatefulInteractiveElement, InteractiveElement, div, px};
use gpui_kit::component::scroll::ScrollableElement;

pub fn pane(id: &'static str, scroll: &ScrollHandle, content: TextView) -> Div {
    // Check the previous layout, then let GPUI apply the new bottom during layout.
    // A fresh or non-scrollable pane has both offsets at zero.
    if scroll.offset().y + scroll.max_offset().y <= px(0.5) {
        scroll.scroll_to_bottom();
    }
    // The native scrollbar overlays the fixed viewport, not its translated content.
    let wheel_scroll = scroll.clone();
    div().relative().min_h(px(0.)).flex_1().overflow_hidden()
        .child(div().id(id).absolute().inset_0().pr_3()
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

fn document(rows: impl IntoIterator<Item = (impl AsRef<str>, Level)>) -> (String, Vec<(Range<usize>, HighlightStyle)>) {
    let mut text = String::new();
    let mut highlights = Vec::new();
    for (line, level) in rows {
        let start = text.len();
        text.push_str(line.as_ref());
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
    (format!("{fence}\n{text}{fence}"), highlights)
}

pub fn text(id: &'static str, rows: impl IntoIterator<Item = (impl AsRef<str>, Level)>) -> TextView {
    let (source, highlights) = document(rows);
    TextView::markdown(id, source)
        .selectable(true)
        .selection_format(gpui_kit::base::text::SelectionFormat::Plain)
        .style(TextViewStyle::default()
            .with_foreground(rgb(0x1f3445).into())
            .with_code_background(rgb(0xffffff).into())
            .with_code_block(StyleRefinement::default().p_0().text_sm()))
        .code_block_highlighter(move |_| highlights.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{AppContext, TestAppContext};
    #[test]
    fn logs_are_literal_and_severity_highlights_use_utf8_bytes() {
        let (source, highlights) = document([
            ("<tag> ~~~ `command`", Level::Info),
            ("[WARN] 警告", Level::Warning),
            ("[ERROR] 错误", Level::Error),
        ]);
        assert!(source.starts_with("~~~~\n<tag> ~~~ `command`\n"));
        let body = source.strip_prefix("~~~~\n").unwrap();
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
            let (source, _) = document([("first <&>", Level::Info), ("[ERROR] 中文", Level::Error)]);
            let state = cx.new(|cx| gpui_kit::base::text::TextViewState::markdown(&source, cx)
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
        assert_eq!(bounds.size.height, px(200.));
        assert_eq!(bounds.size.width, px(300.));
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
