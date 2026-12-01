//! 设置页：快捷键说明、行为开关、退出入口。

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::Disableable;
use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants};
use gpui_kit::component::switch::Switch;
use gpui_kit::*;

use crate::platform::hotkey;
use crate::theme::*;
use crate::ui::no_drag_div;

/// 带状态的设置页（由 app 调用）。
pub fn render_with_state(
    view: &Entity<crate::ui::app::UiApp>,
    cx: &App,
    pinned: bool,
    hotkey_error: Option<&str>,
    capture_paused: Option<bool>,
    has_history: bool,
    storage_note: Option<&str>,
) -> impl IntoElement {
    let v_pin = view.clone();
    let v_pause = view.clone();
    let v_clear = view.clone();
    let v_exit = view.clone();

    div()
        .id("settings")
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .px(pxu(30.))
        .pt(pxu(32.))
        .pb(pxu(24.))
        .child(header(view, cx))
        .child(div().mt(pxu(16.)).w_full().h(pxu(1.)).bg(c(DIVIDER)))
        .child(
            div()
                .mt(pxu(24.))
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(pxu(20.))
                        .text_color(c(BODY))
                        .child("呼出面板"),
                )
                .child(
                    div()
                        .h(pxu(40.))
                        .px(pxu(16.))
                        .flex()
                        .items_center()
                        .rounded(pxu(10.))
                        .bg(c(SEARCH_BG))
                        .text_size(pxu(17.))
                        .text_color(c(INK))
                        .child(hotkey::LABEL),
                ),
        )
        .children(hotkey_error.map(|error| {
            div()
                .mt(pxu(8.))
                .text_size(pxu(16.))
                .text_color(c(RED))
                .child(error.to_owned())
        }))
        .child(
            div()
                .mt(pxu(24.))
                .flex()
                .flex_col()
                .gap(pxu(8.))
                .child(switch_row(
                    "pin",
                    "窗口置顶（钉住）",
                    pinned,
                    move |cx| {
                        v_pin.update(cx, |this, cx| {
                            this.toggle_pin(cx);
                            cx.notify();
                        });
                    },
                ))
                .children(capture_paused.map(|paused| {
                    switch_row("pause-capture", "暂停剪贴板采集", paused, move |cx| {
                        v_pause.update(cx, |this, cx| this.toggle_capture_pause(cx));
                    })
                })),
        )
        .children(storage_note.map(|note| {
            div()
                .mt(pxu(16.))
                .text_size(pxu(15.))
                .text_color(c(MUTED))
                .child(note.to_owned())
        }))
        .child(div().mt(pxu(20.)).w_full().h(pxu(1.)).bg(c(DIVIDER)))
        .child(
            div()
                .mt(pxu(16.))
                .child(action_row(
                    "clear-history",
                    "清空历史",
                    has_history,
                    cx,
                    move |cx| {
                        v_clear.update(cx, |this, cx| this.clear_history(cx));
                    },
                ))
                .child(action_row("exit", "退出 in-paste", true, cx, move |cx| {
                    v_exit.update(cx, |this, cx| this.exit(cx));
                })),
        )
        .child(
            div()
                .mt_auto()
                .text_size(pxu(15.))
                .text_color(c(MUTED))
                .child("按 Esc 返回列表"),
        )
}

fn header(view: &Entity<crate::ui::app::UiApp>, cx: &App) -> impl IntoElement {
    let v_back = view.clone();
    div()
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(pxu(6.))
                .child(
                    div()
                        .text_size(pxu(24.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(c(INK))
                        .child("设置"),
                )
                .child(
                    div()
                        .text_size(pxu(16.))
                        .text_color(c(MUTED))
                        .child("in-paste · UI 原型 v0.2"),
                ),
        )
        .child(
            no_drag_div("btn-back").child(
                Button::new("button-back")
                    .custom(
                        ButtonCustomVariant::new(cx)
                            .color(c(PILL).into())
                            .foreground(c(BODY).into())
                            .hover(c(SEARCH_BG).into())
                            .active(c(SEARCH_BG).into()),
                    )
                    .icon(IconName::ChevronLeft)
                    .label("返回")
                    .compact()
                    .h(pxu(34.))
                    .px(pxu(14.))
                    .rounded(pxu(9.))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        v_back.update(cx, |this, cx| {
                            this.back_to_list();
                            cx.notify();
                        });
                    }),
            ),
        )
}

fn action_row(
    id: &'static str,
    label: &'static str,
    enabled: bool,
    cx: &App,
    on_click: impl Fn(&mut App) + 'static,
) -> impl IntoElement {
    no_drag_div(id).w_full().child(
        Button::new(id)
            .custom(
                ButtonCustomVariant::new(cx)
                    .color(rgba8(0, 0, 0, 0).into())
                    .foreground(c(RED).into())
                    .hover(c(TILE_NORMAL).into())
                    .active(c(PILL).into()),
            )
            .disabled(!enabled)
            .w_full()
            .h(pxu(52.))
            .px(pxu(0.))
            .rounded(pxu(12.))
            .child(
                div()
                    .w_full()
                    .text_size(pxu(20.))
                    .text_color(c(RED))
                    .child(label),
            )
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                on_click(cx);
            }),
    )
}

fn switch_row(
    id: &str,
    label: &str,
    on: bool,
    on_toggle: impl Fn(&mut App) + 'static,
) -> impl IntoElement {
    let label = label.to_owned();
    let toggle: Rc<dyn Fn(&mut App)> = Rc::new(on_toggle);
    let row_toggle = toggle.clone();
    let switch_toggle = toggle.clone();

    no_drag_div(SharedString::from(format!("switch-{id}")))
        .w_full()
        .h(pxu(52.))
        .flex()
        .items_center()
        .justify_between()
        .pl(pxu(0.))
        .pr(pxu(6.))
        .rounded(pxu(10.))
        .cursor_pointer()
        .hover(|s| s.bg(c(TILE_NORMAL)))
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            row_toggle(cx);
        })
        .child(
            div()
                .text_size(pxu(20.))
                .text_color(c(BODY))
                .child(label.clone()),
        )
        .child(
            Switch::new(SharedString::from(format!("switch-{id}")))
                .checked(on)
                .color(c(ACCENT))
                .accessibility_label(label)
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    switch_toggle(cx);
                }),
        )
}
