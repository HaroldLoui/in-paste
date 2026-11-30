//! 列表行：图标块/图片缩略图、标题、meta、选中或悬停时的三个操作按钮。

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::core::{Content, Item, Kind};
use crate::theme::*;
use crate::ui::{icons, no_drag_div};

pub fn height(index: usize) -> f32 {
    if index == 0 { ROW0_H } else { ROW_H }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RowAction {
    Copy,
    Pin,
    Delete,
}

/// `pos` 用于布局与 hover，操作绑定稳定的记录 ID。
pub fn render(
    view: &Entity<crate::ui::app::UiApp>,
    pos: usize,
    item: &Item,
    image: Option<Arc<gpui_kit::Image>>,
    selected: bool,
    hovered: bool,
) -> impl IntoElement {
    let is_pdf = item.is_pdf();
    let tile_bg = if selected {
        TILE_SELECTED
    } else if is_pdf {
        TILE_PDF
    } else {
        TILE_NORMAL
    };
    let id = item.id;

    let v_select = view.clone();
    let v_hover = view.clone();
    let v_copy = view.clone();
    let v_pin = view.clone();
    let v_del = view.clone();
    let pinned = item.pinned;
    let show_actions = selected || hovered;

    no_drag_div(SharedString::from(format!("row-{pos}")))
        .w_full()
        .h(px(height(pos) - 1.))
        .flex()
        .items_center()
        .gap(pxu(14.))
        .px(pxu(12.))
        .rounded(pxu(14.))
        .when(selected, |d| d.bg(c(SELECT)))
        .hover(|s| s.bg(c(SELECT)))
        .cursor_pointer()
        .on_hover(move |is_hovered, _, cx| {
            v_hover.update(cx, |this, cx| {
                if *is_hovered {
                    this.hovered = Some(pos);
                } else if this.hovered == Some(pos) {
                    this.hovered = None;
                }
                cx.notify();
            });
        })
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            v_select.update(cx, |this, cx| {
                this.on_row_select(id, window, cx);
            });
        })
        .child(
            div()
                .id(SharedString::from(format!("tile-{pos}")))
                .size(px(TILE))
                .rounded(pxu(15.))
                .bg(c(tile_bg))
                .overflow_hidden()
                .flex()
                .items_center()
                .justify_center()
                .child(tile_content(item, image)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(pxu(4.))
                .child(
                    div()
                        .w_full()
                        .truncate()
                        .text_size(pxu(20.))
                        .text_color(c(INK))
                        .child(item.title.clone()),
                )
                .child(
                    div()
                        .flex()
                        .gap(pxu(8.))
                        .text_size(pxu(17.))
                        .text_color(c(MUTED))
                        .child(item.meta()),
                ),
        )
        .when(pinned, |d| {
            d.child(icons::icon_colored(IconName::Pin, 16., ACCENT))
        })
        .when(show_actions, |d| {
            d.child(
                div()
                    .flex()
                    .gap(pxu(6.))
                    .child(action_btn("copy", IconName::Copy, NAVY, move |cx| {
                        v_copy.update(cx, |this, cx| {
                            this.on_row_action(id, RowAction::Copy, cx);
                        });
                    }))
                    .child(action_btn(
                        "pin",
                        IconName::Pin,
                        if pinned { ACCENT } else { NAVY },
                        move |cx| {
                            v_pin.update(cx, |this, cx| {
                                this.on_row_action(id, RowAction::Pin, cx);
                            });
                        },
                    ))
                    .child(action_btn("del", IconName::Trash, RED, move |cx| {
                        v_del.update(cx, |this, cx| {
                            this.on_row_action(id, RowAction::Delete, cx);
                        });
                    })),
            )
        })
}

fn tile_content(item: &Item, image: Option<Arc<gpui_kit::Image>>) -> impl IntoElement {
    match &item.content {
        Content::Text(_) => match item.kind {
            Kind::Link => icons::icon_colored(IconName::Link, 28., NAVY).into_any_element(),
            _ => icons::icon_colored(IconName::FileText, 28., NAVY).into_any_element(),
        },
        Content::Files(_) => {
            if item.is_pdf() {
                icons::icon_colored(IconName::FileText, 28., RED).into_any_element()
            } else {
                icons::icon_colored(IconName::File, 28., NAVY).into_any_element()
            }
        }
        Content::Image(_) => match image {
            Some(gpui_img) => img(gpui_img)
                .size_full()
                .object_fit(ObjectFit::Cover)
                .with_fallback(|| {
                    icons::icon_colored(IconName::Image, 28., NAVY).into_any_element()
                })
                .into_any_element(),
            None => icons::icon_colored(IconName::Image, 28., NAVY).into_any_element(),
        },
    }
}

fn action_btn(
    id: &str,
    name: IconName,
    color: Tup,
    on_click: impl Fn(&mut App) + 'static,
) -> impl IntoElement {
    no_drag_div(SharedString::from(format!("rowbtn-{id}")))
        .size(px(HOVER_BTN))
        .flex()
        .items_center()
        .justify_center()
        .rounded(pxu(8.))
        .bg(ca((255, 255, 255), 160))
        .cursor_pointer()
        .hover(|s| s.bg(rgb8(255, 255, 255)))
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            on_click(cx);
        })
        .child(icons::icon_colored(name, 16., color))
}
