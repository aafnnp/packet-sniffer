//! WebSocket 帧断点页：暂停中的客户端→服务端消息的编辑与决定。

use common::types::WsInterceptDecision;
use nsh_base::editor::editor;
use nsh_core::{
    element::{FontWeight, input},
    geometry::px,
    prelude::*,
};

use crate::theme::{colors, radius};
use crate::ui::icons::{IconName, icon};
use crate::ui::widgets::{Ctx, accent_button, icon_button, subtle_button};

pub fn ws_frame_page(ctx: Ctx) -> impl IntoElement {
    view()
        .flex_1()
        .w_full()
        .h_full()
        .min_h(px(0.0))
        .flex_col()
        .bg(colors::WINDOW)
        .child(header_bar(ctx))
        .child(body(ctx))
}

fn header_bar(ctx: Ctx) -> impl IntoElement {
    let close = { move || ctx.act(|m| m.close_ws_frame()) };
    view()
        .h(px(44.0))
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .px(px(14.0))
        .bg(colors::CHROME)
        .border_b_1()
        .border_b_color(colors::BORDER)
        .child(icon_button(
            IconName::ChevronLeft,
            "返回",
            colors::MUTED,
            close,
        ))
        .child(
            text("WebSocket 帧")
                .text_size(px(16.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors::TEXT),
        )
        .child(view().flex_1())
        .child(
            text(move || {
                ctx.read(|m| {
                    m.ws_frame_position()
                        .map_or_else(String::new, |(index, total)| {
                            format!("{index} / {total} 暂停消息")
                        })
                })
            })
            .text_size(px(11.0))
            .text_color(colors::ORANGE),
        )
        .child(
            when(
                move || ctx.read(|m| m.ws_frame_position().is_some_and(|(_, total)| total > 1)),
                move || {
                    subtle_button("下一条", move || ctx.act(|m| m.next_pending_ws())).into_element()
                },
            )
            .otherwise(view),
        )
}

fn body(ctx: Ctx) -> impl IntoElement {
    view()
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .items_center()
        .child(
            view()
                .w_full()
                .max_w(px(760.0))
                .flex_1()
                .min_h(px(0.0))
                .flex_col()
                .py(px(12.0))
                .gap(px(8.0))
                .child(stale_strip(ctx))
                .child(meta_row(ctx))
                .child(payload_editor(ctx))
                .child(replay_section(ctx))
                .child(footer(ctx)),
        )
}

fn stale_strip(ctx: Ctx) -> impl IntoElement {
    view().child(
        when(
            move || ctx.read(|m| m.ws_frame_stale()),
            move || {
                view()
                    .w_full()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .p(px(8.0))
                    .rounded(px(radius::CONTROL))
                    .bg(colors::ORANGE.opacity(0.14))
                    .child(icon(IconName::Info, 14.0, colors::ORANGE))
                    .child(
                        text("已超时，原消息已转发")
                            .flex_1()
                            .text_size(px(11.0))
                            .text_color(colors::ORANGE),
                    )
                    .into_element()
            },
        )
        .otherwise(view),
    )
}

fn meta_row(ctx: Ctx) -> impl IntoElement {
    view()
        .w_full()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .child(
            text(move || {
                ctx.read(|m| match m.ws_frame_snapshot() {
                    Some(snapshot) => format!(
                        "客户端 → 服务端 · {} 帧 · 连接 {}",
                        opcode_label(snapshot.frame.opcode),
                        snapshot.connection_id
                    ),
                    None => String::new(),
                })
            })
            .text_size(px(11.0))
            .font_family(crate::theme::MONO)
            .text_color(colors::MUTED),
        )
}

fn payload_editor(ctx: Ctx) -> impl IntoElement {
    let value_ctx = ctx;
    let change_ctx = ctx;
    view().flex_1().min_h(px(0.0)).w_full().child(
        editor()
            .line_numbers(true)
            .folding(false)
            .tab_size(2u32)
            .font_size(px(11.0))
            .line_height(px(15.0))
            .read_only(move || ctx.read(|m| m.ws_frame_stale() || !m.ws_frame_editable()))
            .accessibility_label("WebSocket 帧负载")
            .value(move || SharedString::from(value_ctx.read(|m| m.ws_payload_draft().to_string())))
            .on_change(move |text: &SharedString| {
                let text = text.to_string();
                change_ctx.act(|m| m.set_ws_payload(text));
            })
            .size_full(),
    )
}

/// 向当前连接注入一条文本帧：暂停期间连接仍存活，可直接重放。
fn replay_section(ctx: Ctx) -> impl IntoElement {
    let value_ctx = ctx;
    let change_ctx = ctx;
    let send = {
        let c = ctx;
        move || {
            c.act(|m| {
                let Some(connection_id) = m.ws_frame_snapshot().map(|s| s.connection_id) else {
                    return;
                };
                let payload = m.ws_replay_draft().to_string();
                m.replay_ws(connection_id, payload);
            })
        }
    };
    view()
        .w_full()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .child(
            input()
                .flex_1()
                .h(px(28.0))
                .px(px(8.0))
                .rounded(px(radius::CONTROL))
                .bg(colors::RAISED)
                .border_1()
                .border_color(colors::BORDER)
                .font_family(crate::theme::MONO)
                .text_size(px(12.0))
                .text_color(colors::TEXT)
                .value(move || value_ctx.read(|m| m.ws_replay_draft().to_string()))
                .on_change(move |value: &str| {
                    let value = value.to_string();
                    change_ctx.act(|m| m.set_ws_replay_draft(value));
                }),
        )
        .child(subtle_button("发送文本帧", send))
}

fn footer(ctx: Ctx) -> impl IntoElement {
    let stale = ctx.read(|m| m.ws_frame_stale());
    let close = { move || ctx.act(|m| m.close_ws_frame()) };
    if stale {
        return view()
            .w_full()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(
                text("草稿保留，但不能提交")
                    .flex_1()
                    .text_size(px(10.5))
                    .text_color(colors::FAINT),
            )
            .child(subtle_button("关闭", close));
    }

    let forward = {
        let c = ctx;
        move || {
            c.act(|m| {
                if let Some(id) = m.current_ws_message_id() {
                    m.resolve_ws(id, WsInterceptDecision::Forward);
                }
            })
        }
    };
    let edit = {
        let c = ctx;
        move || {
            c.act(|m| {
                if let Some(id) = m.current_ws_message_id() {
                    let payload = m.ws_payload_draft().to_string();
                    m.resolve_ws(
                        id,
                        WsInterceptDecision::Edit {
                            payload: payload.into_bytes(),
                        },
                    );
                }
            })
        }
    };
    let drop = {
        let c = ctx;
        move || {
            c.act(|m| {
                if let Some(id) = m.current_ws_message_id() {
                    m.resolve_ws(id, WsInterceptDecision::Drop);
                }
            })
        }
    };
    let close_conn = {
        let c = ctx;
        move || {
            c.act(|m| {
                if let Some(id) = m.current_ws_message_id() {
                    m.resolve_ws(
                        id,
                        WsInterceptDecision::Close {
                            code: 1000,
                            reason: String::new(),
                        },
                    );
                }
            })
        }
    };

    view()
        .w_full()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(
            text(move || {
                ctx.read(|m| {
                    if !m.status.running {
                        "代理未运行，无法提交".to_string()
                    } else if !m.ws_frame_editable() {
                        "二进制或分片帧不支持改包，按原始字节放行".to_string()
                    } else {
                        "改包放行按编辑后的负载重新成帧，丢弃不转发".to_string()
                    }
                })
            })
            .flex_1()
            .text_size(px(10.5))
            .text_color(colors::FAINT),
        )
        .child(subtle_button("关闭连接", close_conn))
        .child(subtle_button("丢弃", drop))
        .child(subtle_button("放行", forward))
        .child(
            when(
                move || ctx.read(|m| m.ws_frame_editable()),
                move || accent_button("改包放行", edit).into_element(),
            )
            .otherwise(view),
        )
}

fn opcode_label(opcode: u8) -> &'static str {
    match opcode {
        0x0 => "continuation",
        0x1 => "text",
        0x2 => "binary",
        0x8 => "close",
        0x9 => "ping",
        0xA => "pong",
        _ => "unknown",
    }
}
