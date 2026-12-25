use std::{
    collections::hash_map::DefaultHasher,
    ffi::OsStr,
    hash::{Hash, Hasher},
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use chrono::{DateTime, Local};
use gpui::{
    canvas, div, img, prelude::*, px, rgb, transparent_black as tb, uniform_list, AnyElement, App,
    Bounds, ClickEvent, ClipboardItem, Context, Div, FontWeight as FW, Hsla, InteractiveElement,
    IntoElement, MouseButton, MouseDownEvent, ObjectFit, ParentElement, Pixels, Render,
    SharedString as SS, Stateful, StatefulInteractiveElement, Styled, Window,
};
use snaildock_domain::{AgentKind as AK, I18n, Language};
use snaildock_platform::{
    open_in_default_app, open_macos_quicklook, reload_preview_webview_for_window as reload_wv,
    reveal_in_finder, trash_item_at_path,
};
use snaildock_runtime::{
    FilePreviewKind as FK, GitChangeItem, ProjectFileItem, PromptLocateResult as PLR,
};

use crate::{
    deck_view::ProjectDeckView,
    diff_render::{render_structured_diff as r_diff, DiffCacheSlot},
    document_host::{
        fit_image_size, render_workbench_bars, render_workbench_body, render_workbench_status_bar,
        DocumentSessionStore, WORKBENCH_MD_BODY_FONT_SIZE,
    },
    files_window::has_any_draft_lock_under,
    icons::file_icon_and_color,
    lightbox::ImageLightboxState,
    text_input::InputSurfaceId as IS,
    theme::{hex_with_alpha as ha, ThemePalette},
    ui_kit::{badge, icon_btn, icon_svg, lbl, on_click, on_click_cx, on_down, pick, Ui, UiExt},
    workspace::{
        open_file_preview_window as open_preview_win, ActiveDrawer, DeckMode as DM,
        DeckPreviewMode as PM, SnailDockWorkspaceView as MainWs, MainRoute as MR,
    },
};

type Ws = ProjectDeckView;
type P = ThemePalette;
type Cx<'a, 'b> = &'a Context<'b, Ws>;
type WsCx<'a, 'b> = &'a mut Context<'b, Ws>;
type MainCx<'a, 'b> = &'a Context<'b, MainWs>;
type MainWsCx<'a, 'b> = &'a mut Context<'b, MainWs>;
type SD = Stateful<Div>;
type El = AnyElement;
type Pr = (usize, String, String);
type Pt = (usize, usize);
type Si<'a, T> = (&'static str, &'a str, bool, T);
type Op<T> = fn(&mut Ws, T);
type Vfn = fn(&mut Ws);
const MONO: &str = "MesloLGS NF";

macro_rules! ic {
    ($n:literal) => {
        concat!("icons/ui/", $n, ".svg")
    };
}
macro_rules! tk {
    (d $c:expr, $k:literal) => {
        $c.t(concat!("deck.", $k))
    };
    (e $c:expr, $k:literal) => {
        $c.t(concat!("deck.editor.", $k))
    };
}

trait Dx: Styled + Sized {
    fn f1(self) -> Self {
        self.flex_1().min_w(px(0.0))
    }
    fn fh(self) -> Self {
        self.flex_1().min_h(px(0.0))
    }
    fn clip(self) -> Self {
        self.overflow_hidden()
    }
    fn ellip(self) -> Self {
        self.clip().whitespace_nowrap().text_ellipsis()
    }
    fn frow(self) -> Self {
        self.flex().flex_row()
    }
    fn full(self) -> Self {
        self.flex_1().h_full()
    }
    fn fcol(self) -> Self {
        self.f1().h_full().col(0.0)
    }
    fn bb(self, c: Hsla) -> Self {
        self.border_b_1().border_color(c)
    }
    fn prad(self, x: f32, y: f32, r: f32) -> Self {
        self.pad(x, y).rounded(px(r))
    }
    fn hbar(self, xy: (f32, f32), bg: Hsla, bd: Hsla) -> Self {
        self.w_full().pad(xy.0, xy.1).bg(bg).bb(bd).row_between()
    }
}
impl<T: Styled + Sized> Dx for T {}
trait Hv: InteractiveElement + Styled + Sized {
    fn hv(self, bg: Hsla) -> Self {
        self.cursor_pointer().hover(move |s| s.bg(bg))
    }
    fn hov_fg(self, c: u32) -> Self {
        self.cursor_pointer().hover(move |s| s.text_color(rgb(c)))
    }
    fn hov_bf(self, bg: Hsla, fg: u32) -> Self {
        self.cursor_pointer()
            .hover(move |s| s.bg(bg).text_color(rgb(fg)))
    }
}
impl<T: InteractiveElement + Styled + Sized> Hv for T {}
trait Ae: IntoElement + Sized {
    fn ae(self) -> El {
        self.into_any_element()
    }
}
impl<T: IntoElement + Sized> Ae for T {}
trait PeExt: ParentElement + Sized {
    fn c2(self, a: impl IntoElement, b: impl IntoElement) -> Self {
        self.child(a).child(b)
    }
}
impl<T: ParentElement + Sized> PeExt for T {}
trait ClkExt: StatefulInteractiveElement + Sized {
    fn clk<V: 'static>(self, cx: &Context<V>, f: impl Fn(&mut V) + 'static) -> Self {
        self.on_click(on_click(cx, f))
    }
    fn clk_cx<V: 'static>(
        self,
        cx: &Context<V>,
        f: impl Fn(&mut V, &mut Context<V>) + 'static,
    ) -> Self {
        self.on_click(on_click_cx(cx, f))
    }
    fn clk_stop<V: 'static>(
        self,
        cx: &Context<V>,
        f: impl Fn(&mut V, &mut Context<V>) + 'static,
    ) -> Self {
        self.on_click(on_click_cx(cx, move |v, cx| {
            cx.stop_propagation();
            f(v, cx);
        }))
    }
}
impl<T: StatefulInteractiveElement + Sized> ClkExt for T {}

#[derive(Clone, Copy)]
struct C<'a>(Ui<'a>, &'a P, Language, f32);
impl<'a> C<'a> {
    fn from_settings(st: &snaildock_domain::Settings, p: &'a P) -> Self {
        let s = st.ui_scale.max(0.75);
        Self(Ui::new(s, p), p, st.language, s)
    }
    fn new(v: &Ws, p: &'a P) -> Self {
        Self::from_settings(&v.coordinator.settings, p)
    }
    fn cols(self) -> (u32, u32, u32, u32) {
        let p = self.1;
        (p.text_primary, p.text_secondary, p.text_muted, p.accent)
    }
    fn t(self, k: &str) -> &str {
        I18n::global().get(self.2, k)
    }
    fn bd(self, a: f32) -> Hsla {
        ha(self.1.border_subtle, a)
    }
    fn hbg(self) -> Hsla {
        rgb(self.1.row_hover_bg).into()
    }
    fn cap(self, g: f32, r: f32, a: f32) -> Div {
        let d = self.0.row(g).p(self.0.px(2.5));
        d.surface_a(rgb(self.1.capsule_bg).into(), self.bd(a), r * self.3)
    }
    fn seg(self, id: &'static str, tx: &str, on: bool, k: u8) -> SD {
        let (fg, sec, m, _) = self.cols();
        let (a, b) = ((10.0, 11.5, true, m), (9.0, 11.5, false, fg));
        let (xw, sz, bold, off) = pick(k == 0, a, pick(k == 1, b, (8.5, 11.0, true, sec)));
        let (tc, fw) = (pick(on, fg, off), pick(on && bold, FW::BOLD, FW::NORMAL));
        let d = idv(id).prad(xw * self.3, 3.5 * self.3, 5.5 * self.3);
        let d = d.bg(oa(on, self.1.row_active_bg, 0.9)).txt(sz * self.3, tc);
        d.font_weight(fw).cursor_pointer().child(tx.to_string())
    }
    fn seg_cap<T: Copy + 'static>(self, k: u8, xs: &[Si<'_, T>], cx: Cx<'_, '_>, f: Op<T>) -> Div {
        let map = |&(id, tx, on, v): &Si<'_, T>| self.seg(id, tx, on, k).clk(cx, move |w| f(w, v));
        self.cap(2.0, 7.5, 0.75).children(xs.iter().map(map))
    }
    fn ib(self, id: &'static str, ic: &'static str, isz: f32, col: u32) -> SD {
        let bsz = pick(isz <= 12.5, 22.0, 26.0);
        icon_btn(id, ic, isz * self.3, bsz * self.3, col, self.hbg())
    }
    fn close(self, id: &'static str, isz: f32, cx: Cx<'_, '_>) -> SD {
        let ck = cx.listener(|v, _, w, cx| v.request_close_deck_drawer(w, cx));
        let b = self.ib(id, ic!("xmark"), isz, self.1.text_muted);
        b.on_click(ck)
    }
    fn sbtn(self, id: &'static str, g: [f32; 4], col: (u32, Hsla, Hsla)) -> SD {
        let d = idv(id).pad(g[0] * self.3, g[1] * self.3);
        let d = d.surface_a(col.1, col.2, g[2] * self.3);
        d.txt(g[3] * self.3, col.0).cursor_pointer()
    }
    fn ch(self, id: impl Into<SS>, tx: impl Into<SS>, fg: u32) -> SD {
        ch(id, tx, fg, rgb(self.1.card_bg).into())
    }
}

fn idv(id: impl Into<SS>) -> SD {
    div().id(id.into())
}
fn oa(on: bool, col: u32, a: f32) -> Hsla {
    pick(on, ha(col, a), tb())
}
fn btw(a: impl IntoElement, b: impl IntoElement) -> Div {
    div().w_full().row_between().c2(a, b)
}
fn pane(id: &'static str, w: f32, bg: u32, bd: Hsla, left: bool) -> SD {
    let d = idv(id).w(px(w)).flex_shrink_0().h_full();
    let d = d.bg(rgb(bg)).col(0.0);
    if left { d.border_l_1() } else { d.border_r_1() }.border_color(bd)
}
fn ch(id: impl Into<SS>, tx: impl Into<SS>, fg: u32, bg: Hsla) -> SD {
    let d = idv(id).prad(8.0, 2.5, 4.5).bg(bg);
    d.txt(10.5, fg).cursor_pointer().child(tx.into())
}
fn cha(id: impl Into<SS>, tx: impl Into<SS>, col: u32, a: f32) -> SD {
    ch(id, tx, col, ha(col, a))
}
fn splitter(id: &'static str, p: &P, cx: Cx<'_, '_>, f: Vfn) -> SD {
    let (h, dn) = (ha(p.accent, 0.55), on_down(cx, f));
    let d = idv(id).w(px(4.0)).h_full().cursor_col_resize();
    let d = d.hover(move |s| s.bg(h));
    d.on_mouse_down(MouseButton::Left, dn)
}
fn bar(col: u32, a: [f32; 3], msg: &str, btns: Option<Div>) -> El {
    let d = div().hbar((10.0, 6.0), ha(col, a[0]), ha(col, a[1]));
    d.child(lbl(msg.to_string(), a[2], col)).children(btns).ae()
}
fn trf(v: &Ws, k: &'static str, a: &[&str]) -> String {
    I18n::global().format(v.coordinator.settings.language, k, a)
}
fn copy_clip(v: &mut Ws, cx: WsCx<'_, '_>, s: &str, toast: impl Into<String>) {
    cx.write_to_clipboard(ClipboardItem::new_string(s.to_string()));
    v.toast_n(toast, cx);
}
fn copy_clip_main(v: &mut MainWs, cx: MainWsCx<'_, '_>, s: &str, toast: impl Into<String>) {
    cx.write_to_clipboard(ClipboardItem::new_string(s.to_string()));
    v.coordinator.show_toast(toast);
}
fn open_def(v: &mut Ws, p: &Path, k: &'static str) {
    open_in_default_app(p);
    let m = trf(v, k, &[&p.to_string_lossy()]);
    v.coordinator.show_toast(m);
}
fn throw_cite(
    v: &mut Ws,
    rel: &str,
    lines: Option<Pt>,
    go_ws: bool,
    w: Option<&mut Window>,
    cx: WsCx<'_, '_>,
) {
    if let Some(m) = v.coordinator.throw_citation_to_active(rel, lines) {
        v.toast_n(m, cx);
        if v.embedded_in_split {
            v.focus_agent_pane_if_split(w, cx);
        } else if go_ws {
            v.return_to_workspace_if_embedded(w, cx);
        }
    }
}
fn deck_op(v: &mut Ws, op: u8) {
    match op {
        0 => v.deck_mode = DM::Files,
        1 => v.deck_show_hidden = !v.deck_show_hidden,
        2 => v.deck_nav_collapsed = !v.deck_nav_collapsed,
        _ => v.deck_show_toc = !v.deck_show_toc,
    }
    let (a, b): (Vfn, Vfn) = (Ws::refresh_deck_files, Ws::reset_deck_markdown_list_layout);
    pick(op < 2, a, b)(v);
}
fn hidden_files_toggle_visual(show_hidden: bool) -> (&'static str, &'static str) {
    if show_hidden {
        (ic!("eye"), "files.hideHidden")
    } else {
        (ic!("eye-off"), "files.showHidden")
    }
}
struct DeckTooltip {
    text: SS,
    bg: u32,
    bd: u32,
    fg: u32,
    scale: f32,
}
impl Render for DeckTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .whitespace_nowrap()
            .pad(7.5 * self.scale, 3.5 * self.scale)
            .surface_a(rgb(self.bg).into(), ha(self.bd, 0.85), 5.5 * self.scale)
            .shadow_md()
            .txt(11.0 * self.scale, self.fg)
            .child(self.text.clone())
    }
}
fn toggle_md_find(v: &mut Ws) {
    v.workbench.find_open = !v.workbench.find_open;
    v.deck_md_find_open = v.workbench.find_open;
    if v.workbench.find_open {
        v.workbench.goto_line_open = false;
        v.focus_input_surface(IS::DeckMarkdownFind);
    }
}
fn trunc_at(s: &str, lim: usize) -> Option<&str> {
    let (i, _) = (s.len() > lim).then_some(s)?.char_indices().nth(lim)?;
    Some(&s[..i])
}
fn trash_deck_item(v: &mut Ws, target: &Path) {
    let f = v.deck_selected_full_path.as_ref();
    let cur = v.deck_draft_path.as_ref().or(f);
    let hit = |p: &PathBuf| p == target || p.starts_with(target);
    if (v.deck_dirty && cur.is_some_and(hit))
        || has_any_draft_lock_under(target)
        || DocumentSessionStore::global().has_dirty_under(target)
    {
        let m = "无法移至废纸篓：该路径下存在未保存的编辑草稿，请先保存或放弃";
        return v.coordinator.show_toast(m);
    }
    match trash_item_at_path(target) {
        Ok(()) => {
            if v.deck_selected_full_path.as_ref().is_some_and(hit) {
                v.workbench.detach_session();
                (v.deck_selected_full_path, v.deck_file_content) = (None, String::new());
                v.bump_deck_content_rev();
            }
            v.refresh_deck_files();
            v.coordinator.show_toast("✓ 已移至废纸篓");
        }
        Err(err) => v.coordinator.show_toast(err),
    }
}
fn set_md_mode(v: &mut Ws, mode: PM) {
    match mode {
        PM::Rendered => {
            v.workbench.set_editable_mode(false);
            (v.deck_preview_mode, v.active_input_surface) = (mode, None);
        }
        PM::Edit | PM::Raw => {
            v.deck_preview_mode = PM::Edit;
            let editable = v.workbench.is_writable();
            v.workbench.set_editable_mode(editable);
            if editable {
                return v.focus_input_surface(IS::DeckMarkdownEditor);
            }
        }
        PM::Split => {
            v.deck_preview_mode = mode;
            let editable = v.workbench.is_writable();
            v.workbench.set_editable_mode(editable);
            if editable {
                v.focus_input_surface(IS::DeckMarkdownEditor);
            }
            v.reset_deck_markdown_list_layout();
            v.workbench.sync_split_preview_to_editor();
        }
    }
    v.ensure_deck_markdown_cache();
}

pub fn render_active_drawer(
    v: &MainWs,
    pal: &ThemePalette,
    cx: MainWsCx<'_, '_>,
) -> impl IntoElement {
    match v.active_drawer {
        None => div().w(px(0.0)).ae(),
        Some(ActiveDrawer::Prompts) => prompts_drawer(v, pal, cx).ae(),
    }
}
/// Standalone File / Markdown / Diff Preview Window (`760×680`, `P0-6`).
pub fn render_standalone_file_preview_surface(
    v: &Ws,
    pal: &ThemePalette,
    cx: WsCx<'_, '_>,
) -> impl IntoElement {
    let dbl = |ev: &ClickEvent, w: &mut Window, _: &mut App| {
        crate::statusline::handle_titlebar_double_click(ev, 74.0, Some(28.0), w);
    };
    let d = idv("standalone-file-preview-body").size_full().pt(px(28.0));
    let d = d.bg(rgb(pal.drawer_bg)).col(0.0).on_click(dbl);
    d.child(deck_pane(v, pal, true, cx))
}
fn cached_prompts(v: &MainWs, c: C<'_>) -> (AK, String, Option<String>, usize, Rc<Vec<Pr>>) {
    let lim = v.prompts_limit.max(20);
    let Some(ss) = v.coordinator.active_session() else {
        return (AK::Shell, String::new(), None, 0, Rc::new(Vec::new()));
    };
    let tot = ss.prompts.len();
    let mut h = DefaultHasher::new();
    (ss.id.as_str(), tot, lim, c.2 as u8).hash(&mut h);
    for x in ss.prompts.iter().rev().take(lim) {
        x.hash(&mut h);
    }
    let key = h.finish();
    let mut cache = v.prompts_drawer_cache.borrow_mut();
    if cache.as_ref().is_none_or(|(k, _)| *k != key) {
        let unk = c.t("history.unknownTime");
        let fmt = |d: DateTime<_>| d.with_timezone(&Local).format("%H:%M:%S").to_string();
        let fts = |ts| DateTime::from_timestamp(ts, 0).map_or_else(|| unk.into(), fmt);
        let it = ss.prompts.iter().enumerate().rev().take(lim);
        let map = |(i, (ts, tx)): (usize, &(i64, String))| (i + 1, fts(*ts), tx.clone());
        *cache = Some((key, Rc::new(it.map(map).collect())));
    }
    let sid = ss.native_session_id.as_ref().unwrap_or(&ss.id).clone();
    let rc = Rc::clone(&cache.as_ref().unwrap().1);
    (ss.effective_agent_kind(), sid, Some(ss.id.clone()), tot, rc)
}
/// Floating Prompts Overlay Card (`⌘L`).
fn prompts_drawer(v: &MainWs, pal: &P, cx: MainWsCx<'_, '_>) -> impl IntoElement {
    let c = C::from_settings(&v.coordinator.settings, pal);
    let C(u, p, _, s) = c;
    let (fg, sec, m, ac) = c.cols();
    let (kind, raw_sid, live_sid, tot, vis) = cached_prompts(v, c);
    let rem = tot.saturating_sub(vis.len());
    let sh = trunc_at(&raw_sid, 13).filter(|_| raw_sid.chars().count() > 14);
    let short_sid = sh.map_or_else(|| raw_sid.clone(), |t| format!("{t}..."));
    let cw = (336.0 * s).min((v.last_window_width - 48.0).max(280.0));
    let ty = (36.0 * s).round() + 10.0 * s;
    let cnt = u.mono(tot.to_string(), 10.5, sec).pad(6.5 * s, 1.0 * s);
    let cnt = cnt.rounded_full().bg(c.bd(0.72));
    let br = c.ib("drawer-prompts-refresh", ic!("refresh"), 12.5, sec);
    let br = br.clk(cx, |v| _ = v.coordinator.tick(true));
    let bc = c.ib("drawer-prompts-close", ic!("xmark"), 12.5, sec);
    let bc = bc.clk(cx, |v| v.active_drawer = None);
    let r1l = u.row(7.0).child(u.icon(ic!("history"), 14.5, p.cyan));
    let r1l = r1l.children([u.b("Prompts", 14.0), cnt]);
    let r1 = btw(r1l, u.row(4.0).children([br, bc]));
    let sid_b = (!raw_sid.is_empty()).then(|| {
        let (sid, col) = (raw_sid.clone(), (sec, ha(p.card_bg, 0.9), c.bd(0.78)));
        let d = c.sbtn("prompts-copy-session-id", [7.5, 2.5, 5.5, 10.0], col);
        let d = d.font_family(MONO).hov_fg(fg);
        let ck = move |v: &mut MainWs, cx: MainWsCx<'_, '_>| {
            copy_clip_main(v, cx, &sid, format!("✓ 已复制会话 ID ({sid})"))
        };
        d.clk_cx(cx, ck).child(short_sid)
    });
    let sl = u.sec(format!("{} · 当前会话", kind.display_name()), 11.5);
    let r2l = u.row(6.0).clip();
    let r2l = r2l.children([u.dot(6.5, p.cyan), sl.ellip()]);
    let r2 = btw(r2l, div().children(sid_b)).gap(u.px(6.0));
    let hdr = u.col(8.0).w_full().pad(14.0 * s, 11.0 * s);
    let hdr = hdr.bb(c.bd(0.65)).children([r1, r2]);
    let ls = live_sid.as_ref();
    let mut items: Vec<El> = vis.iter().map(|it| prompt_card(v, it, ls, c, cx)).collect();
    if items.is_empty() {
        let ek = pick(kind == AK::Shell, "history.shell", "history.empty");
        items.push(u.m(c.t(ek), 12.0).py(u.px(30.0)).ae());
    }
    if rem > 0 {
        let (tx, cbg) = (format!("加载更多（剩余 {rem} 条）"), rgb(p.card_bg).into());
        let b = u.btn("prompts-load-more", tx, ac, cbg);
        let b = b.w_full().py(u.px(7.0)).centered().border_1();
        let b = b.border_color(c.bd(0.7));
        items.push(b.clk(cx, |v| v.prompts_limit += 30).ae());
    }
    let body = u.col(8.0).id("prompts-list-scroll").flex_1().p(u.px(14.0));
    let body = body.overflow_y_scroll().children(items);
    let ftxt = format!("共 {tot} 条 · 点击展开 · 悬停填回或复制");
    let foot = btw(ftxt, "⌘L").pad(14.0 * s, 8.5 * s);
    let foot = foot.bg(ha(p.topbar_bg, 0.55)).txt(10.5 * s, m);
    let foot = foot.border_t_1().border_color(c.bd(0.65));
    let card = idv("drawer-prompts-floating-card").absolute().top(px(ty));
    let card = card.right(u.px(12.0)).bottom(u.px(12.0)).w(px(cw));
    let card = card.surface_a(ha(p.modal_bg, 0.94), c.bd(0.85), 12.0 * s);
    let card = card.clip().col(0.0);
    let card = card.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
    card.c2(hdr, body).child(foot)
}
fn locate_prompt(v: &mut MainWs, sid: &str, text: &str) {
    let msg = match v.coordinator.locate_prompt_in_terminal(sid, text) {
        PLR::JumpedToLine(ln) => {
            v.route = MR::Workspace;
            format!("已定位至终端第 {} 行", ln + 1)
        }
        PLR::AltScreenActive => "全屏 TUI 运行中，无法滚动定位（可展开原文、复制或填回）".into(),
        PLR::ScrollbackEvicted => {
            "该发言已超出 5,000 行回滚缓冲（仍可展开原文、复制或填回）".into()
        }
        PLR::SessionNotLive => "当前终端未打开（仍可复制或填回）".into(),
    };
    v.coordinator.show_toast(msg);
}
fn prompt_card(v: &MainWs, it: &Pr, sid: Option<&String>, c: C<'_>, cx: MainCx<'_, '_>) -> El {
    let ((num, ts, text), C(u, p, l, s)) = ((it.0, it.1.as_str(), it.2.as_str()), c);
    let (_, sec, _, ac) = c.cols();
    let exp = v.prompts_expanded_indices.contains(&num);
    let lvs: Vec<&str> = text.lines().collect();
    let col_p = lvs.len() > 3 || text.chars().count() > 120;
    let cpv = || {
        let j = lvs[..lvs.len().min(3)].join("\n");
        format!("{}…", j.chars().take(120).collect::<String>())
    };
    let pv = (!exp && col_p).then(cpv);
    let pv = pv.unwrap_or_else(|| text.to_string());
    let (tc, ts_o) = (text.to_string(), text.to_string());
    let loc = sid.cloned().map(|sid| {
        let (lt, lb) = (tc.clone(), pick(l == Language::En, "Locate", "定位"));
        let b = cha(format!("pr-locate-{num}"), lb, ac, 0.16);
        b.clk_stop(cx, move |v, _| locate_prompt(v, &sid, &lt))
    });
    let (cid, clb) = (format!("pr-copy-{num}"), c.t("prompts.copy"));
    let cp = ch(cid, clb, sec, c.bd(0.5));
    let cp = cp.clk_stop(cx, move |v, cx| {
        copy_clip_main(v, cx, &tc, "✓ 已复制提示词")
    });
    let stg = u.row(3.5).id(SS::from(format!("pr-stage-{num}")));
    let stg = stg.prad(6.5 * s, 2.0 * s, 4.0 * s).bg(ha(ac, 0.22));
    let stg = stg.txt(10.5 * s, ac).cursor_pointer();
    let stg = stg.clk_stop(cx, move |v, _| {
        v.coordinator.paste_text_to_active(&ts_o, false);
        let msg = format!("已将 #{num} 填回终端输入行");
        v.coordinator.show_toast(msg);
    });
    let ic = u.icon(ic!("corner-down-left"), 10.5, ac);
    let stg = stg.c2(ic, c.t("prompts.stage"));
    let suf = pick(col_p, pick(exp, " · 收起", " · 展开"), "");
    let acts = u.row(5.0).children(loc).children([cp, stg]);
    let top = btw(u.c(format!("#{num} · {ts}{suf}"), 10.5, ac), acts);
    let pid = SS::from(format!("prompt-card-{num}"));
    let d = u.col(6.0).id(pid).w_full().p(u.px(10.0));
    let d = d.surface_a(rgb(p.card_bg).into(), c.bd(0.7), 9.0 * s);
    let d = d.cursor_pointer();
    let d = d.hover(move |st| st.border_color(ha(ac, 0.55)));
    let d = d.clk(cx, move |v| {
        if !v.prompts_expanded_indices.remove(&num) {
            v.prompts_expanded_indices.insert(num);
        }
    });
    let body = u.t(pv, 12.0).line_height(u.px(17.5));
    d.children([top, body]).ae()
}

/// A single navigable segment in the Project Deck file-explorer breadcrumb header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeckBreadcrumbSegment {
    pub label: String,
    pub target_focus_dir: Option<String>,
    pub is_current: bool,
}
fn focus_dir_parts(focus_dir: Option<&str>) -> Vec<&str> {
    let it = focus_dir.unwrap_or("").split('/').map(str::trim);
    it.filter(|p| !matches!(*p, "" | "." | "..")).collect()
}
pub fn build_deck_breadcrumb_segments(
    project_name: &str,
    focus_dir: Option<&str>,
) -> Vec<DeckBreadcrumbSegment> {
    let mk = |l: &str, d, c| DeckBreadcrumbSegment {
        label: l.into(),
        target_focus_dir: d,
        is_current: c,
    };
    let parts = focus_dir_parts(focus_dir);
    let mut segs = vec![mk(project_name, None, parts.is_empty())];
    for (i, &part) in parts.iter().enumerate() {
        segs.push(mk(part, Some(parts[..=i].join("/")), i + 1 == parts.len()));
    }
    segs
}
pub fn parent_focus_dir(focus_dir: Option<&str>) -> Option<Option<String>> {
    let parts = focus_dir_parts(focus_dir);
    match parts.len() {
        0 => None,
        1 => Some(None),
        n => Some(Some(parts[..n - 1].join("/"))),
    }
}
pub fn resolve_existing_focus_dir(project_root: &Path, focus_dir: Option<&str>) -> Option<String> {
    let p = focus_dir_parts(focus_dir);
    let mut it = (1..=p.len()).rev().map(|n| p[..n].join("/"));
    it.find(|r| project_root.join(r).is_dir())
}

/// Full-Stage Project Deck (`⌘O`, `#project-review-deck`).
pub fn render_project_deck_stage(v: &Ws, pal: &ThemePalette, cx: WsCx<'_, '_>) -> impl IntoElement {
    let (c, orig) = (
        C::new(v, pal),
        (v.embedded_stage_origin_x(), v.embedded_stage_origin_y()),
    );
    let right = if v.deck_selected_full_path.is_some() {
        deck_pane(v, pal, false, cx).ae()
    } else {
        empty_stage(c, cx).ae()
    };
    let dm = cx.listener(|v, _, w, cx| {
        v.notify_focused_in_split(w, cx);
        if v.deck_context_menu.take().is_some() {
            cx.notify();
        }
    });
    let sp = splitter("deck-nav-splitter", pal, cx, |v| {
        v.dragging_deck_splitter = true
    });
    let menu = v.deck_context_menu.clone();
    let menu = menu.map(|(it, x, y)| ctx_menu(v, it, (x, y), c, cx));
    let d = idv("project-review-deck").f1().h_full().clip().relative();
    let d = d.bg(rgb(pal.drawer_bg)).frow();
    let d = d.on_mouse_down(MouseButton::Left, dm);
    let d = d.when(!v.deck_nav_collapsed, |el| {
        el.children([deck_nav(v, c, orig, cx), sp])
    });
    d.child(right).children(menu)
}
fn deck_nav(v: &Ws, c: C<'_>, orig: (f32, f32), cx: WsCx<'_, '_>) -> SD {
    let (C(u, p, _, s), mode, sh) = (c, v.deck_mode, v.deck_show_hidden);
    let (fg, sec, m, ac) = c.cols();
    let fdir = (mode == DM::Files).then_some(v.deck_focus_dir.as_deref());
    let fdir = fdir.flatten();
    let root = v.current_deck_root();
    let nm = |o: Option<&Path>, d: &str| {
        let f = |n: &OsStr| n.to_string_lossy().into_owned();
        o.and_then(Path::file_name).map_or_else(|| d.into(), f)
    };
    let proj = nm(root.as_deref(), "project");
    let par = nm(root.as_deref().and_then(Path::parent), "~");
    let crumbs = build_deck_breadcrumb_segments(&proj, fdir);
    let cur = crumbs.last().map(|seg| seg.label.clone()).unwrap_or(proj);
    let (fcnt, chgs) = (v.deck_files.len(), v.deck_changes.clone());
    let nav_w = v.computed_deck_nav_width();
    let tab = |id: &'static str, on: bool| {
        let (bg, bd) = (oa(on, p.row_active_bg, 0.9), oa(on, p.border_active, 0.45));
        let (tc, fw) = (pick(on, fg, sec), pick(on, FW::BOLD, FW::MEDIUM));
        let d = idv(id).flex_1().py(u.px(4.5)).surface_a(bg, bd, 6.0 * s);
        let d = d.centered().txt(11.5 * s, tc).font_weight(fw);
        d.cursor_pointer()
    };
    let ccnt = chgs.len();
    let (cfg, cbg) = pick(ccnt > 0, (p.warning, ha(p.warning, 0.22)), (m, c.bd(0.65)));
    let chg_b = u.mono(ccnt.to_string(), 9.5, cfg).pad(5.5 * s, 0.5 * s);
    let chg_b = chg_b.rounded_full().bg(cbg);
    let tf = tab("deck-tab-files", mode == DM::Files);
    let tf = tf.clk(cx, |v| deck_op(v, 0));
    let tf = tf.child(tk!(d c, "tab.files"));
    let tc = tab("deck-tab-changes", mode == DM::Changes);
    let tc = tc.flex_row().gap(u.px(5.0));
    let tc = tc.clk_cx(cx, Ws::request_switch_deck_to_changes);
    let tc = tc.c2(tk!(d c, "tab.changes"), chg_b);
    let (hid_ic, hid_tip_k) = hidden_files_toggle_visual(sh);
    let hid_tip = SS::from(c.t(hid_tip_k).to_string());
    let (t_bg, t_bd, t_fg) = (p.modal_bg, p.border_subtle, fg);
    let (h_bg, h_bd, h_hov) = pick(
        sh,
        (ha(ac, 0.20), ha(ac, 0.50), ha(ac, 0.28)),
        (tb(), tb(), c.hbg()),
    );
    let bh = idv("deck-toggle-hidden").wh(26.0 * s, 26.0 * s);
    let bh = bh.flex_shrink_0().centered().cursor_pointer();
    let bh = bh.surface_a(h_bg, h_bd, 6.0).hv(h_hov);
    let bh = bh.child(u.icon(hid_ic, 13.0, pick(sh, ac, m)));
    let bh = bh.tooltip(move |_, cx| {
        let text = hid_tip.clone();
        cx.new(|_| DeckTooltip {
            text,
            bg: t_bg,
            bd: t_bd,
            fg: t_fg,
            scale: s,
        })
        .into()
    });
    let bh = bh.clk_stop(cx, |v, _| deck_op(v, 1));
    let br = c.ib("deck-refresh", ic!("refresh"), 13.0, m);
    let br = br.flex_shrink_0().clk(cx, Ws::refresh_deck_files);
    let hdr_acts = u.row(3.0).flex_shrink_0().c2(bh, br);
    let tabs = c.cap(2.5, 8.0, 0.7).flex_1().children([tf, tc]);
    let hdr = btw(tabs, hdr_acts).h(u.px(44.0));
    let hdr = hdr.px(u.px(10.0)).bb(c.bd(0.6)).gap(u.px(6.0));
    let ce = crumbs.into_iter().enumerate().flat_map(|(i, seg)| {
        let tgt = seg.target_focus_dir.clone();
        let sep = div().text_color(ha(m, 0.55)).px(u.px(1.5)).child("›").ae();
        let xw = pick(seg.is_current, 3.5, 4.0) * s;
        let b = idv(format!("deck-crumb-{i}")).prad(xw, 1.0 * s, 4.0 * s);
        let b = b.child(seg.label);
        let el = if seg.is_current {
            b.font_weight(FW::BOLD).text_color(rgb(fg))
        } else {
            let b = b.text_color(rgb(m)).hov_bf(ha(p.row_hover_bg, 0.85), fg);
            b.clk(cx, move |v| v.enter_deck_dir(tgt.clone()))
        };
        [sep, el.ae()]
    });
    let bc = idv("deck-root-dir-row").w_full().pad(12.0 * s, 6.5 * s);
    let bc = bc.bb(c.bd(0.45)).frow().flex_wrap().items_center();
    let bc = bc.gap_x(u.px(3.0)).gap_y(u.px(2.5)).font_family(MONO);
    let par_el = div().text_color(ha(m, 0.78)).child(par);
    let bc = bc.text_size(u.px(11.0)).child(par_el).children(ce);
    let fc = (mode == DM::Files).then(|| {
        let up = parent_focus_dir(fdir).map(|up| {
            let d = u.mono("↑", 10.5, m).id("deck-nav-up-parent");
            let d = d.prad(5.0 * s, 1.5 * s, 4.5 * s);
            let d = d.hov_bf(ha(p.row_hover_bg, 0.9), fg);
            d.clk_stop(cx, move |v, _| v.enter_deck_dir(up.clone()))
        });
        let fl = u.row(6.5).f1().child(u.icon(ic!("chevron-down"), 10.0, m));
        let ic = u.icon(ic!("folder"), 13.0, p.file_icons.root_folder);
        let fl = fl.c2(ic, u.b(cur, 12.0).ellip());
        let d = idv("deck-root-folder-card")
            .flex()
            .items_center()
            .justify_between();
        let d = d.child(fl).children(up);
        let d = d.mb(u.px(3.0)).pl(u.px(9.0)).pr(u.px(6.0)).py(u.px(4.5));
        d.gap(u.px(6.0))
            .surface_a(rgb(p.card_bg).into(), c.bd(0.65), 7.5 * s)
    });
    let ls: Vec<El> = match mode {
        DM::Files if fcnt == 0 => vec![u.m(c.t("files.empty"), 12.0).p(u.px(12.0)).ae()],
        DM::Files => {
            let pc = *p;
            let pr = cx.processor(move |v, r: Range<usize>, _, cx| {
                let ur = Ui::new(s, &pc);
                let f = |i| v.deck_files.get(i).cloned();
                let g = |it| file_row(v, it, orig, ur, cx);
                r.filter_map(f).map(g).collect()
            });
            vec![uniform_list("deck-tree-rows", fcnt, pr).fh().w_full().ae()]
        }
        DM::Changes if chgs.is_empty() => {
            let ttl = lbl(tk!(d c, "changes.cleanTitle"), 12.5, p.ready);
            let ic = icon_svg(ic!("check"), 13.5, p.ready);
            let ok = div().row(6.0).c2(ic, ttl);
            let go_l = tk!(d c, "changes.browseFiles");
            let go = cha("deck-empty-go-files", go_l, ac, 0.16).mt(px(4.0));
            let go = go.hv(ha(ac, 0.26)).clk(cx, |v| deck_op(v, 0));
            let sub = lbl(tk!(d c, "changes.cleanSubtitle"), 11.0, m);
            let bx = div().p(px(18.0)).col(6.0).items_start();
            vec![bx.children([ok, sub]).child(go).ae()]
        }
        DM::Changes => {
            let sel = v.deck_selected_rel_path.as_deref();
            chgs.into_iter().map(|g| chg_row(g, sel, u, cx)).collect()
        }
    };
    let sc = u.col(2.5).id("deck-nav-scroll").fh().p(u.px(8.0));
    let sc = sc.when(mode == DM::Changes, |el| el.overflow_y_scroll());
    let sc = sc.children(fc).children(ls);
    let nav = pane("deck-nav-pane", nav_w, p.drawer_bg, c.bd(0.65), false);
    nav.c2(hdr, bc).child(sc)
}
fn file_row(v: &Ws, it: ProjectFileItem, orig: (f32, f32), u: Ui<'_>, cx: Cx<'_, '_>) -> El {
    let (s, p) = (u.s, u.pal);
    let sel = v.deck_selected_rel_path.as_deref() == Some(it.rel_path.as_str());
    let exp = v.deck_expanded_dirs.contains(&it.rel_path);
    let (ic_p, ic_c) = file_icon_and_color(&it.full_path, it.is_dir, exp, p);
    let (dir, rc) = (it.is_dir, it.rel_path.clone());
    let (fc, ci) = (it.full_path.clone(), it.clone());
    let rclk = cx.listener(move |v, ev: &MouseDownEvent, w, cx| {
        cx.stop_propagation();
        v.notify_focused_in_split(w, cx);
        let x = (f32::from(ev.position.x) - orig.0).max(8.0);
        let y = (f32::from(ev.position.y) - orig.1).max(32.0);
        v.deck_context_menu = Some((ci.clone(), x, y));
        cx.notify();
    });
    let lclk = cx.listener(move |v, ev: &ClickEvent, _, cx| {
        v.deck_context_menu = None;
        if dir {
            v.handle_deck_dir_click(&rc, ev.click_count());
            cx.notify();
        } else {
            v.deck_last_dir_click = None;
            v.request_open_file_in_deck(fc.clone(), cx);
        }
    });
    let chv = dir.then(|| {
        let rt = it.rel_path.clone();
        let d = idv(format!("deck-chevron-{}", it.rel_path)).wh(14.0 * s, 14.0 * s);
        let d = d.rounded(u.px(3.0)).centered().clk_stop(cx, move |v, _| {
            (v.deck_context_menu, v.deck_last_dir_click) = (None, None);
            v.toggle_deck_dir(&rt);
        });
        let ci = pick(exp, ic!("chevron-down"), ic!("chevron-right"));
        d.child(u.icon(ci, 9.5, p.text_muted))
    });
    let pl = u.px(8.0 + (it.depth as f32) * 14.0);
    let fid = SS::from(format!("deck-file-{}", it.rel_path));
    let d = u.row(6.0).id(fid).w_full().ml(u.px(10.0)).pl(pl);
    let d = d.pr(u.px(8.0)).py(u.px(5.0)).rounded_r(u.px(6.5));
    let d = d.border_l_1().border_color(u.a(p.border_subtle, 0.45));
    let (bg, hbg) = (oa(sel, p.row_active_bg, 0.88), ha(p.row_hover_bg, 0.65));
    let d = d.bg(bg).hv(hbg);
    let d = d.on_mouse_down(MouseButton::Right, rclk).on_click(lclk);
    let hidden_entry = it.name.starts_with('.');
    let fg = pick(
        sel,
        p.text_primary,
        pick(hidden_entry, p.text_muted, p.text_secondary),
    );
    let fw = pick(sel, FW::SEMIBOLD, FW::NORMAL);
    let nm = u.c(it.name, 12.0, fg).font_weight(fw).ellip();
    d.children(chv).c2(u.icon(ic_p, 13.0, ic_c), nm).ae()
}
fn chg_row(chg: GitChangeItem, sel: Option<&str>, u: Ui<'_>, cx: Cx<'_, '_>) -> El {
    let p = u.pal;
    let on = sel == Some(chg.rel_path.as_str());
    let (rc, rt) = (chg.rel_path.clone(), chg.rel_path.clone());
    let c2 = pick(chg.status.contains('D'), p.danger, p.warning);
    let col = pick(chg.status.contains(['A', '?']), p.ready, c2);
    let at = idv(format!("deck-chg-at-{rt}")).px(px(4.5));
    let at = at.rounded(px(3.5)).txt(10.0, p.text_muted).hov_fg(p.accent);
    let at = at.on_click(cx.listener(move |v, _, w, cx| {
        cx.stop_propagation();
        throw_cite(v, &rt, None, true, Some(w), cx);
    }));
    let bdg = badge(chg.status, col, 0.18, 10.0);
    let rhs = div().row(4.0).c2(at.child("@"), bdg);
    let r = btw(u.trunc(chg.rel_path, 11.5, p.text_primary), rhs);
    let r = r.id(SS::from(format!("deck-chg-{rc}"))).prad(7.0, 5.0, 6.0);
    let r = r.bg(oa(on, p.row_active_bg, 0.92)).gap(px(6.0));
    let r = r.hv(rgb(p.row_hover_bg).into());
    let ck =
        move |v: &mut Ws, cx: WsCx<'_, '_>| v.request_open_git_diff_in_deck(rc.clone(), false, cx);
    r.clk_cx(cx, ck).ae()
}
fn empty_stage(c: C<'_>, cx: Cx<'_, '_>) -> Div {
    let p = c.1;
    let c1 = C(Ui::new(1.0, p), p, c.2, 1.0);
    let nid = "deck-empty-toggle-nav";
    let bn = c1.ib(nid, ic!("sidebar-left"), 13.5, p.text_secondary);
    let bn = bn.clk(cx, |v| v.deck_nav_collapsed = !v.deck_nav_collapsed);
    let bc = c1.close("deck-empty-close-btn", 13.5, cx);
    let hdr = div().hbar((12.0, 8.0), tb(), c.bd(0.6)).c2(bn, bc);
    let ic = icon_svg(ic!("review-deck"), 28.0, p.text_muted);
    let body = div().flex_1().col(10.0).items_center().justify_center();
    let msg = c.0.m(tk!(d c, "empty.selectFile"), 13.0);
    div().fcol().children([hdr, body.c2(ic, msg)])
}
fn run_ctx_act(code: u8, it: &ProjectFileItem, sid: Option<String>, v: &mut Ws, cx: WsCx<'_, '_>) {
    v.deck_context_menu = None;
    match code {
        0 => v.request_open_file_in_deck(it.full_path.clone(), cx),
        1 => open_def(v, &it.full_path, "toast.deck.openedDefaultApp"),
        2 => open_preview_win(cx, it.full_path.clone(), sid),
        3 => v.enter_deck_dir(Some(it.rel_path.clone())),
        4 => throw_cite(v, &it.rel_path, None, false, None, cx),
        5 => trash_deck_item(v, &it.full_path),
        6 => copy_clip(v, cx, &it.name, "✓ 已复制名称"),
        7 | 8 => {
            let p = it.full_path.to_string_lossy();
            let s = pick(code == 7, it.rel_path.as_str(), p.as_ref());
            copy_clip(v, cx, s, trf(v, "toast.deck.copiedPath", &[s]));
        }
        9 => open_macos_quicklook(&it.full_path),
        10 => reveal_in_finder(&it.full_path),
        _ => v.refresh_deck_files(),
    }
}
fn ctx_menu(v: &Ws, it: ProjectFileItem, pos: (f32, f32), c: C<'_>, cx: Cx<'_, '_>) -> SD {
    const TAIL: [(&str, &str, u8); 8] = [
        ("dctx-insert-term", "files.insertPath", 4),
        ("dctx-trash", "移至废纸篓", 5),
        ("dctx-copy-name", "files.copyName", 6),
        ("dctx-copy-rel", "files.copyRelative", 7),
        ("dctx-copy-abs", "files.copyPath", 8),
        ("dctx-quicklook", "files.preview", 9),
        ("dctx-reveal-finder", "files.revealInFileManager", 10),
        ("dctx-refresh", "files.refresh", 11),
    ];
    let sid = v.coordinator.active_session_id.clone();
    let head: &[(&str, &str, u8)] = if it.is_dir {
        &[("dctx-focus-dir", "files.focusDirectory", 3)]
    } else {
        &[
            ("dctx-preview", "deck.primaryAction.openSpace", 0),
            ("dctx-default-app", "files.open", 1),
            ("dctx-popout", "独立窗口打开 ↗", 2),
        ]
    };
    let (hbg, s) = (c.hbg(), c.3);
    let rows = head.iter().chain(&TAIL).map(|&(id, k, code)| {
        let (it, sc, tx) = (it.clone(), sid.clone(), pick(k.contains('.'), c.t(k), k));
        let d = idv(id).w_full().prad(9.5 * s, 5.5 * s, 6.0 * s);
        let d = d.txt(11.5 * s, c.1.text_primary).hv(hbg);
        let ck = move |v: &mut Ws, cx: WsCx<'_, '_>| run_ctx_act(code, &it, sc.clone(), v, cx);
        d.clk_cx(cx, ck).child(tx)
    });
    let m = c.0.col(2.0).id("deck-file-context-menu").absolute();
    let m = m.left(px(pos.0)).top(px(pos.1)).w(c.0.px(206.0));
    let m = m.p(c.0.px(6.0));
    let m = m.surface_a(
        rgb(c.1.modal_bg).into(),
        ha(c.1.border_active, 0.7),
        9.0 * s,
    );
    let m = m.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
    m.children(rows)
}

/// Markdown outline max width: `clamp(round(min(0.36 * W, W - 440)), 160, 360)`.
pub fn compute_markdown_toc_max_width(preview_avail_w_px: f32, scale: f32) -> f32 {
    let w = (preview_avail_w_px / scale.max(0.5)).max(0.0);
    (0.36 * w).min(w - 440.0).round().clamp(160.0, 360.0)
}
/// Markdown outline visibility (`W >= 820` in rendered Markdown mode when enabled) and pixel width.
pub fn compute_markdown_toc_layout(
    preview_avail_w_px: f32,
    scale: f32,
    saved_toc_w: f32,
    show_toc: bool,
    is_md_rendered: bool,
) -> (bool, f32) {
    let z = scale.max(0.5);
    let vis = is_md_rendered && show_toc && (preview_avail_w_px / z).max(0.0) >= 820.0;
    let mx = compute_markdown_toc_max_width(preview_avail_w_px, z);
    let w = pick(saved_toc_w.is_finite(), saved_toc_w, 196.0).clamp(160.0, mx) * z;
    (vis, w)
}
fn preview_column_width(cx: &App, font_size: f32) -> f32 {
    let ts = cx.text_system();
    let f = ts.resolve_font(&gpui::TextStyle::default().font());
    let cw = ts.ch_advance(f, px(font_size));
    120.0 * cw.map_or(font_size * 0.5, f32::from)
}

struct Dl(Option<String>, bool, f32, f32, bool);
fn deck_pane(v: &Ws, pal: &P, sa: bool, cx: WsCx<'_, '_>) -> Div {
    let Some(fp) = v.deck_selected_full_path.as_ref() else {
        return div().flex_1();
    };
    let (c, st) = (C::new(v, pal), &v.coordinator.settings);
    let wv = (!sa).then(|| v.active_deck_webview_url(pal)).flatten();
    let stage_w = v.embedded_stage_width();
    let pw = v.computed_deck_nav_width() + 4.0;
    let aw = pick(
        sa,
        stage_w,
        (stage_w - pick(v.deck_nav_collapsed, 0.0, pw)).max(0.0),
    );
    let md_r = (v.deck_mode, v.deck_selected_kind) == (DM::Files, FK::Markdown)
        && matches!(v.deck_preview_mode, PM::Rendered | PM::Split);
    let (tv, tw) =
        compute_markdown_toc_layout(aw, c.3, st.preview_toc_width, v.deck_show_toc, md_r);
    let md_w = pick(tv, aw - tw - pick(sa, 0.0, 4.0), aw).max(200.0);
    let dl = Dl(wv, tv, tw, md_w, sa);
    let bd = deck_body(v, fp, &dl, c, cx);
    let body = div().w_full().fill().clip().frow().child(bd);
    let body = body.when(dl.1, |el| {
        let sp = splitter("deck-toc-splitter", pal, cx, |v| {
            v.dragging_toc_splitter = true
        });
        let el = el.when(!sa, |es| es.child(sp));
        el.child(toc_pane(v, dl.2, c, cx))
    });
    let hdr = deck_header(v, fp, &dl, c, cx);
    let bans = deck_banners(v, fp, sa, c, cx);
    let status_bar = (v.deck_mode == DM::Files && !v.deck_viewing_diff)
        .then(|| render_workbench_status_bar(v, pal))
        .flatten();
    let sh = div().fcol().clip().bg(rgb(pal.window_bg));
    sh.child(hdr).children(bans).child(body).children(status_bar)
}
fn set_full_w(v: &mut Ws, full: bool) {
    if v.coordinator.settings.preview_full_width != full {
        v.coordinator.settings.preview_full_width = full;
        v.coordinator.save_settings();
        v.reset_deck_markdown_list_layout();
    }
}
fn reading_cluster(v: &Ws, is_md: bool, c: C<'_>, cx: Cx<'_, '_>) -> SD {
    let (u, st) = (c.0, &v.coordinator.settings);
    let mut xs: Vec<El> = Vec::with_capacity(4);
    let ws = [
        ("deck-md-w", "preview.width.full", true),
        ("deck-md-column", "preview.width.focused", false),
    ];
    for (id, k, full) in ws {
        let b = c.seg(id, c.t(k), st.preview_full_width == full, 2);
        xs.push(b.clk(cx, move |v| set_full_w(v, full)).ae());
    }
    if is_md {
        let ol = tk!(d c, "outline.toggle");
        let b = c.seg("deck-md-toc-toggle", ol, v.deck_show_toc, 2);
        xs.extend([u.div_v(14.0).ae(), b.clk(cx, |v| deck_op(v, 3)).ae()]);
    }
    let cap = c.cap(2.5, 7.5, 0.75).id("deck-md-reading-cluster");
    cap.children(xs)
}
fn deck_header(v: &Ws, fp: &Path, dl: &Dl, c: C<'_>, cx: Cx<'_, '_>) -> Div {
    let C(u, p, l, s) = c;
    let (fg, sec, _, ac) = c.cols();
    let (dm, pm, k) = (v.deck_mode, v.deck_preview_mode, v.deck_selected_kind);
    let fl = dm == DM::Files;
    let (md, csv) = (fl && k == FK::Markdown, fl && k == FK::Csv);
    let sw = md || csv;
    let (fic, fcol) = file_icon_and_color(fp, false, false, p);
    let rel = v.deck_selected_rel_path.clone().unwrap_or_default();
    let nav_b = (!dl.4).then(|| {
        let (cl, nid) = (v.deck_nav_collapsed, "deck-toggle-nav-btn");
        let b = c.ib(nid, ic!("sidebar-left"), 14.0, pick(cl, ac, sec));
        b.bg(oa(cl, ac, 0.18)).clk(cx, |v| deck_op(v, 2))
    });
    let rel_el = Some(u.mono(rel, 11.5, sec).ellip());
    let dty_el = (fl && (v.deck_dirty || v.workbench.is_dirty())).then(|| {
        let lb = format!("● {}", tk!(e c, "statusUnsaved"));
        u.tag(lb, p.warning, 0.20).id("deck-md-status-badge")
    });
    let lbox = u.row(8.0).f1().clip().children(nav_b);
    let lbox = lbox.child(u.icon(fic, 15.0, fcol));
    let lbox = lbox.children(rel_el).children(dty_el);
    let compact_hdr = v.embedded_in_split && dl.3 < 600.0 * s;
    let mut rt: Vec<El> = Vec::with_capacity(9);
    if md {
        let (r0, r1) = (c.t("preview.mode.reading"), c.t("preview.mode.source"));
        let sp = pick(l == Language::En, "Split", "分屏");
        let ed = matches!(pm, PM::Edit | PM::Raw);
        let ts = [
            ("deck-vm-prev", r0, pm == PM::Rendered, PM::Rendered),
            ("deck-vm-src", r1, ed, PM::Edit),
            ("deck-md-enter-split", sp, pm == PM::Split, PM::Split),
        ];
        rt.push(c.seg_cap(0, &ts, cx, set_md_mode).ae());
    } else if csv {
        let l0 = tk!(d c, "mode.table");
        let rw = tk!(d c, "mode.raw");
        let (e, n) = (pm == PM::Edit, PM::Edit);
        let ts = [
            ("deck-vm-csv-tbl", l0, !e, PM::Rendered),
            ("deck-vm-csv-raw", rw, e, n),
        ];
        rt.push(c.seg_cap(1, &ts, cx, |v, m| v.deck_preview_mode = m).ae());
    }
    rt.extend((!compact_hdr && sw).then(|| reading_cluster(v, md, c, cx).ae()));
    let cbg = ha(p.card_bg, 0.85);
    if fl && matches!(k, FK::Html | FK::Svg) && v.deck_live_url_override.is_none() {
        let src = pm == PM::Raw;
        let (tx, bg) = (pick(src, "预览", "源码"), pick(src, ha(ac, 0.24), cbg));
        let nm = pick(src, PM::Rendered, PM::Raw);
        let b = u.btn("deck-web-toggle-src", tx, fg, bg);
        rt.push(b.clk(cx, move |v| v.deck_preview_mode = nm).ae());
    }
    if dl.0.is_some() {
        let ck = cx.listener(|v, _, _, _| reload_wv(v.window_uid));
        let b = u.btn("deck-webview-reload", "↻", sec, cbg);
        rt.push(b.on_click(ck).ae());
    }
    if v.is_embedded() && !dl.1 {
        rt.push(c.close("deck-close-btn", 13.0, cx).ae());
    }
    let hdr = btw(lbox, u.row(6.5).flex_shrink_0().children(rt));
    let hdr = hdr.h(u.px(44.0)).px(u.px(14.0)).bg(rgb(c.1.topbar_bg));
    hdr.bb(c.bd(0.65)).gap(u.px(8.0))
}
fn deck_banners(v: &Ws, _fp: &Path, sa: bool, c: C<'_>, cx: WsCx<'_, '_>) -> Vec<El> {
    let (p, (fg, sec, _, ac)) = (c.1, c.cols());
    let mut out = Vec::new();
    if v.pending_unsaved_md_action.is_some() {
        let ps = [
            ("md-unsaved-save-btn", "保存", true, p.ready, 0.26),
            ("md-unsaved-discard-btn", "不保存", false, p.danger, 0.22),
        ];
        let pair = ps.into_iter().map(|(id, tx, sv, col, a)| {
            let ck = cx.listener(move |v, _, w, cx| v.resolve_unsaved_md_prompt(sv, w, cx));
            cha(id, tx, col, a).on_click(ck)
        });
        let can = c.ch("md-unsaved-cancel-btn", "取消", sec);
        let can = can.clk(cx, |v| v.pending_unsaved_md_action = None);
        let row = div().row(6.0).children(pair).child(can);
        let msg = tk!(e c, "closePromptTitle");
        out.push(bar(p.warning, [0.16, 0.55, 11.5], msg, Some(row)));
    }
    let show_wb_bars = v.deck_mode == DM::Files
        && !v.deck_viewing_diff
        && v.workbench.is_active()
        && !(v.deck_selected_kind == FK::Csv && v.deck_preview_mode != PM::Edit)
        && !(matches!(v.deck_selected_kind, FK::Html | FK::Svg)
            && v.deck_preview_mode == PM::Rendered);
    if show_wb_bars {
        out.extend(render_workbench_bars(v, p, cx));
    }
    if v.deck_external_conflict || v.workbench.has_conflict() {
        let rel = v.deck_selected_rel_path.clone().unwrap_or_default();
        let (ol, rll) = (tk!(e c, "conflictOverwrite"), tk!(e c, "conflictReload"));
        let ow = ch("md-conflict-overwrite", ol, fg, ha(p.danger, 0.28));
        let ow = ow.clk(cx, |v| _ = v.save_deck_markdown_file_with_overwrite(true));
        let rl = c.ch("md-conflict-reload", rll, fg);
        let rl = rl.clk(cx, Ws::reload_deck_file_from_disk);
        let save_as = c.ch("md-conflict-save-as", "另存副本", p.info).clk_cx(cx, |v, cx| {
            match v.workbench.save_as_copy("conflict-copy") {
                Ok(path) => {
                    v.refresh_deck_files();
                    v.toast_n(
                        format!(
                            "✓ 已另存冲突副本：{}",
                            path.file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        ),
                        cx,
                    );
                }
                Err(e) => v.toast_n(e.user_message(), cx),
            }
        });
        let dl = tk!(e c, "conflictViewDiff");
        let df = (!sa).then(|| {
            let b = c.ch("md-conflict-diff", dl, ac);
            let ck = move |v: &mut Ws, cx: WsCx<'_, '_>| {
                v.request_open_git_diff_in_deck(rel.clone(), true, cx)
            };
            b.clk_cx(cx, ck)
        });
        let row = div().row(5.0).children([ow, rl, save_as]).children(df);
        let msg = tk!(e c, "conflictMessage");
        out.push(bar(p.danger, [0.16, 0.5, 11.0], msg, Some(row)));
    } else if v.deck_save_error.is_some() {
        let (msg, rtl) = (tk!(e c, "saveErrorMessage"), tk!(e c, "saveErrorRetry"));
        let rt = ch("md-save-error-retry", rtl, fg, ha(p.warning, 0.28));
        let rt = rt.clk(cx, |v| _ = v.save_deck_markdown_file());
        out.push(bar(p.danger, [0.16, 0.5, 11.0], msg, Some(div().child(rt))));
    }
    out
}
fn sync_wv(uid: u64, b: Bounds<Pixels>, url: &str, dark: bool) {
    let (o, s) = (b.origin, b.size);
    let (x, y, w, h) = (o.x.into(), o.y.into(), s.width.into(), s.height.into());
    crate::remote_hooks::sync_preview_webview_bridged(uid, true, x, y, w, h, Some(url), dark);
}
fn deck_body(v: &Ws, fp: &Path, dl: &Dl, c: C<'_>, cx: WsCx<'_, '_>) -> El {
    let (p, st, txt) = (c.1, &v.coordinator.settings, v.deck_file_content.as_str());
    let (fl, pm) = (v.deck_mode == DM::Files, v.deck_preview_mode);
    let k = v.deck_selected_kind;
    let fs = st.preview_font_scale.clamp(0.80, 1.50);
    let us = st.ui_scale.max(0.75);
    let max_col_w = (!st.preview_full_width)
        .then(|| preview_column_width(cx, WORKBENCH_MD_BODY_FONT_SIZE * us * fs));
    if let Some(url) = dl.0.clone() {
        let uid = v.window_uid;
        let dark = !p.is_light();
        let cv = canvas(
            move |b, _, _| b,
            move |b, _, _, _| sync_wv(uid, b, &url, dark),
        );
        return div().full().child(cv.size_full()).ae();
    }
    match (fl, k, pm) {
        (true, FK::Image, _) | (true, FK::Svg, _) if k == FK::Image || pm != PM::Raw => {
            img_body(v, fp, c, cx)
        }
        (true, FK::Html, _) => {
            let (hp, obl) = (fp.to_path_buf(), tk!(d c, "html.openBrowser"));
            let ob = cha("deck-html-open-browser", obl, p.accent, 0.22);
            let ob = ob.clk(cx, move |v| open_def(v, &hp, "toast.deck.openedBrowser"));
            let hdr = div().hbar((12.0, 8.0), rgb(p.card_bg).into(), c.bd(0.6));
            let ttl = lbl("HTML 页面预览与源码审查", 11.5, p.text_secondary);
            let code_el = render_workbench_body(v, p, None, cx).unwrap_or_else(|| div().ae());
            div()
                .full()
                .col(0.0)
                .children([hdr.c2(ttl, ob).ae(), code_el])
                .ae()
        }
        (true, FK::Csv, _) if pm != PM::Edit => {
            let tbl = csv_table(v, txt, fs, p, cx);
            let cw = preview_column_width(cx, 11.5 * fs);
            let inner = div().fh().w_full().col(0.0);
            let inner = inner.when(!st.preview_full_width, |el| el.max_w(px(cw)).mx_auto());
            let w = idv("deck-csv-table-wrap").fh().h_full().p(px(16.0));
            w.col(0.0).child(inner.child(tbl)).ae()
        }
        _ if v.deck_mode == DM::Changes => {
            let (rev, m) = (v.deck_content_rev, v.deck_diff_view_mode);
            r_diff(v, DiffCacheSlot::Deck, rev, txt, m, p, cx).ae()
        }
        _ => render_workbench_body(v, p, max_col_w, cx).unwrap_or_else(|| {
            div()
                .full()
                .p(px(16.0))
                .text_color(rgb(p.text_muted))
                .child(txt.to_string())
                .ae()
        }),
    }
}
fn open_img_lb(v: &mut Ws, p: &Path, cx: WsCx<'_, '_>) {
    let f = |n: &OsStr| n.to_string_lossy().into_owned();
    let cap = p.file_name().map_or_else(String::new, f);
    v.lightbox_request_gen = v.lightbox_request_gen.wrapping_add(1);
    match ImageLightboxState::try_open(p.to_path_buf(), cap) {
        Ok(s) => {
            v.image_lightbox = Some(s);
            v.notify_host_if_embedded(cx);
        }
        Err(e) => v.toast_n(e, cx),
    }
}
fn img_body(v: &Ws, path: &Path, c: C<'_>, cx: Cx<'_, '_>) -> El {
    let (p, z) = (c.1, v.deck_image_zoom);
    let nat = match crate::lightbox::validate_local_image_texture_budget(path) {
        Ok(n) => n,
        Err(err) => {
            let b = div().max_w(px(480.0)).p(px(16.0));
            let b = b.tint(p.warning, 0.14, 0.45, 10.0);
            let b = b.txt(12.5, p.warning).child(format!("⚠ {err}"));
            let sc = idv("deck-img-guard-scroll").full().p(px(24.0));
            return sc.centered().child(b).ae();
        }
    };
    let cl = |n: u32| ((n as f32) * z).clamp(64.0, 2400.0);
    let (dw, dh) = match (z <= 0.01, nat) {
        (true, Some((w, h))) => fit_image_size(w, h, 760.0, 560.0),
        (true, None) => (640.0, 420.0),
        (false, Some((w, h))) => (cl(w), cl(h)),
        (false, None) => (520.0 * z, 360.0 * z),
    };
    let (lp, fit) = (path.to_path_buf(), tk!(d c, "image.zoomFit"));
    let zs = [(0.0f32, fit), (0.5, "50%"), (1.0, "100%"), (2.0, "200%")];
    let zbs = zs.into_iter().enumerate().map(|(i, (zv, tx))| {
        let on = (z - zv).abs() < 0.05;
        let bg = pick(on, ha(p.accent, 0.25), rgb(p.card_bg).into());
        let b = ch(format!("img-zoom-{i}"), tx, p.text_primary, bg);
        b.clk(cx, move |v| v.deck_image_zoom = zv)
    });
    let lb = cha("deck-img-open-lightbox", "灯箱查看", p.accent, 0.22);
    let lb = lb.clk_cx(cx, move |v, cx| open_img_lb(v, &lp, cx));
    let pic = img(path.to_path_buf()).wh(dw, dh);
    let pic = pic.object_fit(ObjectFit::Contain).rounded(px(6.0));
    let fr = div().p(px(10.0));
    let fr = fr.surface_a(rgb(p.card_bg).into(), c.bd(0.6), 8.0);
    let bar = div().row(6.0).children(zbs).child(lb);
    let sc = idv("deck-img-scroll").full().p(px(12.0));
    let sc = sc.overflow_y_scroll().col(10.0).items_center();
    sc.children([bar, fr.child(pic)]).ae()
}
fn toc_pane(v: &Ws, toc_w: f32, c: C<'_>, cx: Cx<'_, '_>) -> SD {
    let C(u, p, l, s) = c;
    let (_, sec, m, ac) = c.cols();
    let (word_count, read_minutes, ai, entries) = match v.workbench.markdown_view.as_ref() {
        Some(mv) => (
            mv.doc.word_count,
            mv.doc.read_minutes,
            mv.active_toc_idx,
            mv.doc.outline.entries().to_vec(),
        ),
        None => (0, 1, 0, Vec::new()),
    };
    let wl = I18n::format_template(tk!(d c, "toc.wordCount"), &[&word_count.to_string()]);
    let rm = read_minutes.to_string();
    let rl = I18n::global().format(l, "deck.toc.readMinutes", &[rm.as_str()]);
    let si = u.icon(ic!("search"), 11.0, m);
    let fb = idv("md-read-find-btn").prad(4.5 * s, 1.5 * s, 4.0 * s);
    let fb = fb.hv(c.hbg()).clk(cx, toggle_md_find).child(si);
    let ttl = u.c(tk!(d c, "toc.heading"), 11.0, m).font_weight(FW::BOLD);
    let hdr = btw(ttl, fb).pb(u.px(6.0));
    let items = entries.into_iter().enumerate().map(|(i, e)| {
        let act = i == ai;
        // Distinct H1–H6 visual indentation hierarchy (Doc 05 §8.3)
        let lvl = e.level.clamp(1, 6) as f32;
        let ind = 6.0 + (lvl - 1.0) * 10.0;
        let fsz = match e.level {
            1 => 12.0,
            2 => 11.5,
            3 => 11.0,
            _ => 10.5,
        };
        let col = pick(act, ac, pick(e.level <= 2, sec, m));
        let fw = pick(act || e.level == 1, FW::BOLD, FW::NORMAL);
        let (bg, hv) = (oa(act, p.row_active_bg, 0.75), ha(p.row_hover_bg, 0.6));
        let d = idv(format!("deck-toc-item-{i}")).w_full().pl(u.px(ind));
        let d = d.pr(u.px(8.0)).py(u.px(5.0)).rounded(u.px(6.5)).bg(bg);
        let d = d.txt(fsz * s, col).font_weight(fw).ellip().hv(hv);
        let ck = move |v: &mut Ws| {
            v.workbench.push_current_nav_entry_public("toc_jump");
            if let Some(ref mut mv) = v.workbench.markdown_view {
                mv.scroll_to_toc_index(i);
            }
        };
        d.clk(cx, ck).child(e.title)
    });
    let bd = c.bd(0.55);
    let cls = div().w_full().frow().justify_end();
    let cls = cls.child(c.close("deck-close-btn", 11.5, cx));
    let gd = u.col(4.0).w_full().pl(u.px(8.0));
    let gd = gd.border_l_1().border_color(bd).children(items);
    let sc = u.col(6.0).id("deck-md-toc-scroll").fh().px(u.px(14.0));
    let sc = sc.pt(u.px(10.0)).pb(u.px(12.0)).overflow_y_scroll();
    let sc = sc.children([cls, hdr, gd]);
    let ft = u.col(3.0).w_full().pad(16.0 * s, 12.0 * s);
    let ft = ft.border_t_1().border_color(c.bd(0.4));
    let ft = ft.txt(10.5 * s, m).c2(wl, rl);
    let tp = pane("deck-md-toc-pane", toc_w, p.drawer_bg, bd, true);
    tp.justify_between().c2(sc, ft)
}
/// Cached parsed CSV/TSV table backed by `uniform_list` virtualization (`P2-08`).
pub(crate) struct ParsedCsvTable {
    pub rev: u64,
    pub total_records: usize,
    pub col_cnt: usize,
    pub rows: Vec<Vec<String>>,
}
pub(crate) fn parse_csv_table_bounded(csv_text: &str, rev: u64) -> ParsedCsvTable {
    let first = csv_text.lines().next().unwrap_or("");
    let sep = pick(first.contains('\t'), '\t', ',');
    let cell = |c: &str| {
        let s = c.trim();
        trunc_at(s, 512).map_or_else(|| s.to_string(), |t| format!("{t}…"))
    };
    let (mut tot, mut rows) = (0usize, Vec::new());
    for l in csv_text.lines().filter(|l| !l.trim().is_empty()) {
        tot += 1;
        if rows.len() < 50_000 {
            rows.push(l.split(sep).take(12).map(cell).collect());
        }
    }
    let (total_records, col_cnt) = (tot.saturating_sub(1), rows.first().map_or(0, Vec::len));
    ParsedCsvTable {
        rev,
        total_records,
        col_cnt,
        rows,
    }
}
fn csv_row(r: usize, all: &[Vec<String>], fs: f32, rh: f32, p: &P) -> El {
    let cols = all.get(r).map_or(&[][..], Vec::as_slice);
    let bg = pick(
        r == 0,
        ha(p.accent, 0.18),
        oa(r.is_multiple_of(2), p.card_bg, 0.6),
    );
    let fg = pick(r == 0, p.text_primary, p.text_secondary);
    let idx = div().w(px(36.0)).flex_shrink_0();
    let idx = idx.txt(10.5 * fs, p.text_muted);
    let idx = idx.child(pick(r == 0, String::from("#"), r.to_string()));
    let mk = |c: &String| {
        let d = div().f1().txt(11.5 * fs, fg);
        d.clip().whitespace_nowrap().child(c.clone())
    };
    let row = div().w_full().h(px(rh)).px(px(8.0)).bg(bg).row(8.0);
    row.child(idx).children(cols.iter().take(12).map(mk)).ae()
}
fn csv_table(v: &Ws, csv_text: &str, fs: f32, pal: &P, cx: WsCx<'_, '_>) -> Div {
    let rev = v.deck_content_rev;
    let mut cache = v.deck_csv_cache.borrow_mut();
    if cache.as_ref().is_none_or(|t| t.rev != rev) {
        *cache = Some(Arc::new(parse_csv_table_bounded(csv_text, rev)));
    }
    let tbl = Arc::clone(cache.as_ref().unwrap());
    let (tot, cc, rc, pc) = (tbl.total_records, tbl.col_cnt, tbl.rows.len(), *pal);
    let rh = (26.0 * fs).round().max(20.0);
    let pr = cx.processor(move |_, rg: Range<usize>, _, _| {
        rg.map(|r| csv_row(r, &tbl.rows, fs, rh, &pc)).collect()
    });
    let le = uniform_list("deck-csv-virtual-rows", rc, pr).size_full();
    let bx = idv("deck-csv-rows").fh().w_full().rounded(px(8.0));
    let bx = bx.border_1().border_color(ha(pal.border_subtle, 0.7));
    let sum = lbl(format!("共 {tot} 条记录 · {cc} 列"), 11.0, pal.text_muted).flex_shrink_0();
    let d = div().fh().w_full().col(8.0);
    d.c2(sum, bx.clip().child(le))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deck_toc_layout_breadcrumbs_and_csv_helpers() {
        let (toc, mw) = (compute_markdown_toc_layout, compute_markdown_toc_max_width);
        assert!(!toc(819.0, 1.0, 220.0, true, true).0 && !toc(1200.0, 1.0, 220.0, true, false).0);
        assert_eq!(toc(820.0, 1.0, 170.0, true, true), (true, 170.0));
        assert_eq!(toc(1000.0, 1.0, f32::NAN, true, true), (true, 196.0));
        assert_eq!((mw(820.0, 1.0), mw(1200.0, 1.0)), (295.0, 360.0));

        let (segs, pfd) = (build_deck_breadcrumb_segments, parent_focus_dir);
        let res = resolve_existing_focus_dir;
        let (ex, sub) = ("SnailDock/crates", "SnailDock/crates/core");
        let seg0 = DeckBreadcrumbSegment {
            label: "projects".into(),
            target_focus_dir: None,
            is_current: true,
        };
        assert_eq!(segs("projects", None), vec![seg0]);
        assert!(pfd(None).is_none() && pfd(Some("SnailDock")) == Some(None));
        assert_eq!(pfd(Some(sub)), Some(Some(ex.into())));
        let deep = segs("projects", Some(sub));
        assert!(deep.len() == 4 && deep[3].is_current);
        assert_eq!(deep[2].target_focus_dir.as_deref(), Some(ex));
        let tmp = std::env::temp_dir().join(format!("snaildock-deck-crumb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join(ex)).unwrap();
        let del = "SnailDock/crates/deleted_sub";
        assert_eq!(res(&tmp, Some(ex)).as_deref(), Some(ex));
        assert_eq!(res(&tmp, Some(del)).as_deref(), Some(ex));
        assert_eq!(res(&tmp, Some("nonexistent")), None);
        let _ = std::fs::remove_dir_all(&tmp);

        let p = parse_csv_table_bounded("name,age,city\nAlice,30,Tokyo\n\nBob,25,Osaka\n", 7);
        assert!((p.rev, p.total_records, p.col_cnt, p.rows.len()) == (7, 2, 3, 3));
        assert_eq!(p.rows[1], vec!["Alice", "30", "Tokyo"]);
        let huge = parse_csv_table_bounded(&format!("k,v\n1,{}\n", "z".repeat(2000)), 8);
        assert!(huge.rows[1][1].ends_with('…') && huge.rows[1][1].chars().count() <= 513);
        assert_eq!(
            hidden_files_toggle_visual(false),
            ("icons/ui/eye-off.svg", "files.showHidden")
        );
        assert_eq!(
            hidden_files_toggle_visual(true),
            ("icons/ui/eye.svg", "files.hideHidden")
        );
    }
}
