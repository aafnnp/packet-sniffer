//! 请求编辑页：重放与断点放行共用的表单。

use common::types::BodyState;
use nsh_base::editor::editor;
use nsh_core::{
    element::{AccessibilityRole, FontWeight, input},
    geometry::px,
    prelude::*,
};

use crate::format::query_pairs;
use crate::model::{DraftBody, EditorDraft, EditorSource, EditorTab};
use crate::theme::{colors, radius, size};
use crate::ui::icons::{IconName, icon};
use crate::ui::widgets::{Ctx, icon_button, subtle_button, tab_button, toggle};

pub fn editor_page(ctx: Ctx) -> impl IntoElement {
    view()
        .flex_1()
        .w_full()
        .h_full()
        .min_h(px(0.0))
        .flex_col()
        .bg(colors::WINDOW)
        .child(header_bar(ctx))
        .child(
            when(
                move || ctx.read(|m| m.editor_ended()),
                move || ended_page(ctx).into_element(),
            )
            .otherwise(move || {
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
                            .child(warning_strip(ctx))
                            .child(url_row(ctx))
                            .child(tabs_row(ctx))
                            .child(tab_body(ctx))
                            .child(respond_panel(ctx))
                            .child(footer(ctx)),
                    )
                    .into_element()
            }),
        )
}

/// 打开时请求已被放行：整页空态，不提供编辑和提交。
fn ended_page(ctx: Ctx) -> impl IntoElement {
    view()
        .flex_1()
        .w_full()
        .items_center()
        .justify_center()
        .flex_col()
        .gap(px(10.0))
        .child(
            text("该请求已结束")
                .text_size(px(14.0))
                .text_color(colors::MUTED),
        )
        .child(subtle_button("返回流量", move || {
            ctx.act(|m| m.close_editor())
        }))
}

fn stale_strip(ctx: Ctx) -> impl IntoElement {
    view().child(
        when(
            move || ctx.read(|m| m.editor_stale()),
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
                        text("已超时，原请求已转发")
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

fn header_bar(ctx: Ctx) -> impl IntoElement {
    let close = { move || ctx.act(|m| m.close_editor()) };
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
            text("编辑请求")
                .text_size(px(16.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors::TEXT),
        )
        .child(
            text(move || {
                match ctx.read(|m| m.editor_source()) {
                    Some(EditorSource::Replay(_)) => "重放历史请求",
                    Some(EditorSource::Intercept(_)) => "断点请求",
                    None => "",
                }
                .to_string()
            })
            .text_size(px(11.0))
            .text_color(colors::FAINT),
        )
        .child(view().flex_1())
        .child(
            text(move || {
                ctx.read(|m| {
                    m.pending_position()
                        .map_or_else(String::new, |(index, total)| {
                            format!("{index} / {total} 暂停队列")
                        })
                })
            })
            .text_size(px(11.0))
            .text_color(colors::ORANGE),
        )
        .child(
            when(
                move || ctx.read(|m| m.pending_position().is_some_and(|(_, total)| total > 1)),
                move || {
                    subtle_button("下一条", move || ctx.act(|m| m.next_pending())).into_element()
                },
            )
            .otherwise(view),
        )
}

fn warning_strip(ctx: Ctx) -> impl IntoElement {
    let value_ctx = ctx;
    let toggle_ctx = ctx;
    view().child(
        when(
            move || ctx.read(|m| m.editor_draft().is_some_and(|d| d.incomplete())),
            move || {
                let note = value_ctx.read(|m| {
                    m.editor_draft().map_or_else(String::new, |draft| {
                        if draft.body_state == BodyState::Truncated {
                            "请求体在抓取时被截断，重发会发送不完整的正文。".to_string()
                        } else {
                            "历史记录没有保存请求体，重发时正文为空。".to_string()
                        }
                    })
                });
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
                        text(note)
                            .flex_1()
                            .text_size(px(11.0))
                            .text_color(colors::ORANGE),
                    )
                    .child(
                        text("仍然发送")
                            .text_size(px(11.0))
                            .text_color(colors::TEXT),
                    )
                    .child(toggle(
                        move || {
                            toggle_ctx
                                .read(|m| m.editor_draft().is_some_and(|d| d.allow_incomplete))
                        },
                        move || {
                            toggle_ctx.act(|m| {
                                let next = m.editor_draft().is_some_and(|d| d.allow_incomplete);
                                m.set_editor_allow_incomplete(!next);
                            })
                        },
                    ))
                    .into_element()
            },
        )
        .otherwise(view),
    )
}

fn url_row(ctx: Ctx) -> impl IntoElement {
    let method_value = ctx;
    let method_change = ctx;
    let url_value = ctx;
    let url_change = ctx;
    view()
        .w_full()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .child(
            input()
                .w(px(88.0))
                .h(px(30.0))
                .px(px(8.0))
                .rounded(px(radius::CONTROL))
                .bg(colors::RAISED)
                .border_1()
                .border_color(colors::BORDER)
                .font_family(crate::theme::MONO)
                .text_size(px(12.0))
                .text_color(colors::TEXT)
                .readonly(move || ctx.read(|m| m.editor_stale()))
                .value(move || {
                    method_value.read(|m| {
                        m.editor_draft()
                            .map(|draft| draft.method.clone())
                            .unwrap_or_default()
                    })
                })
                .on_change(move |value: &str| {
                    let value = value.to_string();
                    method_change.act(|m| m.set_editor_method(value));
                }),
        )
        .child(
            input()
                .flex_1()
                .h(px(30.0))
                .px(px(8.0))
                .rounded(px(radius::CONTROL))
                .bg(colors::RAISED)
                .border_1()
                .border_color(colors::BORDER)
                .font_family(crate::theme::MONO)
                .text_size(px(12.0))
                .text_color(colors::TEXT)
                .auto_focus(true)
                .readonly(move || ctx.read(|m| m.editor_stale()))
                .value(move || {
                    url_value.read(|m| {
                        m.editor_draft()
                            .map(|draft| draft.url.clone())
                            .unwrap_or_default()
                    })
                })
                .on_change(move |value: &str| {
                    let value = value.to_string();
                    url_change.act(|m| m.set_editor_url(value));
                }),
        )
}

fn tabs_row(ctx: Ctx) -> impl IntoElement {
    view()
        .w_full()
        .h(px(size::TAB_HEIGHT))
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .border_b_1()
        .border_b_color(colors::BORDER)
        .child(tab(ctx, EditorTab::Headers, "首部"))
        .child(tab(ctx, EditorTab::Query, "查询"))
        .child(tab(ctx, EditorTab::Body, "正文"))
}

fn tab(ctx: Ctx, value: EditorTab, label: &'static str) -> impl IntoElement {
    let active = ctx;
    let press = ctx;
    tab_button(
        label,
        move || active.read(|m| m.editor_draft().is_some_and(|draft| draft.tab == value)),
        move || press.act(|m| m.set_editor_tab(value)),
    )
}

fn tab_body(ctx: Ctx) -> impl IntoElement {
    let tab = ctx.read(|m| {
        m.editor_draft()
            .map(|draft| draft.tab)
            .unwrap_or(EditorTab::Headers)
    });
    view()
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .flex_col()
        .rounded(px(radius::PANEL))
        .bg(colors::SURFACE)
        .border_1()
        .border_color(colors::BORDER)
        .overflow_hidden()
        .child(match tab {
            EditorTab::Headers => headers_tab(ctx).into_element(),
            EditorTab::Query => query_tab(ctx).into_element(),
            EditorTab::Body => body_tab(ctx).into_element(),
        })
}

fn headers_tab(ctx: Ctx) -> impl IntoElement {
    view()
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .flex_col()
        .child(
            view()
                .w_full()
                .h(px(26.0))
                .flex_row()
                .items_center()
                .px(px(10.0))
                .bg(colors::RAISED)
                .border_b_1()
                .border_b_color(colors::BORDER)
                .child(
                    text("名称")
                        .w(px(226.0))
                        .text_size(px(10.5))
                        .text_color(colors::MUTED),
                )
                .child(
                    text("值")
                        .flex_1()
                        .text_size(px(10.5))
                        .text_color(colors::MUTED),
                )
                .child(view().w(px(28.0))),
        )
        .child(
            scroll().flex_1().w_full().child(
                view()
                    .w_full()
                    .p(px(6.0))
                    .gap(px(4.0))
                    .child(derived_row(ctx, "Host", |draft| host_of(&draft.url)))
                    .child(derived_row(ctx, "content-length", |draft| {
                        body_len(draft).to_string()
                    }))
                    .child(derived_row(ctx, "transfer-encoding", |_| "无".to_string()))
                    .child(each(
                        move || ctx.read(|m| (0..m.editor_header_count()).collect::<Vec<_>>()),
                        |index: &usize| format!("h{index}"),
                        move |index, _| header_row(ctx, index.get_untracked()),
                    ))
                    .child(
                        view().pt(px(4.0)).child(
                            when(
                                move || !ctx.read(|m| m.editor_stale()),
                                move || {
                                    subtle_button("添加首部", move || {
                                        ctx.act(|m| m.add_editor_header())
                                    })
                                    .into_element()
                                },
                            )
                            .otherwise(view),
                        ),
                    ),
            ),
        )
}

/// 只读派生首部：值随 URL / 正文实时变化，发送时由引擎重新生成。
fn derived_row(
    ctx: Ctx,
    name: &'static str,
    value: fn(&EditorDraft) -> String,
) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .child(
            text(name)
                .w(px(222.0))
                .px(px(7.0))
                .font_family(crate::theme::MONO)
                .text_size(px(11.0))
                .text_color(colors::MUTED),
        )
        .child(
            text(move || ctx.read(|m| m.editor_draft().map(value).unwrap_or_default()))
                .flex_1()
                .font_family(crate::theme::MONO)
                .text_size(px(11.0))
                .text_color(colors::TEXT),
        )
        .child(
            text("由 URL / body 自动生成")
                .text_size(px(10.0))
                .text_color(colors::FAINT),
        )
}

/// Host 由 URL 重算；默认端口不写进首部。
fn host_of(url: &str) -> String {
    let Ok(url) = url::Url::parse(url.trim()) else {
        return String::new();
    };
    let Some(host) = url.host_str() else {
        return String::new();
    };
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }
}

fn body_len(draft: &EditorDraft) -> usize {
    match &draft.body {
        DraftBody::Text(text) => text.len(),
        DraftBody::Binary(bytes) => bytes.len(),
    }
}

fn header_row(ctx: Ctx, index: usize) -> impl IntoElement {
    let name_value = ctx;
    let name_change = ctx;
    let value_value = ctx;
    let value_change = ctx;
    view()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .child(
            input()
                .w(px(222.0))
                .h(px(26.0))
                .px(px(7.0))
                .rounded(px(radius::CONTROL))
                .bg(colors::RAISED)
                .border_1()
                .border_color(colors::BORDER)
                .font_family(crate::theme::MONO)
                .text_size(px(11.0))
                .text_color(colors::TEXT)
                .readonly(move || ctx.read(|m| m.editor_stale()))
                .value(move || {
                    name_value.read(|m| {
                        m.editor_draft()
                            .and_then(|draft| draft.headers.get(index))
                            .map(|(name, _)| name.clone())
                            .unwrap_or_default()
                    })
                })
                .on_change(move |value: &str| {
                    let value = value.to_string();
                    name_change.act(move |m| m.set_editor_header_name(index, value));
                }),
        )
        .child(
            input()
                .flex_1()
                .h(px(26.0))
                .px(px(7.0))
                .rounded(px(radius::CONTROL))
                .bg(colors::RAISED)
                .border_1()
                .border_color(colors::BORDER)
                .font_family(crate::theme::MONO)
                .text_size(px(11.0))
                .text_color(colors::TEXT)
                .readonly(move || ctx.read(|m| m.editor_stale()))
                .value(move || {
                    value_value.read(|m| {
                        m.editor_draft()
                            .and_then(|draft| draft.headers.get(index))
                            .map(|(_, value)| value.clone())
                            .unwrap_or_default()
                    })
                })
                .on_change(move |value: &str| {
                    let value = value.to_string();
                    value_change.act(move |m| m.set_editor_header_value(index, value));
                }),
        )
        .child(
            when(
                move || !ctx.read(|m| m.editor_stale()),
                move || {
                    icon_button(IconName::Close, "删除首部", colors::FAINT, move || {
                        ctx.act(move |m| m.remove_editor_header(index))
                    })
                    .into_element()
                },
            )
            .otherwise(view),
        )
}

fn query_tab(ctx: Ctx) -> impl IntoElement {
    view().flex_1().min_h(px(0.0)).w_full().child(
        scroll().flex_1().child(
            view()
                .w_full()
                .p(px(10.0))
                .gap(px(6.0))
                .child(
                    text("查询参数由 URL 决定；要修改请编辑上方的 URL。")
                        .text_size(px(11.0))
                        .text_color(colors::FAINT),
                )
                .child(each(
                    move || {
                        ctx.read(|m| {
                            m.editor_draft()
                                .map(|draft| query_pairs(&draft.url))
                                .unwrap_or_default()
                                .into_iter()
                                .enumerate()
                                .map(|(index, (key, value))| (index, key, value))
                                .collect::<Vec<_>>()
                        })
                    },
                    |(index, _, _): &(usize, String, String)| format!("q{index}"),
                    move |row, _| {
                        let (_, key, value) = row.get_untracked();
                        view()
                            .flex_row()
                            .items_start()
                            .gap(px(10.0))
                            .child(
                                text(key)
                                    .w(px(200.0))
                                    .flex_shrink_0()
                                    .font_family(crate::theme::MONO)
                                    .text_size(px(11.0))
                                    .text_color(colors::MUTED),
                            )
                            .child(
                                text(value)
                                    .flex_1()
                                    .font_family(crate::theme::MONO)
                                    .text_size(px(11.0))
                                    .text_color(colors::TEXT),
                            )
                    },
                )),
        ),
    )
}

fn body_tab(ctx: Ctx) -> impl IntoElement {
    let state = ctx.read(|m| m.editor_draft().map(|draft| draft.body_state));
    let binary = ctx.read(|m| {
        m.editor_draft()
            .is_some_and(|draft| draft.body.text().is_none())
    });
    if state == Some(BodyState::Missing) {
        return view()
            .p(px(10.0))
            .child(
                text("历史记录没有保存请求体；勾选上方的「仍然发送」后才能重发。")
                    .text_size(px(11.0))
                    .text_color(colors::MUTED),
            )
            .into_element();
    }
    if binary {
        let preview = ctx.read(|m| {
            m.editor_draft()
                .map(|draft| match &draft.body {
                    DraftBody::Binary(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                    DraftBody::Text(text) => text.clone(),
                })
                .unwrap_or_default()
        });
        return view()
            .flex_1()
            .min_h(px(0.0))
            .w_full()
            .flex_col()
            .p(px(10.0))
            .gap(px(6.0))
            .child(
                text("二进制正文不支持编辑，发送时按原始字节重发。")
                    .text_size(px(11.0))
                    .text_color(colors::MUTED),
            )
            .child(
                view().flex_1().min_h(px(0.0)).w_full().child(
                    editor()
                        .read_only(true)
                        .font_size(px(11.0))
                        .line_height(px(15.0))
                        .accessibility_label("二进制正文")
                        .value(move || SharedString::from(preview.clone()))
                        .size_full(),
                ),
            )
            .into_element();
    }
    let value_ctx = ctx;
    let change_ctx = ctx;
    view()
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .child(
            editor()
                .line_numbers(true)
                .folding(false)
                .tab_size(2u32)
                .font_size(px(11.0))
                .line_height(px(15.0))
                .read_only(move || ctx.read(|m| m.editor_stale()))
                .accessibility_label("请求正文")
                .value(move || {
                    SharedString::from(value_ctx.read(|m| {
                        m.editor_draft()
                            .and_then(|draft| draft.body.text())
                            .unwrap_or_default()
                            .to_string()
                    }))
                })
                .on_change(move |text: &SharedString| {
                    let text = text.to_string();
                    change_ctx.act(|m| m.set_editor_body(text));
                })
                .size_full(),
        )
        .into_element()
}

/// 直接返回：编辑页内联的响应区，收起时不占位置。
fn respond_panel(ctx: Ctx) -> impl IntoElement {
    view().w_full().child(
        when(
            move || ctx.read(|m| m.editor_respond_open()),
            move || {
                view()
                    .w_full()
                    .h(px(250.0))
                    .flex_shrink_0()
                    .flex_col()
                    .rounded(px(radius::PANEL))
                    .bg(colors::SURFACE)
                    .border_1()
                    .border_color(colors::BORDER)
                    .overflow_hidden()
                    .child(respond_status_row(ctx))
                    .child(respond_headers(ctx))
                    .child(respond_body_editor(ctx))
                    .into_element()
            },
        )
        .otherwise(view),
    )
}

fn respond_status_row(ctx: Ctx) -> impl IntoElement {
    let status_value = ctx;
    let status_change = ctx;
    view()
        .w_full()
        .h(px(34.0))
        .flex_shrink_0()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .px(px(10.0))
        .bg(colors::RAISED)
        .border_b_1()
        .border_b_color(colors::BORDER)
        .child(
            text("直接返回")
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors::TEXT),
        )
        .child(text("状态码").text_size(px(10.5)).text_color(colors::MUTED))
        .child(
            input()
                .w(px(72.0))
                .h(px(24.0))
                .px(px(7.0))
                .rounded(px(radius::CONTROL))
                .bg(colors::WINDOW)
                .border_1()
                .border_color(colors::BORDER)
                .font_family(crate::theme::MONO)
                .text_size(px(11.0))
                .text_color(colors::TEXT)
                .value(move || status_value.read(|m| m.editor_respond_status()))
                .on_change(move |value: &str| {
                    let value = value.to_string();
                    status_change.act(|m| m.set_editor_respond_status(value));
                }),
        )
        .child(
            when(
                move || ctx.read(|m| !m.editor_respond_status_valid()),
                || {
                    text("状态码需在 100-599 之间")
                        .text_size(px(10.5))
                        .text_color(colors::RED)
                        .into_element()
                },
            )
            .otherwise(|| {
                text("content-length 由引擎按正文重算")
                    .text_size(px(10.5))
                    .text_color(colors::FAINT)
                    .into_element()
            }),
        )
        .child(view().flex_1())
        .child(
            text("首部留空时按 JSON 返回")
                .text_size(px(10.0))
                .text_color(colors::FAINT),
        )
}

fn respond_headers(ctx: Ctx) -> impl IntoElement {
    view()
        .w_full()
        .h(px(112.0))
        .flex_shrink_0()
        .flex_col()
        .border_b_1()
        .border_b_color(colors::BORDER)
        .child(
            view()
                .w_full()
                .h(px(22.0))
                .flex_row()
                .items_center()
                .px(px(10.0))
                .child(
                    text("响应首部")
                        .flex_1()
                        .text_size(px(10.5))
                        .text_color(colors::MUTED),
                )
                .child(
                    text("content-length / transfer-encoding 由引擎重算")
                        .text_size(px(10.0))
                        .text_color(colors::FAINT),
                ),
        )
        .child(
            scroll().flex_1().w_full().child(
                view()
                    .w_full()
                    .p(px(6.0))
                    .gap(px(4.0))
                    .child(each(
                        move || {
                            ctx.read(|m| {
                                (0..m.editor_respond_header_count()).collect::<Vec<_>>()
                            })
                        },
                        |index: &usize| format!("rh{index}"),
                        move |index, _| respond_header_row(ctx, index.get_untracked()),
                    ))
                    .child(
                        view()
                            .pt(px(4.0))
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(subtle_button("添加首部", move || {
                                ctx.act(|m| m.add_editor_respond_header())
                            }))
                            .child(
                                when(
                                    move || {
                                        ctx.read(|m| m.editor_respond_header_count() == 0)
                                    },
                                    || {
                                        text("留空时返回 content-type: application/json; charset=utf-8")
                                            .text_size(px(10.0))
                                            .text_color(colors::FAINT)
                                            .into_element()
                                    },
                                )
                                .otherwise(view),
                            ),
                    ),
            ),
        )
}

fn respond_header_row(ctx: Ctx, index: usize) -> impl IntoElement {
    let name_value = ctx;
    let name_change = ctx;
    let value_value = ctx;
    let value_change = ctx;
    let remove = move || ctx.act(move |m| m.remove_editor_respond_header(index));
    view()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .child(
            input()
                .w(px(222.0))
                .h(px(26.0))
                .px(px(7.0))
                .rounded(px(radius::CONTROL))
                .bg(colors::RAISED)
                .border_1()
                .border_color(colors::BORDER)
                .font_family(crate::theme::MONO)
                .text_size(px(11.0))
                .text_color(colors::TEXT)
                .value(move || {
                    name_value.read(|m| {
                        m.editor_draft()
                            .and_then(|draft| draft.respond_headers.get(index))
                            .map(|(name, _)| name.clone())
                            .unwrap_or_default()
                    })
                })
                .on_change(move |value: &str| {
                    let value = value.to_string();
                    name_change.act(move |m| m.set_editor_respond_header_name(index, value));
                }),
        )
        .child(
            input()
                .flex_1()
                .h(px(26.0))
                .px(px(7.0))
                .rounded(px(radius::CONTROL))
                .bg(colors::RAISED)
                .border_1()
                .border_color(colors::BORDER)
                .font_family(crate::theme::MONO)
                .text_size(px(11.0))
                .text_color(colors::TEXT)
                .value(move || {
                    value_value.read(|m| {
                        m.editor_draft()
                            .and_then(|draft| draft.respond_headers.get(index))
                            .map(|(_, value)| value.clone())
                            .unwrap_or_default()
                    })
                })
                .on_change(move |value: &str| {
                    let value = value.to_string();
                    value_change.act(move |m| m.set_editor_respond_header_value(index, value));
                }),
        )
        .child(icon_button(
            IconName::Close,
            "删除响应首部",
            colors::FAINT,
            remove,
        ))
}

fn respond_body_editor(ctx: Ctx) -> impl IntoElement {
    let value_ctx = ctx;
    let change_ctx = ctx;
    view().flex_1().min_h(px(0.0)).w_full().child(
        editor()
            .line_numbers(false)
            .folding(false)
            .tab_size(2u32)
            .font_size(px(11.0))
            .line_height(px(15.0))
            .accessibility_label("响应正文")
            .value(move || {
                SharedString::from(value_ctx.read(|m| {
                    m.editor_draft()
                        .map(|draft| draft.respond_body.clone())
                        .unwrap_or_default()
                }))
            })
            .on_change(move |text: &SharedString| {
                let text = text.to_string();
                change_ctx.act(|m| m.set_editor_respond_body(text));
            })
            .size_full(),
    )
}

fn footer(ctx: Ctx) -> impl IntoElement {
    let stale = ctx.read(|m| m.editor_stale());
    let close = { move || ctx.act(|m| m.close_editor()) };
    if stale {
        return view()
            .w_full()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(hint(ctx))
            .child(subtle_button("关闭", close));
    }
    let intercept = ctx.read(|m| matches!(m.editor_source(), Some(EditorSource::Intercept(_))));
    let respond_open = ctx.read(|m| m.editor_respond_open());
    let footer = view()
        .w_full()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(hint(ctx));
    let footer = if intercept {
        footer
            .child(subtle_button("中止", move || {
                ctx.act(|m| m.abort_editor())
            }))
            .child(subtle_button(
                if respond_open {
                    "收起响应"
                } else {
                    "直接返回"
                },
                move || ctx.act(|m| m.set_editor_respond_open(!respond_open)),
            ))
    } else {
        footer
    };
    footer
        .child(subtle_button("取消", close))
        .child(send_button(ctx))
}

fn hint(ctx: Ctx) -> impl IntoElement {
    text(move || {
        ctx.read(|m| {
            if m.editor_stale() {
                "草稿保留，但不能提交"
            } else if !m.status.running {
                "代理未运行，启动后才能发送"
            } else if m.editor_respond_open() {
                "直接返回不连上游，正文由引擎重新计长"
            } else if matches!(m.editor_source(), Some(EditorSource::Intercept(_))) {
                "放行后按编辑后的请求继续发送，原请求命中的请求头规则会再次应用"
            } else {
                "重放不经过规则引擎"
            }
        })
        .to_string()
    })
    .flex_1()
    .text_size(px(10.5))
    .text_color(colors::FAINT)
}

fn send_button(ctx: Ctx) -> impl IntoElement {
    let enabled_bg = ctx;
    let enabled_border = ctx;
    let enabled_text = ctx;
    let label = ctx;
    let press = ctx;
    view()
        .h(px(28.0))
        .px(px(14.0))
        .items_center()
        .justify_center()
        .rounded(px(radius::CONTROL))
        .bg(move || {
            if enabled_bg.read(|m| m.editor_can_submit()) {
                colors::ACCENT
            } else {
                colors::RAISED
            }
        })
        .border_1()
        .border_color(move || {
            if enabled_border.read(|m| m.editor_can_submit()) {
                colors::ACCENT
            } else {
                colors::BORDER
            }
        })
        .cursor_pointer()
        .role(AccessibilityRole::Button)
        .label("提交编辑结果")
        .active(|s| s.opacity(0.75))
        .on_press(move || press.act(|m| m.send_editor()))
        .child(
            text(move || {
                label.read(|m| {
                    if m.editor_sending {
                        "发送中…"
                    } else if m.editor_respond_open() {
                        "返回此响应"
                    } else if matches!(m.editor_source(), Some(EditorSource::Intercept(_))) {
                        "放行"
                    } else {
                        "发送"
                    }
                })
            })
            .text_size(px(12.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(move || {
                if enabled_text.read(|m| m.editor_can_submit()) {
                    colors::ON_ACCENT
                } else {
                    colors::FAINT
                }
            }),
        )
}

#[cfg(test)]
mod tests {
    use super::host_of;

    #[test]
    fn host_follows_url_and_omits_default_port() {
        assert_eq!(host_of("https://api.example.com/x"), "api.example.com");
        assert_eq!(
            host_of("http://api.example.com:8080/x"),
            "api.example.com:8080"
        );
        assert_eq!(host_of(" https://[::1]:8443/x "), "[::1]:8443");
        assert_eq!(host_of("not a url"), "");
    }
}
