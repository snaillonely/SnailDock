use std::ops::Range;
use std::path::Path;

use gpui::{
    div, prelude::*, px, rgb, uniform_list, AnyElement, ClipboardItem, Context as Cx, Div,
    FontWeight, IntoElement as Ie, MouseButton, ParentElement, SharedString as Ss, Stateful,
    Styled,
};
use snaildock_domain::Language;
use snaildock_runtime::GlobalPromptSearchHit as Hit;

use crate::icons::render_agent_mark;
use crate::text_input::{render_single_line_input, InputSurfaceId};
use crate::theme::{hex_with_alpha, ThemePalette as Pal};
use crate::ui_kit::{badge, ghost_btn, on_click_cx, pick, pill_btn, Ui, UiExt};
use crate::workspace::{SnailDockWorkspaceView as Ws, MainRoute};

struct P<'a, 'b, 'c>(Ui<'a>, bool, &'b Cx<'c, Ws>);
impl<'a, 'b, 'c> P<'a, 'b, 'c> {
    fn t(&self, z: &'static str, e: &'static str) -> &'static str {
        pick(self.1, e, z)
    }
}

fn render_hit(i: usize, sel: bool, h: &Hit, p: &P<'_, '_, '_>) -> AnyElement {
    let (u, s, pal) = (p.0, p.0.s, *p.0.pal);
    let pp = &h.entry.project_path;
    let proj = Path::new(pp)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(pp)
        .to_string();
    let (live, exc) = (
        h.entry.is_live,
        pick(h.excerpt.is_empty(), proj.clone(), h.excerpt.clone()),
    );
    let (bg, bd) = pick(
        sel,
        (u.a(pal.accent, 0.16), u.a(pal.accent, 0.45)),
        (u.a(0, 0.0), u.a(0, 0.0)),
    );
    let sttl = u
        .sb(h.entry.session_title.clone(), 12.0, pal.text_primary)
        .fill()
        .truncate();
    let ttl = u
        .row(6.0)
        .fill()
        .overflow_hidden()
        .child(render_agent_mark(h.entry.agent_kind, 13.0 * s, &pal))
        .child(sttl);
    let tag = badge(
        pick(live, p.t("活跃", "Live"), p.t("历史", "History")),
        pick(live, pal.ready, pal.text_muted),
        pick(live, 0.2, 0.18),
        10.0 * s,
    );
    let hdr = u.between().w_full().gap(u.px(6.0)).children([ttl, tag]);
    let ml = p.t("通过会话标题或项目名匹配", "Matched title / project");
    let ftr = u
        .between()
        .w_full()
        .txt(10.0 * s, pal.text_muted)
        .child(proj)
        .when(h.matched_meta_only, |el| el.child(ml));
    let cb = on_click_cx(p.2, move |v, cx| {
        v.prompt_search_selected_idx = i;
        v.load_selected_prompt(cx);
    });
    let c = u
        .col(0.0)
        .id(Ss::from(format!("psearch-hit-{i}")))
        .size_full()
        .pad(10.0 * s, 7.0 * s)
        .surface_a(bg, bd, 8.0 * s)
        .cursor_pointer()
        .justify_between()
        .overflow_hidden()
        .on_click(cb)
        .when(!sel, |d| {
            d.hover(move |st| st.bg(hex_with_alpha(pal.row_hover_bg, 0.55)))
        })
        .children([hdr, u.sec(exc, 11.0).w_full().truncate(), ftr]);
    div()
        .w_full()
        .h(u.px(74.0))
        .pb(u.px(4.0))
        .child(c)
        .into_any_element()
}

fn render_preview(hit: Option<Hit>, p: &P<'_, '_, '_>) -> Stateful<Div> {
    let (u, s, pal) = (p.0, p.0.s, p.0.pal);
    let pane = u
        .col(10.0)
        .id("psearch-preview-pane")
        .flex_1()
        .h_full()
        .p(u.px(14.0))
        .overflow_hidden();
    let Some(hit) = hit else { return pane };
    let e = &hit.entry;
    let body = pick(e.prompt_text.is_empty(), &e.session_title, &e.prompt_text).clone();
    let (copy_txt, live) = (body.clone(), e.is_live);
    let sub = format!("{} · {}", e.agent_kind.short_name(), e.project_path);
    let hdr = u.col(2.0).w_full().min_w(px(0.0)).children([
        u.b(e.session_title.clone(), 13.0).truncate(),
        u.mono(sub, 10.5, pal.text_muted).truncate(),
    ]);
    let em = p.t(
        "（该会话暂无可预览提示词正文）",
        "(No prompt body stored for this session)",
    );
    let sc = div()
        .id("psearch-preview-scroll")
        .flex_1()
        .w_full()
        .p(u.px(11.0))
        .surface_a(
            rgb(pal.card_bg).into(),
            u.a(pal.border_subtle, 0.7),
            8.0 * s,
        )
        .overflow_y_scroll()
        .txt(12.0 * s, pal.text_primary)
        .child(pick(body.is_empty(), em.into(), body));
    let cp = ghost_btn("psearch-copy-btn", p.t("复制", "Copy"), s, pal).on_click(on_click_cx(
        p.2,
        move |v, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(copy_txt.clone()));
            v.coordinator.show_toast("✓ 已复制提示词正文");
        },
    ));
    let act_l = pick(
        live,
        p.t("跳转会话", "Jump Session"),
        p.t("恢复会话", "Resume Session"),
    );
    let act = pill_btn("psearch-primary-act", act_l, s, true, pal)
        .font_weight(FontWeight::SEMIBOLD)
        .on_click(on_click_cx(p.2, move |v, cx| {
            execute_prompt_search_hit(v, &hit, true, cx)
        }));
    let hl = p.t("↵ 跳转活跃会话并定位", "↵ Jump to live session");
    let hr = p.t(
        "只读预览（不唤醒进程）· ⇧↵ 恢复会话",
        "Read-only preview · ⇧↵ Resume session",
    );
    let ftr = u.between().w_full().gap(u.px(8.0)).children([
        u.m(pick(live, hl, hr), 10.5),
        u.row(6.0).children([cp, act]),
    ]);
    pane.child(hdr).child(sc).child(ftr)
}

pub fn execute_prompt_search_hit(v: &mut Ws, h: &Hit, resume: bool, cx: &mut Cx<Ws>) {
    let e = &h.entry;
    if e.is_live {
        let sid = e.session_key.clone();
        if v.coordinator.is_session_visible(&sid) {
            let co = &mut v.coordinator;
            co.select_session(&sid);
            if !e.prompt_text.is_empty() {
                let _ = co.locate_prompt_in_terminal(&sid, &e.prompt_text);
            }
            v.route = MainRoute::Workspace;
        } else {
            cx.defer(move |cx| {
                let _ = crate::workspace::focus_window_for_session(cx, &sid);
            });
        }
        v.active_modal = None;
        cx.notify();
    } else if resume {
        let co = &mut v.coordinator;
        match co.resume_native_session(
            &e.project_path,
            &e.session_key,
            e.agent_kind,
            Some(e.session_title.clone()),
        ) {
            Ok(_) => (v.active_modal, v.route) = (None, MainRoute::Workspace),
            Err(err) => co.show_toast(format!("恢复历史会话失败：{err}")),
        }
        cx.notify();
    }
}

pub fn render_global_prompt_search_card(v: &Ws, s: f32, p: &Pal, cx: &mut Cx<Ws>) -> impl Ie {
    let u = Ui::new(s, p);
    let en = v.coordinator.settings.language == Language::En;
    let res = &v.prompt_search_result;
    let (sc_cur, cnt) = (v.prompt_search_scope_current_project, res.hits.len());
    let sel = v.prompt_search_selected_idx.min(cnt.saturating_sub(1));
    let active = res.hits.get(sel).cloned();
    let (sc, pi) = (res.total_sessions_scanned, res.total_prompts_indexed);
    let stats = pick(
        en,
        format!("{sc} sessions · {pi} prompts"),
        format!("{sc} 个会话 · {pi} 条足迹"),
    );
    let no_idx = pi == 0 && v.prompt_search_buf.as_str().trim().is_empty();
    let (pal_c, sh) = (*p, v.prompt_search_scroll_handle.clone());
    let ph = pick(
        en,
        "Search prompts, sessions, or projects…",
        "搜索提示词、会话或项目…",
    );
    let foc = v.effective_input_surface() == InputSurfaceId::GlobalPromptSearch;
    let input = render_single_line_input(
        "global-prompt-search-input",
        InputSurfaceId::GlobalPromptSearch,
        &v.prompt_search_buf,
        ph,
        foc,
        v.cursor_blink_on,
        &v.ime_marked_text,
        13.0 * s,
        p,
        cx,
    );
    let list = (cnt > 0).then(|| {
        let proc = cx.processor(move |v, rng: Range<usize>, _, cx| {
            let hs = &v.prompt_search_result.hits;
            let cur = v.prompt_search_selected_idx.min(hs.len().saturating_sub(1));
            let ctx = P(Ui::new(s, &pal_c), en, cx);
            let it = rng.filter_map(|i| Some(render_hit(i, i == cur, hs.get(i)?, &ctx)));
            it.collect()
        });
        let ul = uniform_list("psearch-hit-list", cnt, proc);
        ul.flex_1().size_full().track_scroll(sh)
    });
    let ctx = P(u, en, cx);
    let sc_arr = [
        ("psearch-scope-all", ctx.t("全部", "All"), false),
        (
            "psearch-scope-cur",
            ctx.t("当前项目", "Current Project"),
            true,
        ),
    ];
    let sc_it = sc_arr.into_iter().map(|(id, txt, tgt)| {
        let cb = on_click_cx(ctx.2, move |v, cx| {
            v.prompt_search_scope_current_project = tgt;
            v.refresh_global_prompt_search(cx);
        });
        pill_btn(id, txt, s, sc_cur == tgt, p).on_click(cb)
    });
    let scopes = u.row(4.0).children(sc_it);
    let top = u.row(10.0).w_full().pad(14.0 * s, 11.0 * s).border_b_1();
    let top = top.border_color(rgb(p.border_subtle));
    let top = top.child(u.icon("icons/ui/search.svg", 14.5, p.accent));
    let st_el = u.m(stats, 10.5).whitespace_nowrap();
    let top = top.children([div().flex_1().child(input), scopes, st_el]);
    let m1 = ctx.t("暂无可检索的提示词足迹", "No indexed prompt footprints yet");
    let m2 = ctx.t(
        "未找到匹配的提示词或会话",
        "No matching prompts or sessions found",
    );
    let em = u.center().w_full().py(u.px(48.0));
    let em = em.child(u.m(pick(no_idx, m1, m2), 12.0));
    let left = u.col(0.0).w(u.px(410.0)).h_full().border_r_1();
    let left = left.border_color(rgb(p.border_subtle)).p(u.px(8.0));
    let left = left
        .overflow_hidden()
        .children(list)
        .when(cnt == 0, |e| e.child(em));
    let body = div().fill().w_full().flex().flex_row().overflow_hidden();
    let body = body.child(left).child(render_preview(active, &ctx));
    let c = u.col(0.0).id("global-prompt-search-card");
    let c = c.wh(860.0 * s, 540.0 * s).overflow_hidden();
    let c = c.surface(p.modal_bg, p.border_subtle, 12.0 * s);
    let c = c.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
    c.children([top, body])
}
