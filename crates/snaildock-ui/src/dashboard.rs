use std::{cell::Cell, collections::HashSet, path::Path, rc::Rc, sync::atomic::Ordering};

use chrono::{Datelike, Duration, Local, NaiveDate};
use gpui::{
    canvas, div, fill, point, prelude::*, px, quad, relative, rgb, size, transparent_black as tb,
    AnyElement as El, App, BorderStyle, Bounds, ClipboardItem, Context, Corners, Div, Edges,
    FontWeight as FW, Hsla, InteractiveElement, IntoElement, MouseButton, MouseDownEvent as MdEv,
    MouseMoveEvent as MvEv, ParentElement, PathBuilder, Pixels, Point, SharedString as SS,
    Stateful, StatefulInteractiveElement, Styled, Window,
};
use snaildock_adapters::QuotaWindowSample as Qws;
use snaildock_domain::{
    format_cost_microusd as fcost, format_model_display_name as fmod,
    format_tokens_compact as ftok, AgentKind as AK, I18n, Language, PricingCatalog,
};
use snaildock_storage::{
    DashboardPeriod as DP, DashboardSnapshot as Snap, SessionUsageSummary as Sess,
};

use crate::{
    icons::{agent_brand_hex, project_accent_color_for_theme, render_agent_mark as ag_mk},
    statusline::{
        format_reset_clock_and_countdown, quota_elapsed_ratio, split_tokens_num_and_unit,
    },
    text_input::{render_single_line_input_bare as r_in_bare, InputSurfaceId as IS},
    theme::{hex_with_alpha as ha, ThemePalette as P},
    ui_kit::{on_click, on_click_cx, on_down, pick, Ui, UiExt},
    workspace::{
        DashboardDetailTab as DTab, DashboardDistTab as DDT, DashboardDropdownKind as DDK,
        DashboardMetric as DM, DashboardSortMode as DSM, DashboardTrendGroup as DTG,
        SnailDockWorkspaceView as Ws,
    },
};

type Cx<'a, 'b> = &'a Context<'b, Ws>;
type WsCx<'a, 'b> = &'a mut Context<'b, Ws>;
type SD = Stateful<Div>;
type BRc = Rc<Cell<Bounds<Pixels>>>;
type HSlot = (String, u64, u64, bool, bool);
type Bar = (String, u64, u64, usize);
type Mod = (String, u64, u64, u64);
type Hr = (u8, u64, u64, u64);
type DRow = ((String, String, u64, String), (u32, Option<AK>, String));
type DdOpt = (String, String, Option<AK>, Option<String>);
type Seg<'a, T> = (&'static str, &'a str, T);
type Op<T> = fn(&mut Ws, T);

macro_rules! ic {
    ($n:literal) => {
        concat!("icons/ui/", $n, ".svg")
    };
    ($u:expr, $n:literal, $z:expr, $c:expr) => {
        $u.icon(concat!("icons/ui/", $n, ".svg"), $z, $c)
    };
}
macro_rules! k {
    ($d:expr, $k:literal) => {
        $d.t(concat!("dashboard.", $k))
    };
    ($d:expr, $k:literal, $($a:expr),+) => {
        $d.tf(concat!("dashboard.", $k), &[$($a),+])
    };
}
macro_rules! fns {
    ($(fn $n:ident $(<$g:ident $(: $bd:path)?>)? ($($a:ident: $t:ty),*) $(-> $r:ty)? $b:block)*) => {
        $(fn $n $(<$g $(: $bd)?>)? ($($a: $t),*) $(-> $r)? $b)*
    };
    (self; $(fn $n:ident($s:ident $(, $a:ident: $t:ty)*) $(-> $r:ty)? $b:block)*) => {
        $(fn $n($s $(, $a: $t)*) $(-> $r)? $b)*
    };
}
macro_rules! dx {
    ($($n:ident($s:ident $(, $a:ident: $t:ty)*) => $e:expr;)*) => {
        trait Dx: Styled + Sized { $(fn $n(self $(, $a: $t)*) -> Self { let $s = self; $e })* }
        impl<T: Styled + Sized> Dx for T {}
        trait Ae: IntoElement + Sized { fn ae(self) -> El { self.into_any_element() } }
        impl<T: IntoElement + Sized> Ae for T {}
        trait Pe: ParentElement + Sized {
            fn c2(self, a: impl IntoElement, b: impl IntoElement) -> Self { self.child(a).child(b) }
            fn c3(self, a: impl IntoElement, b: impl IntoElement, c: impl IntoElement) -> Self { self.child(a).child(b).child(c) }
            fn cs<E: IntoElement>(self, it: impl IntoIterator<Item = E>) -> Self { self.children(it) }
        }
        impl<T: ParentElement + Sized> Pe for T {}
        trait Clk: StatefulInteractiveElement + Styled + Sized {
            fn clk(self, cx: Cx<'_, '_>, f: impl Fn(&mut Ws) + 'static) -> Self { self.cursor_pointer().on_click(on_click(cx, f)) }
            fn clk_s(self, cx: Cx<'_, '_>, f: impl Fn(&mut Ws, &mut Context<Ws>) + 'static) -> Self {
                self.cursor_pointer().on_click(on_click_cx(cx, move |v, cx| { cx.stop_propagation(); f(v, cx); }))
            }
        }
        impl<T: StatefulInteractiveElement + Styled + Sized> Clk for T {}
        trait Hv: InteractiveElement + Styled + Sized {
            fn hov(self, bg: Hsla) -> Self { self.hover(move |x| x.bg(bg)) }
            fn hfg(self, c: u32) -> Self { self.hover(move |x| x.text_color(rgb(c))) }
        }
        impl<T: InteractiveElement + Styled + Sized> Hv for T {}
    };
}
dx! {
    f1(s) => s.flex_1().min_w(px(0.0));
    fs0(s) => s.flex_shrink_0();
    wf(s) => s.w_full();
    clip(s) => s.overflow_hidden();
    nw(s) => s.whitespace_nowrap();
    ellip(s) => s.clip().nw().text_ellipsis();
    frow(s) => s.flex().flex_row();
    w1(s) => s.wf().frow();
    f1c(s) => s.f1().clip();
    jb(s) => s.justify_between();
    ib(s) => s.items_baseline();
    wrap(s) => s.flex_wrap();
    mf(s) => s.font_family("MesloLGS NF");
    bold(s) => s.font_weight(FW::BOLD);
    semi(s) => s.font_weight(FW::SEMIBOLD);
    fw(s, on: bool) => s.font_weight(pick(on, FW::BOLD, FW::MEDIUM));
    b1(s, c: Hsla) => s.border_b_1().border_color(c);
    b2(s, c: Hsla) => s.border_b_2().border_color(c);
    bt(s, c: Hsla) => s.border_t_1().border_color(c);
    lh(s, d: D<'_>, v: f32) => s.line_height(d.2.px(v));
    rc(s, d: D<'_>, v: f32) => s.rounded(d.2.px(v));
    pil(s, d: D<'_>, p: [f32; 3], bg: Hsla) => s.pad(p[0] * d.4, p[1] * d.4).rounded(px(p[2] * d.4)).bg(bg);
    sb(s, d: D<'_>, bg: Hsla, bd: Hsla, r: f32) => s.surface_a(bg, bd, r * d.4);
    pbx(s, d: D<'_>, p: [f32; 3], bg: Hsla, bd: Hsla) => s.pad(p[0] * d.4, p[1] * d.4).surface_a(bg, bd, p[2] * d.4);
}

#[derive(Clone, Copy)]
struct D<'a>(&'a Ws, &'a Snap, Ui<'a>, &'a P, f32);
impl<'a> D<'a> {
    fn new(v: &'a Ws, p: &'a P) -> Self {
        let s = v.coordinator.settings.ui_scale.max(0.75);
        Self(v, &v.dashboard_snapshot, Ui::new(s, p), p, s)
    }
    fns! {
        self;
        fn en(self) -> bool { self.0.coordinator.settings.language == Language::En }
        fn cols(self) -> (u32, u32, u32, u32) { let p = self.3; (p.text_primary, p.text_secondary, p.text_muted, p.accent) }
        fn t(self, k: &'static str) -> &'static str { I18n::global().get(self.0.coordinator.settings.language, k) }
        fn tf(self, k: &str, a: &[&str]) -> String { I18n::global().format(self.0.coordinator.settings.language, k, a) }
        fn bd(self, a: f32) -> Hsla { ha(self.3.border_subtle, a) }
        fn erow(self, g: f32) -> Div { div().frow().items_end().gap(self.2.px(g)) }
        fn btw(self, g: f32, a: impl IntoElement, b: impl IntoElement) -> Div { self.2.between().wf().when(g > 0.0, |e| e.gap(self.2.px(g))).c2(a, b) }
        fn card(self, pad: f32, gap: f32) -> Div { self.2.col(gap).wf().min_w(px(0.0)).p(self.2.px(pad)).sb(self, h(self.3.card_bg), self.bd(0.72), 12.0) }
        fn cost_lbl(self, unp: bool, cost: u64) -> (u32, String) { pick(unp, (self.3.warning, pick(self.en(), "Unpriced", "未定价").into()), (self.3.dashboard.coral, fmt_cost3(cost))) }
        fn chip(self, id: &'static str, t: String, c: u32, cx: Cx<'_, '_>, f: fn(&mut Ws)) -> SD { self.2.row(5.0).id(id).pbx(self, [9.0, 4.0, 6.5], ha(c, 0.17), ha(c, 0.44)).txt(11.0 * self.4, c).clk(cx, f).c2(t, "✕") }
        fn trow(self, id: String, py: f32, bg: Option<Hsla>) -> SD { idv(id).wf().pad(12.0 * self.4, py * self.4).b1(self.bd(0.35)).when_some(bg, |e, b| e.bg(b)).hov(ha(self.3.row_hover_bg, 0.5)) }
    }
    fn segs<T: Copy + Eq + 'static>(self, c: T, x: &[Seg<'_, T>], cx: Cx<'_, '_>, f: Op<T>) -> Div {
        let mk = |&(id, l, val): &Seg<'_, T>| {
            let on = c == val;
            let bg = pick(on, ha(self.3.row_active_bg, 0.9), tb());
            let fg = pick(on, self.3.text_primary, self.3.text_muted);
            let el = self.2.c(l.to_string(), 10.5, fg).id(id);
            let el = el.pil(self, [9.0, 3.5, 5.0], bg);
            el.clk(cx, move |w| f(w, val))
        };
        let d = self.2.row(2.0).p(self.2.px(2.5));
        let d = d.sb(self, h(self.3.capsule_bg), self.bd(0.6), 7.0);
        d.cs(x.iter().map(mk))
    }
}

fns! {
    fn h(c: u32) -> Hsla { rgb(c).into() }
    fn ss(s: String) -> SS { s.into() }
    fn idv(id: impl Into<SS>) -> SD { div().id(id.into()) }
    fn pt(x: f32, y: f32) -> Point<Pixels> { point(px(x), px(y)) }
    fn bnd(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> { Bounds::new(pt(x, y), size(px(w), px(h))) }
    fn set_b(c: &BRc, b: Bounds<Pixels>) -> Bounds<Pixels> { c.set(b); b }
    fn filt(v: &Ws, k: DDK) -> Option<&str> { match k { DDK::Agent => v.dashboard_agent_filter.as_deref(), DDK::Account => v.dashboard_account_filter.as_deref(), DDK::Project => v.dashboard_project_filter.as_deref() } }
    fn fmt_cost3(m: u64) -> String { let u = m as f64 / 1_000_000.0; pick(u >= 100.0, format!("${u:.2}"), format!("${u:.3}")) }
    fn short_folder(p: &str) -> String { let t = p.trim_end_matches('/'); Path::new(t).file_name().map_or_else(|| pick(t.is_empty(), "unknown", t).into(), |s| s.to_string_lossy().into_owned()) }
    fn mval(m: DM, t: u64, c: u64, s: u64) -> u64 { match m { DM::Tokens => t, DM::Cost => c, DM::Sessions => s } }
    fn toggle_opt(s: &mut Option<String>, v: String) { let eq = s.as_deref() == Some(v.as_str()); *s = (!eq).then_some(v); }
    fn set_chg<T: PartialEq>(s: &mut T, nx: T, cx: &mut Context<Ws>) { if *s != nx { *s = nx; cx.notify(); } }
    fn ref_p0(v: &mut Ws) { v.dashboard_page = 0; v.refresh_dashboard_cache(); }
    fn clear_day(v: &mut Ws) { v.dashboard_day_override = None; v.refresh_dashboard_cache(); }
    fn clr_model(w: &mut Ws) { (w.dashboard_model_filter, w.dashboard_page) = (None, 0); }
    fn pick_day(v: &mut Ws, d: String) { v.dashboard_day_override = Some(d); ref_p0(v); }
    fn do_refresh(w: &mut Ws) { w.coordinator.refresh_usage_index(); w.refresh_dashboard_cache(); }
    fn set_period(w: &mut Ws, p: DP) { (w.dashboard_period, w.dashboard_day_override) = (p, None); ref_p0(w); }
    fn reset_all(w: &mut Ws) {
        (w.dashboard_day_override, w.dashboard_agent_filter, w.dashboard_account_filter) = (None, None, None);
        (w.dashboard_project_filter, w.dashboard_model_filter, w.dashboard_open_dropdown) = (None, None, None);
        w.dashboard_search_buf.clear(); ref_p0(w);
    }
    fn tog_dd(w: &mut Ws, k: DDK) { w.dashboard_open_dropdown = (w.dashboard_open_dropdown != Some(k)).then_some(k); }
    fn set_dd(w: &mut Ws, k: DDK, v: Option<String>) { match k { DDK::Agent => w.dashboard_agent_filter = v, DDK::Account => w.dashboard_account_filter = v, DDK::Project => w.dashboard_project_filter = v } w.dashboard_open_dropdown = None; ref_p0(w); }
    fn stop_md(_e: &MdEv, _w: &mut Window, cx: &mut App) { cx.stop_propagation(); }
    fn tog_tg(w: &mut Ws) { w.dashboard_trend_group = pick(w.dashboard_trend_group == DTG::ByAgent, DTG::Composition, DTG::ByAgent); }
    fn tog_dist(w: &mut Ws, t: DDT, v: String) {
        if t == DDT::Model { let was = w.dashboard_model_filter.as_deref() == Some(v.as_str()); w.dashboard_model_filter = (!was).then_some(v); w.dashboard_detail_tab = pick(was, w.dashboard_detail_tab, DTab::Models); }
        else { toggle_opt(if t == DDT::Agent { &mut w.dashboard_agent_filter } else { &mut w.dashboard_project_filter }, v); w.refresh_dashboard_cache(); }
        w.dashboard_page = 0;
    }
    fn set_tab(w: &mut Ws, dt: DTab) { (w.dashboard_detail_tab, w.dashboard_page) = (dt, 0); }
    fn set_page(w: &mut Ws, en: bool, tgt: usize) { if en { w.dashboard_page = tgt; } }
    fn tog_pop(w: &mut Ws, k: String) { toggle_opt(&mut w.dashboard_pricing_popover_model, k); }
    fn tog_model(w: &mut Ws, m: String) { toggle_opt(&mut w.dashboard_model_filter, m); w.dashboard_page = 0; }
    fn clr_search(w: &mut Ws) { w.dashboard_search_buf.clear(); ref_p0(w); }
    fn cycle_sort(w: &mut Ws) { let m = w.dashboard_sort_mode; w.dashboard_sort_mode = pick(m == DSM::Recent, DSM::Tokens, pick(m == DSM::Tokens, DSM::Cost, DSM::Recent)); w.dashboard_page = 0; }
    fn tog_cov(w: &mut Ws) { w.dashboard_show_coverage_notes = !w.dashboard_show_coverage_notes; }
    fn sync_lbl(d: D<'_>, sync: bool, dist: usize) -> String { if sync { k!(d, "syncing").into() } else { let (a, b, c) = (d.1.session_count.to_string(), dist.to_string(), Local::now().format("%H:%M:%S").to_string()); k!(d, "statusPillSynced", &a, &b, &c) } }
    fn period_tok_k(d: D<'_>, p: DP) -> &'static str { pick(p == DP::Year1, k!(d, "annualTokens"), pick(p == DP::Overview, k!(d, "allTimeTokens"), k!(d, "tokens"))) }
    fn metric_col(m: DM, p: &P) -> u32 { pick(m == DM::Tokens, p.accent, pick(m == DM::Cost, p.dashboard.coral, p.warning)) }
    fn trend_title(d: D<'_>, show_h: bool, ov: Option<&str>) -> String { let h = k!(d, "hourlyRecord"); if show_h { ov.map_or_else(|| h.into(), |day| format!("{h} · {day}")) } else { k!(d, "dailyRecord").into() } }
    fn origin_col(ok: &str, p: &P) -> u32 { pick(ok.ends_with("desktop"), p.purple, pick(ok.ends_with("ide"), p.cyan, p.text_secondary)) }
    fn live_sid(v: &Ws, ns: &str) -> Option<String> { v.coordinator.sessions.iter().find(|x| x.native_session_id.as_deref() == Some(ns)).map(|x| x.id.clone()) }
    fn sort_lbl(d: D<'_>, m: DSM) -> &'static str { pick(m == DSM::Recent, k!(d, "sortRecent"), pick(m == DSM::Cost, k!(d, "cost"), "Tokens")) }
    fn tab_len(t: DTab, s: usize, m: usize, d: usize) -> usize { pick(t == DTab::Sessions, s, pick(t == DTab::Models, m, d)) }
    fn tbl_cache(v: &Ws, sn: &Snap, mode: DSM, mf: &Option<String>) -> TableCacheTuple {
        let mut c = v.dashboard_rows.borrow_mut();
        if !c.as_ref().is_some_and(|x| x.mode == mode && &x.model == mf) { *c = Some(DashboardTableCache::build(sn, mode, mf.clone())); }
        let r = c.as_ref().unwrap(); (r.sessions.clone(), r.models.clone(), r.days.clone(), r.max_day_tok)
    }
    fn copy_sid(w: &mut Ws, cx: WsCx<'_, '_>, id: &str) { cx.write_to_clipboard(ClipboardItem::new_string(id.into())); w.coordinator.show_toast(format!("✓ 已复制 Session ID ({id})")); }
    fn hov_bar(w: &mut Ws, h: bool, ht: &str, cx: WsCx<'_, '_>) { let s = &mut w.dashboard_hovered_trend_bar; if h || s.as_deref() == Some(ht) { *s = h.then(|| ht.into()); cx.notify(); } }
    fn heat_ev(w: &mut Ws, sl: Option<&HSlot>, dn: bool, cx: WsCx<'_, '_>) { if dn { if let Some(s) = sl { toggle_opt(&mut w.dashboard_day_override, s.0.clone()); ref_p0(w); cx.notify(); } } else { set_chg(&mut w.dashboard_hovered_heatmap_day, sl.map(|s| (s.0.clone(), s.1, s.2)), cx); } }
    fn daily_ev(w: &mut Ws, hit: Option<&Bar>, dn: bool, cx: WsCx<'_, '_>) { if dn { if let Some(h) = hit { pick_day(w, h.0.clone()); cx.notify(); } } else { set_chg(&mut w.dashboard_hovered_trend_bar, hit.map(|h| fmt_tip(&h.0, h.1, h.2, h.3 as u64)), cx); } }
    fn q_pace(up: u8, el: Option<f32>, p: &P) -> Option<(&'static str, u32)> { el.and_then(|e| match up as f32 / 100.0 { u if u > e + 0.15 && up >= 20 => Some(("偏快", p.warning)), u if u > 0.0 && u + 0.12 < e => Some(("节奏充裕", p.dashboard.mint)), u if u > 0.0 => Some(("贴近节奏", p.accent)), _ => None }) }
    fn b_xywh(b: Bounds<Pixels>) -> [f32; 4] { [f32::from(b.origin.x), f32::from(b.origin.y), f32::from(b.size.width), f32::from(b.size.height)] }
    fn rxy(p: Point<Pixels>, b: Bounds<Pixels>) -> [f32; 3] { let [x, y, w, _] = b_xywh(b); [f32::from(p.x) - x, f32::from(p.y) - y, w] }
    fn rr(w: &mut Window, r: [f32; 5], bg: Hsla) { w.paint_quad(fill(bnd(r[0], r[1], r[2], r[3]), bg).corner_radii(Corners::all(px(r[4])))); }
    fn paint_pb(w: &mut Window, pb: PathBuilder, c: Hsla) { if let Ok(p) = pb.build() { w.paint_path(p, c); } }
    fn gridlines(c: u32) -> Div { div().absolute().inset_0().child(canvas(|b, _, _| b, move |b, _, w, _| { let [x, y, bw, bh] = b_xywh(b); for (f, a) in [(0.02, 0.18), (0.3333, 0.2), (0.6667, 0.2), (0.99, 0.36)] { rr(w, [x, y + bh * f, bw, 1.0, 0.0], ha(c, a)); } }).size_full()) }
    fn ag_leg<T>(xs: &[(String, T)], p: &P) -> Vec<(String, u32)> { xs.iter().take(6).map(|(a, _)| { let k = AK::from_id(a); (k.display_name().into(), agent_brand_hex(k, p)) }).collect() }
    fn fmt_tick(v: u64, m: DM) -> String { match (v, m) { (0, _) => "0".into(), (x, DM::Tokens) => ftok(x), (x, DM::Cost) => fcost(x), (x, DM::Sessions) => x.to_string() } }
    fn fmt_tip(k: &str, t: u64, c: u64, s: u64) -> String { format!("{k} · {} · ≈ {} · {s} sessions", ftok(t), fcost(c)) }
    fn period_range_label(period: DP, day_ov: Option<&str>) -> String {
        let sc = Local::now().offset().local_minus_utc();
        let (sg, a, now) = (pick(sc >= 0, '+', '-'), sc.abs(), Local::now().date_naive());
        let (tz, td) = (format!("UTC{sg}{:02}:{:02}", a / 3600, (a % 3600) / 60), now.format("%Y-%m-%d").to_string());
        let ago = |n| (now - Duration::days(n)).format("%Y-%m-%d").to_string();
        let b = match (day_ov, period) { (Some(d), _) => d.into(), (_, DP::Overview) => format!("All — {td}"), (_, DP::Today) => td, (_, DP::Yesterday) => ago(1), (_, p) => format!("{} — {td}", ago(pick(p == DP::Days7, 6, pick(p == DP::Days30, 29, 364)))) };
        format!("{b} · {tz}")
    }
    fn spark_24(sn: &Snap) -> Vec<u64> { let mut sp: Vec<u64> = if !sn.daily_bars.is_empty() { sn.daily_bars.iter().rev().take(24).map(|x| x.1).collect() } else { sn.heatmap_days.iter().rev().take(24).map(|x| x.1).collect() }; sp.resize(24, 0); sp.reverse(); sp }
    fn paint_heat(w: &mut Window, r: [f32; 4], s: &HSlot, mh: u64, o: [Option<&str>; 2], c: [u32; 5]) {
        let ([x, y, cw, ch], al) = (r, (0.32 + (s.1 as f32 / mh as f32).sqrt() * 0.68).clamp(0.32, 1.0));
        let (fc, dr, hv) = (ha(pick(s.1 == 0, c[2], c[3]), pick(s.1 == 0, 0.24, al)), o[0] == Some(s.0.as_str()), o[1] == Some(s.0.as_str()));
        if dr || hv { w.paint_quad(quad(bnd(x, y, cw, ch), Corners::all(px(2.5)), fc, Edges::all(px(1.0)), pick(dr, h(c[1]), ha(c[4], 0.55)), BorderStyle::Solid)); } else { rr(w, [x, y, cw, ch, 2.5], fc); }
        if s.3 { let mut pb = PathBuilder::stroke(px(0.9)); pb.move_to(pt(x + 2.0, y + ch - 2.0)); pb.line_to(pt(x + cw - 2.0, y + 2.0)); paint_pb(w, pb, ha(c[0], 0.25)); } else if s.4 { rr(w, [x + cw * 0.5 - 1.4, y + ch * 0.5 - 1.4, 2.8, 2.8, 1.4], ha(c[4], 0.85)); }
    }
    fn build_heat_grid(hd: &[(String, u64, u64)]) -> (Vec<Option<HSlot>>, Vec<(usize, usize)>, u64) {
        let (mh, ea) = (hd.iter().map(|x| x.1).max().unwrap_or(1).max(1), hd.iter().position(|x| x.1 > 0).unwrap_or(hd.len()));
        let ld = hd.first().and_then(|(k, _, _)| NaiveDate::parse_from_str(k, "%Y-%m-%d").ok()).map_or(0, |dt| dt.weekday().num_days_from_sunday() as usize);
        let mut pad: Vec<Option<HSlot>> = vec![None; ld];
        pad.extend(hd.iter().enumerate().map(|(i, (dk, t, c))| Some((dk.clone(), *t, *c, i < ea && *t == 0, *t > 0 && *c == 0))));
        pad.resize(pad.len().div_ceil(7) * 7, None);
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for col in pad.chunks(7) { let m = col.iter().flatten().find_map(|sl| (sl.0.len() >= 7).then(|| sl.0[5..7].parse().ok()).flatten()).unwrap_or(0); match spans.last_mut().filter(|l| l.0 == m) { Some(l) => l.1 += 1, None => spans.push((m, 1)) } }
        (pad, spans, mh)
    }
    fn hourly_max(sn: &Snap, m: DM, by_ag: bool) -> u64 { let mv = |&(_, t, c, sc): &Hr| mval(m, t, c, sc); if by_ag { (0..24).map(|h| sn.hourly_bars_by_agent.iter().map(|(_, hs)| hs.get(h).map_or(0, mv)).sum::<u64>()).max() } else { sn.hourly_bars.iter().map(mv).max() }.unwrap_or(1).max(1) }
    fn paint_curve(win: &mut Window, rect: [f32; 4], max_v: u64, ser: &[u64], col: u32, fa: f32) {
        let ([ox, w, h, by], n) = (rect, ser.len());
        if n < 2 { return; }
        let cs: Vec<_> = ser.iter().enumerate().map(|(i, &v)| (ox + (i as f32 / (n - 1) as f32) * w, by - (v as f32 / max_v as f32).clamp(0.0, 1.0) * (h - 10.0))).collect();
        if fa > 0.0 { let mut area = PathBuilder::fill(); area.move_to(pt(cs[0].0, by)); cs.iter().for_each(|&(x, y)| area.line_to(pt(x, y))); area.line_to(pt(cs[n - 1].0, by)); paint_pb(win, area, ha(col, fa)); }
        let mut line = PathBuilder::stroke(px(1.8)); line.move_to(pt(cs[0].0, cs[0].1));
        for w2 in cs.windows(2) { line.curve_to(pt(w2[1].0, w2[1].1), pt((w2[0].0 + w2[1].0) * 0.5, w2[0].1)); }
        paint_pb(win, line, ha(col, 0.94));
    }
    fn build_daily_series(sn: &Snap, m: DM, by_ag: bool, p: &P) -> DailySeriesBundle {
        let src: Vec<Bar> = if !sn.daily_bars.is_empty() { sn.daily_bars.clone() } else { sn.heatmap_days.iter().map(|(dk, t, c)| (dk.clone(), *t, *c, usize::from(*t > 0))).collect() };
        let (step, st) = ((src.len() / 90).max(1), pick(src.len() > 90, (src.len() / 90).max(1), 1));
        let pts: Vec<Bar> = src.chunks(st).map(|ch| (ch.last().map(|x| x.0.clone()).unwrap_or_default(), ch.iter().map(|x| x.1).sum(), ch.iter().map(|x| x.2).sum(), ch.iter().map(|x| x.3).sum())).collect();
        let (mv, mut ag_c, mut ag_mx) = (|x: &Bar| mval(m, x.1, x.2, x.3 as u64), Vec::new(), 0u64);
        if by_ag { for (ag, ser) in sn.daily_bars_by_agent.iter().take(6) { let vs: Vec<u64> = ser.chunks(pick(ser.len() > 90, step, 1)).map(|ch| ch.iter().map(mv).sum()).collect(); ag_mx = ag_mx.max(vs.iter().copied().max().unwrap_or(0)); ag_c.push((agent_brand_hex(AK::from_id(ag), p), vs)); } }
        let vals: Vec<u64> = pts.iter().map(mv).collect();
        let max_v = pick(by_ag, ag_mx, vals.iter().copied().max().unwrap_or(0)).max(1);
        (pts, vals, ag_c, max_v)
    }
    fn build_dist_rows(sn: &Snap, tab: DDT, m: DM, p: &P) -> Vec<DRow> {
        let cols = p.dashboard.series;
        match tab {
            DDT::Agent => sn.by_agent.iter().take(6).map(|(ag, t, c, sc)| { let k = AK::from_id(ag); ((ag.clone(), k.display_name().into(), mval(m, *t, *c, *sc as u64), format!("{sc} 会话数 · {}", ftok(*t))), (agent_brand_hex(k, p), Some(k), k.id().into())) }).collect(),
            DDT::Model => sn.by_model.iter().take(6).enumerate().map(|(i, (md, t, c, r))| ((md.clone(), fmod(md, None), mval(m, *t, *c, *r), format!("{r} req · {}", ftok(*t))), (cols[i % 6], None, md.clone()))).collect(),
            DDT::Project => sn.by_project.iter().take(6).enumerate().map(|(i, (pr, t, c, sc))| { let sh = short_folder(pr); ((pr.clone(), sh.clone(), mval(m, *t, *c, *sc as u64), format!("{sc} 会话数 · {}", ftok(*t))), (pick(i < 6, cols[i.min(5)], project_accent_color_for_theme(&sh, p)), None, pr.clone())) }).collect(),
        }
    }
    fn build_dd_opts(sn: &Snap, dk: DDK) -> Vec<DdOpt> {
        match dk {
            DDK::Agent => AK::AI_AGENTS.into_iter().map(|k| (format!("dd-agent-opt-{}", k.id()), k.display_name().into(), Some(k), Some(k.id().into()))).collect(),
            DDK::Account => sn.by_account.iter().map(|x| x.0.as_str()).filter(|a| !a.trim().is_empty()).take(10).map(|a| (format!("dd-acc-opt-{a}"), a.into(), None, Some(a.into()))).collect(),
            DDK::Project => sn.by_project.iter().map(|x| x.0.as_str()).filter(|x| !x.trim().is_empty()).take(12).map(|pr| (format!("dd-proj-opt-{pr}"), short_folder(pr), None, Some(pr.into()))).collect(),
        }
    }
    fn collect_quotas(v: &Ws) -> Vec<(AK, String, Qws, i64)> {
        let (co, ag_f, acc_f, mut seen, mut wins) = (&v.coordinator, filt(v, DDK::Agent), filt(v, DDK::Account), HashSet::new(), Vec::new());
        let mut push_q = |k: AK, acc: &str, qw: Qws, ws: i64| { if seen.insert(format!("{}:{}:{}", k.id(), acc, qw.bucket_id)) { wins.push((k, acc.into(), qw, ws)); } };
        for (k, acc, bs) in co.all_cached_account_quotas() {
            if ag_f.is_some_and(|af| k.id() != af) || acc_f.is_some_and(|a| !acc.is_empty() && acc != a) { continue; }
            for qw in bs {
                let w = pick(qw.label == "7d", 7 * 86_400, 5 * 3600);
                push_q(k, &acc, qw, w);
            }
        }
        for sess in &co.sessions {
            let ek = sess.effective_agent_kind();
            if ek == AK::Shell || (sess.quota_5h.is_none() && sess.quota_7d.is_none()) || ag_f.is_some_and(|af| ek.id() != af) { continue; }
            let acc = sess.account_id.as_ref().and_then(|id| co.settings.agent_accounts.iter().find(|a| &a.id == id)).map_or("", |a| a.label.as_str());
            for (opt, w) in [(&sess.quota_5h, 5 * 3600), (&sess.quota_7d, 7 * 86_400)] { if let Some(qw) = opt { push_q(ek, acc, qw.clone(), w); } }
        }
        wins
    }
    fn paint_qbar(w: &mut Window, b: Bounds<Pixels>, sc: f32, ur: f32, up: u8, el: Option<f32>, cs: [u32; 3]) {
        let ([ox, oy, rw, rh], rbh, rad) = (b_xywh(b), 6.0 * sc, 3.0 * sc);
        let (bw, bh) = (rw.max(16.0), rh.max(8.0));
        let by = oy + (bh - rbh) * 0.5;
        rr(w, [ox, by, bw, rbh, rad], ha(cs[0], 0.55));
        if ur > 0.001 { rr(w, [ox, by, (bw * ur).clamp(rbh, bw), rbh, rad], ha(cs[1], 0.96)); }
        if let Some(er) = el.filter(|_| up > 0) { rr(w, [ox + (er * bw).clamp(2.0, (bw - 2.0).max(2.0)) - 1.0, oy + 0.5, 2.0, bh - 1.0, 1.0], ha(cs[2], 0.94)); }
    }
    fn model_price_note(d: D<'_>, m: &str, md: &str) -> String {
        if let Some(pm) = PricingCatalog::global().lookup_with_match(m) {
            let (pr, kl) = (pm.price, pick(d.en(), pm.kind.label_en(), pm.kind.label_zh()));
            let pre = pick(md != m, format!("模型 ID：`{m}` · "), String::new());
            let (ki, kr, kw, ko) = (k!(d, "pricing.input"), k!(d, "pricing.cacheRead"), k!(d, "pricing.cacheWrite"), k!(d, "pricing.output"));
            format!("{pre}命中键：`{}`（{kl}）· 单价 ($ / 1M)：{ki} ${:.2} · {kr} ${:.3} · {kw} ${:.2} · {ko} ${:.2}", pm.matched_key, pr.input_per_m, pr.cache_read_per_m, pr.cache_write_per_m, pr.output_per_m)
        } else { format!("未定价：内置定价表未收录「{m}」，该模型用量不计入估算金额小计") }
    }
}
fn cv_host(
    cfg: (&'static str, &BRc, Option<Div>),
    cx: Cx<'_, '_>,
    paint: impl Fn(Bounds<Pixels>, &mut Window) + 'static,
    ev: impl Fn(&mut Ws, Option<[f32; 3]>, bool, WsCx<'_, '_>) + 'static,
) -> SD {
    let ((id, rb, under), e0) = (cfg, Rc::new(ev));
    let (bp, m, d, e1, e2) = (rb.clone(), rb.clone(), rb.clone(), e0.clone(), e0.clone());
    let cv = canvas(move |b, _, _| set_b(&bp, b), move |b, _, w, _| paint(b, w)).size_full();
    let hv = cx.listener(move |w, h: &bool, _, cx| {
        if !*h {
            e0(w, None, false, cx);
        }
    });
    let mv =
        cx.listener(move |w, e: &MvEv, _, cx| e1(w, Some(rxy(e.position, m.get())), false, cx));
    let dn = cx.listener(move |w, e: &MdEv, _, cx| e2(w, Some(rxy(e.position, d.get())), true, cx));
    let el = idv(id).cursor_pointer().on_hover(hv).on_mouse_move(mv);
    el.on_mouse_down(MouseButton::Left, dn).cs(under).child(cv)
}

pub fn compute_dashboard_layout(available_stage_w: f32, scale: f32) -> (f32, f32) {
    let z = scale.max(0.5);
    let w = (available_stage_w / z).max(280.0);
    let m = pick(
        w <= 600.0,
        16.0,
        pick(w <= 800.0, 22.0, pick(w <= 1130.0, 26.0, 32.0)),
    );
    (m * z, (w - 2.0 * m).clamp(280.0, 1496.0) * z)
}
pub fn filter_and_project_sessions(sessions: &[Sess], model_filter: Option<&str>) -> Vec<Sess> {
    let Some(mf) = model_filter.filter(|s| !s.is_empty()) else {
        return sessions.to_vec();
    };
    let proj = |s: &Sess| {
        if s.models.is_empty() {
            return s.model.eq_ignore_ascii_case(mf).then(|| s.clone());
        }
        let hit = s.models.iter().find(|x| x.0.eq_ignore_ascii_case(mf));
        hit.map(|(m, t, c, r)| {
            let mut p = s.clone();
            (p.model, p.total_tokens, p.cost_microusd) = (m.clone(), *t, *c);
            (p.request_count, p.models) = (*r, vec![(m.clone(), *t, *c, *r)]);
            p
        })
    };
    sessions.iter().filter_map(proj).collect()
}
pub fn map_origin_i18n_key(origin: &str) -> &'static str {
    let d = origin.eq_ignore_ascii_case("desktop");
    let i = origin.eq_ignore_ascii_case("ide") || origin.eq_ignore_ascii_case("editor");
    pick(
        d,
        "dashboard.source.desktop",
        pick(i, "dashboard.source.ide", "dashboard.source.cli"),
    )
}
pub fn heatmap_hit_test(
    rx: f32,
    ry: f32,
    width: f32,
    cols: usize,
    cell_h: f32,
    gap: f32,
) -> Option<(usize, usize)> {
    if cols == 0 || width <= 0.0 || cell_h <= 0.0 || rx < 0.0 || ry < 0.0 {
        return None;
    }
    let cw = ((width - gap * cols.saturating_sub(1) as f32) / cols as f32).max(1.0);
    let (cp, rp) = (cw + gap, cell_h + gap);
    let (c, r) = ((rx / cp).floor() as usize, (ry / rp).floor() as usize);
    let ok = c < cols && r < 7 && rx - c as f32 * cp <= cw && ry - r as f32 * rp <= cell_h;
    ok.then_some((c, r))
}
pub fn trend_hit_test(rel_x: f32, width: f32, count: usize) -> Option<usize> {
    if count == 0 || width <= 0.0 || rel_x < 0.0 || rel_x > width {
        return None;
    }
    let i = ((rel_x / width) * count as f32).floor();
    Some(i.clamp(0.0, (count - 1) as f32) as usize)
}

pub fn render_dashboard(view: &Ws, pal: &P, cx: WsCx<'_, '_>) -> impl IntoElement {
    let d = D::new(view, pal);
    let (D(v, sn, u, p, s), (fg, sec, mu, ac)) = (d, d.cols());
    let sync = v.coordinator.usage_syncing.load(Ordering::Relaxed);
    let (per, odd) = (v.dashboard_period, v.dashboard_open_dropdown);
    let ov = v.dashboard_day_override.as_deref();
    let mf = v.dashboard_model_filter.as_deref();
    let [ag_f, pr_f, ac_f] = [DDK::Agent, DDK::Project, DDK::Account].map(|k| filt(v, k));
    let has_q = !v.dashboard_search_buf.as_str().is_empty();
    let has_f = [ov, ag_f, ac_f, pr_f, mf].iter().any(Option::is_some) || has_q;
    let dist = sn.by_agent.len().max(usize::from(sn.session_count > 0));
    let st_txt = sync_lbl(d, sync, dist);
    let aw = (v.last_window_width - v.presented_sidebar_width()).max(320.0);
    let (pad_x, max_w) = compute_dashboard_layout(aw, s);
    let (t0, dot) = (u.b("Dashboard", 23.0), u.c(".", 23.0, ac).bold());
    let tm = div().frow().ib().c2(t0, dot);
    let s0 = u.dot(6.0, pick(sync, ac, p.dashboard.teal));
    let s1 = u.mono(st_txt, 11.0, pick(sync, ac, sec));
    let sp = u.row(6.5).id("dash-status-pill").pad(10.5 * s, 3.5 * s);
    let sp = sp.rounded_full().bg(ha(p.card_bg, 0.72)).border_1();
    let sp = sp.border_color(d.bd(0.75)).c2(s0, s1);
    let ri = ic!(u, "refresh", 12.5, sec);
    let rl = u.sec(d.t("files.refresh"), 11.5);
    let rb = u.row(6.0).id("dash-refresh");
    let rb = rb.pbx(d, [11.0, 5.5, 7.5], ha(p.card_bg, 0.8), d.bd(0.8));
    let rb = rb.hov(h(p.row_hover_bg)).clk(cx, do_refresh).c2(ri, rl);
    let t_row = d.btw(12.0, u.row(12.0).c2(tm, sp), rb);
    let mk_p = |pr: DP| {
        let act = pr == per && ov.is_none();
        let (tc, bd) = (pick(act, fg, mu), pick(act, h(ac), tb()));
        let id = ss(format!("dash-period-{}", pr.i18n_key()));
        let el = u.c(d.t(pr.i18n_key()), 13.0, tc).id(id);
        let el = el.pt(u.px(4.0)).pb(u.px(8.0)).b2(bd).fw(act).hfg(fg);
        el.clk(cx, move |w| set_period(w, pr))
    };
    let p_it = DP::ALL.into_iter().map(mk_p);
    let periods = u.row(18.0).id("dash-period").cs(p_it);
    let mk_cd = |x| d.chip("dash-chip-day", k!(d, "chipDay", x), p.cyan, cx, clear_day);
    let c_mod = mf.map(|m| {
        let lb = k!(d, "chipModel", &fmod(m, None));
        d.chip("dash-chip-model", lb, p.purple, cx, clr_model)
    });
    let c_rst = has_f.then(|| {
        let b = u.c(k!(d, "resetFilters"), 11.0, p.warning);
        let b = b.id("dash-reset-filters");
        let b = b.pil(d, [9.0, 4.0, 6.5], ha(p.warning, 0.14));
        b.clk(cx, reset_all)
    });
    let ag_s = ag_f.map(|i| AK::from_id(i).display_name().into());
    let (pr_s, ac_s) = (pr_f.map(short_folder), ac_f.map(String::from));
    let dd_sp = [
        ("dd-agent", ag_s, k!(d, "allAgents"), DDK::Agent),
        ("dd-project", pr_s, k!(d, "allProjects"), DDK::Project),
        ("dd-account", ac_s, k!(d, "allAccounts"), DDK::Account),
    ];
    let mk_dd = |(id, cur, def, kind): (&'static str, Option<String>, &'static str, DDK)| {
        let sel = cur.is_some();
        let lb = cur.unwrap_or_else(|| def.into());
        let bg = pick(sel, ha(ac, 0.18), ha(p.card_bg, 0.78));
        let bd = pick(odd == Some(kind) || sel, ha(ac, 0.55), d.bd(0.8));
        let b = u.row(7.0).id(id).pbx(d, [11.0, 5.0, 7.0], bg, bd);
        let b = b.hov(h(p.row_hover_bg)).clk(cx, move |w| tog_dd(w, kind));
        let tx = u.c(lb, 11.5, pick(sel, fg, sec)).ellip();
        b.c2(tx.max_w(u.px(140.0)), ic!(u, "chevron-down", 10.5, mu))
    };
    let rc = u.row(7.0).pb(u.px(6.0)).wrap();
    let rc = rc.cs(ov.map(mk_cd)).cs(c_mod).cs(c_rst);
    let rc = rc.cs(dd_sp.into_iter().map(mk_dd));
    let ctrl_bar = d.btw(12.0, periods, rc).wrap().b1(d.bd(0.55));
    let sb = d.btw(0.0, period_range_label(per, ov), k!(d, "shortcutHint"));
    let sub_bar = sb.mf().txt(11.0 * s, mu);
    let (tr_c, ds_c) = (render_trend_card(d, cx), render_distribution_card(d, cx));
    let row6 = div().w1().gap(u.px(14.0)).c2(tr_c, ds_c);
    let (co_c, qu_c) = (render_composition_card(d), render_account_quota_card(d));
    let row7 = div().w1().gap(u.px(14.0)).c2(co_c, qu_c);
    let (kpi, heat) = (render_kpi_strip(d), render_heatmap_card(d, cx));
    let tbl = render_detail_table_card(d, cx);
    let c = u.col(14.0).wf().max_w(px(max_w)).mx_auto();
    let c = c.c3(t_row, ctrl_bar, sub_bar).c3(kpi, heat, row6);
    let scr = idv("dashboard-scroll").size_full().px(px(pad_x));
    let scr = scr.py(u.px(20.0)).overflow_y_scroll().overflow_x_hidden();
    let st = idv("dashboard-stage-wrap").f1().h_full().relative();
    let dd = odd.map(|dk| render_dropdown_overlay(d, dk, pad_x, max_w, cx));
    let body = scr.child(c.c2(row7, tbl));
    st.bg(rgb(p.window_bg)).child(body).cs(dd)
}

fn render_dropdown_overlay(d: D, dk: DDK, pad_x: f32, max_w: f32, cx: Cx<'_, '_>) -> SD {
    let (D(v, sn, u, p, s), (fg, sec, _, ac)) = (d, d.cols());
    let (roff, all_id, all_k) = match dk {
        DDK::Agent => (224.0 * s, "dd-agent-all", k!(d, "allAgents")),
        DDK::Account => (0.0, "dd-acc-all", k!(d, "allAccounts")),
        DDK::Project => (112.0 * s, "dd-proj-all", k!(d, "allProjects")),
    };
    let cur = filt(v, dk);
    let opt = |(id, lb, ag, val): DdOpt| {
        let sel = cur == val.as_deref();
        let am = ag.map(|k| ag_mk(k, 13.5 * s, p));
        let tx = u.c(lb, 11.5, pick(sel, fg, sec)).ellip();
        let lf = u.row(7.5).f1c().cs(am).child(tx);
        let row = u.between().id(ss(id)).wf().gap(u.px(8.0));
        let bg = pick(sel, ha(ac, 0.2), tb());
        let row = row.pil(d, [10.0, 6.0, 6.5], bg).hov(h(p.row_hover_bg));
        let row = row.clk(cx, move |w| set_dd(w, dk, val.clone()));
        let chk = sel.then(|| ic!(u, "check", 11.5, ac));
        row.child(lf).cs(chk).ae()
    };
    let mut opts = vec![(all_id.into(), all_k.into(), None, None)];
    opts.extend(build_dd_opts(sn, dk));
    let m = u.col(2.0).id("dash-dropdown-menu").mr(px(roff));
    let m = m.w(u.px(220.0)).p(u.px(6.0));
    let m = m.sb(d, h(p.modal_bg), ha(ac, 0.45), 10.0);
    let m = m.on_mouse_down(MouseButton::Left, stop_md);
    let menu = m.cs(opts.into_iter().map(opt));
    let al = div().wf().max_w(px(max_w)).mx_auto();
    let wrap = div().wf().px(px(pad_x)).pt(u.px(100.0));
    let wrap = wrap.child(al.frow().justify_end().child(menu));
    let cl = on_down(cx, |w| w.dashboard_open_dropdown = None);
    let bg = idv("dash-dropdown-backdrop").absolute().inset_0();
    bg.on_mouse_down(MouseButton::Left, cl).child(wrap)
}
fn render_kpi_strip(d: D) -> Div {
    let (D(v, sn, u, p, s), (fg, _, mu, ac)) = (d, d.cols());
    let tok_t = period_tok_k(d, v.dashboard_period);
    let s_reqs: u64 = sn.by_session.iter().map(|x| x.request_count).sum();
    let reqs = s_reqs.max(sn.by_model.iter().map(|m| m.3).sum());
    let sp = spark_24(sn);
    let max_sp = sp.iter().copied().max().unwrap_or(1).max(1);
    let (t_num, t_unit) = split_tokens_num_and_unit(sn.total_tokens);
    let c_num = format!("{:.2}", sn.cost_microusd as f64 / 1_000_000.0);
    let hit_r = (sn.cache_hit_rate as f32 / 100.0).clamp(0.0, 1.0);
    let big = |t: String, c: u32| u.c(t, 28.0, c).lh(d, 28.0).bold().nw();
    let unit = |t: String| u.sb(t, 15.0, mu).pb(u.px(1.6)).lh(d, 15.0).nw();
    let sp_bars = sp.into_iter().map(|val| {
        let bh = pick(val == 0, 2.0, 3.0 + (val as f32 / max_sp as f32) * 10.0);
        let bg = ha(ac, pick(val == 0, 0.25, 0.85));
        div().flex_1().h(u.px(bh)).rounded(px(1.2)).bg(bg)
    });
    let sp_row = d.erow(2.5).w(u.px(168.0)).h(u.px(13.0)).cs(sp_bars);
    let tu = (!t_unit.is_empty()).then(|| unit(t_unit.to_string()));
    let tv = d.erow(4.5).child(big(t_num, fg)).cs(tu).ae();
    let (it, ot) = (ftok(sn.input_tokens), ftok(sn.output_tokens));
    let io = u.mono(format!("In {it} · Out {ot}"), 10.5, mu);
    let tf = u.col(6.0).c2(sp_row, io).ae();
    let cp = div().pb(u.px(1.5)).text_size(u.px(16.0)).lh(d, 16.0);
    let cp = cp.semi().text_color(ha(p.dashboard.coral, 0.85)).nw();
    let cv = d.erow(4.0).c2(cp.child("≈ $"), big(c_num, p.dashboard.coral)).ae();
    let st = format!("{} {} · {reqs} req", sn.active_days, k!(d, "activeDayUnit"));
    let sf = u.mono(st, 10.5, mu).ae();
    let hs = format!("{:.1}", sn.cache_hit_rate);
    let hv = d.erow(4.0).c2(big(hs, fg), unit("%".into())).ae();
    let hb = u.bar(hit_r, 4.5, p.dashboard.mint, d.bd(0.65));
    let hf = u.col(7.0).c2(hb, u.m(k!(d, "cacheHitNote"), 10.5)).ae();
    let kcol = |(ic, c, t, sep, val, ft): (&'static str, u32, &'static str, bool, El, El)| {
        let col = u.col(14.0).f1().pad(20.0 * s, 16.0 * s);
        let col = col.when(sep, |e| e.border_r_1().border_color(d.bd(0.55)));
        let (i0, t0) = (u.icon(ic, 12.5, c), u.sec(t.to_string(), 11.5));
        col.c3(u.row(6.5).c2(i0, t0), val, div().mt_auto().wf().child(ft))
    };
    let (k2, k3) = (k!(d, "apiEquivalent"), k!(d, "activeSessions"));
    let cf = u.m(k!(d, "costNote"), 10.5).ae();
    let sv = big(sn.session_count.to_string(), fg).ae();
    let cols = [
        (ic!("sparkles"), ac, tok_t, true, tv, tf),
        (ic!("coins"), p.dashboard.coral, k2, true, cv, cf),
        (ic!("layers"), p.dashboard.sessions, k3, true, sv, sf),
        (ic!("gauge"), p.dashboard.teal, k!(d, "cacheHitRate"), false, hv, hf),
    ];
    let bx = div().w1().clip().sb(d, h(d.3.card_bg), d.bd(0.72), 12.0);
    bx.cs(cols.into_iter().map(kcol))
}
fn render_heatmap_card(d: D, cx: Cx<'_, '_>) -> Div {
    let D(v, sn, u, p, s) = d;
    let mu = p.text_muted;
    let ov = v.dashboard_day_override.clone();
    let hov = v.dashboard_hovered_heatmap_day.clone();
    let (pad, spans, mh) = build_heat_grid(&sn.heatmap_days);
    let (nc, tw) = (pad.len() / 7, (pad.len() / 7).max(1));
    const MON: &str = "JanFebMarAprMayJunJulAugSepOctNovDec";
    let (less_l, more_l) = pick(d.en(), ("less", "more"), ("少", "多"));
    let (ch, gp) = (12.0 * s, 3.0 * s);
    let t0 = u.b(k!(d, "activityTitle"), 13.5);
    let hl = div()
        .frow()
        .ib()
        .gap(u.px(10.0))
        .c2(t0, u.m(k!(d, "activityLegend"), 11.0));
    let hr = if let Some((ref dk, ht, hc)) = hov {
        let hi = format!("{dk} · {} · ≈ {}", ftok(ht), fcost(hc));
        let txt = pick(ht > 0, hi, format!("{dk} · 0 tokens"));
        let tc = p.dashboard.teal;
        let e = u.mono(txt, 10.5, tc);
        e.pbx(d, [8.5, 2.0, 5.5], ha(tc, 0.15), ha(tc, 0.35))
    } else {
        let sw_mk = |(i, a)| {
            let bg = ha(pick(i == 0, p.dashboard.heatmap_empty, p.dashboard.teal), a);
            div().wh(10.0 * s, 10.0 * s).rounded(px(2.5)).bg(bg)
        };
        let al = [0.18f32, 0.34, 0.54, 0.76, 1.0];
        let r = u.row(4.0).txt(10.5 * s, mu).child(less_l);
        r.cs(al.into_iter().enumerate().map(sw_mk)).child(more_l)
    };
    let m_els = spans.into_iter().enumerate().map(|(i, (m, cnt))| {
        let ok = (1..=12).contains(&m) && !(i == 0 && cnt < 2);
        let j = m.saturating_sub(1).min(11) * 3;
        let lb = pick(ok, &MON[j..j + 3], "");
        u.mono(lb, 9.5, mu).w(relative(cnt as f32 / tw as f32)).nw()
    });
    let mr = div().w1().pl(u.px(18.0)).items_center().cs(m_els);
    let g_mk = |wd| u.mono(wd, 8.5, mu).h(px(ch)).flex().items_center();
    let g_els = ["S", "M", "T", "W", "T", "F", "S"].into_iter().map(g_mk);
    let gt = u.col(3.0).w(u.px(14.0)).fs0().cs(g_els);
    let g1 = Rc::new(pad);
    let (g2, cols) = (
        g1.clone(),
        [
            mu,
            p.warning,
            p.dashboard.heatmap_empty,
            p.dashboard.teal,
            p.dashboard.heatmap_highlight,
        ],
    );
    let hk = hov.as_ref().map(|x| x.0.clone());
    let paint = move |b: Bounds<Pixels>, win: &mut Window| {
        if nc == 0 {
            return;
        }
        let [ox, oy, w, _] = b_xywh(b);
        let cw = ((w.max(1.0) - gp * nc.saturating_sub(1) as f32) / nc as f32).max(1.0);
        win.paint_layer(b, |win| {
            for (ci, col) in g1.chunks(7).enumerate() {
                let x = ox + ci as f32 * (cw + gp);
                for (ri, sl) in col.iter().enumerate() {
                    let Some(sl) = sl else { continue };
                    let r = [x, oy + ri as f32 * (ch + gp), cw, ch];
                    paint_heat(win, r, sl, mh, [ov.as_deref(), hk.as_deref()], cols);
                }
            }
        });
    };
    let ev = move |w: &mut Ws, pos: Option<[f32; 3]>, dn: bool, cx: WsCx<'_, '_>| {
        let hit = pos.and_then(|[x, y, bw]| heatmap_hit_test(x, y, bw, nc, ch, gp));
        let sl = hit.and_then(|(c, r)| g2.get(c * 7 + r)?.as_ref());
        heat_ev(w, sl, dn, cx);
    };
    let rb = &v.dashboard_heatmap_bounds;
    let host = cv_host(("dash-heatmap-canvas-host", rb, None), cx, paint, ev);
    let host = host.f1().h(px(7.0 * ch + 6.0 * gp));
    let body = idv("dash-heatmap-scroll").w1().gap(u.px(4.0)).c2(gt, host);
    let c0 = d.card(15.0, 9.0).px(u.px(18.0));
    c0.c3(d.btw(12.0, hl, hr), mr, body)
}
fn chart_shell(d: D, h: f32, max_v: u64, m: DM, leg: Option<Vec<(String, u32)>>, body: El) -> Div {
    let D(_, _, u, p, s) = d;
    let t2 = fmt_tick((max_v as f64 * (2.0 / 3.0)).round() as u64, m);
    let t1 = fmt_tick((max_v as f64 / 3.0).round() as u64, m);
    let y = u.col(0.0).w(u.px(40.0)).fs0().h_full().jb();
    let y = y.items_end().mf().txt(9.0 * s, p.text_muted);
    let y = y.c2(fmt_tick(max_v, m), t2).c2(t1, "0");
    let mk_l = |xs: Vec<(String, u32)>| {
        let f = |(n, c)| u.row(5.0).c2(u.dot(7.0, c), u.sec(n, 10.0));
        let r = u.row(12.0).wf().pl(u.px(48.0)).wrap();
        r.cs(xs.into_iter().map(f))
    };
    let row = div().w1().h(u.px(h)).gap(u.px(8.0)).c2(y, body);
    u.col(6.0).wf().cs(leg.map(mk_l)).child(row)
}
fn render_trend_card(d: D, cx: Cx<'_, '_>) -> Div {
    let (D(v, sn, u, p, _), (_, sec, _, ac)) = (d, d.cols());
    let (m, by_ag) = (v.dashboard_metric, v.dashboard_trend_group == DTG::ByAgent);
    let is_day = matches!(v.dashboard_period, DP::Today | DP::Yesterday);
    let ov_r = v.dashboard_day_override.as_deref();
    let show_h = !sn.hourly_bars.is_empty() && (ov_r.is_some() || is_day);
    let title = trend_title(d, show_h, ov_r);
    let (sub, col) = (
        pick(show_h, k!(d, "hourlyHint"), k!(d, "chartHint")),
        metric_col(m, p),
    );
    let bk = u.sec("← 返回多日", 10.0).id("hourly-back-daily-btn");
    let bk = bk.pil(d, [7.0, 1.5, 4.5], d.bd(0.55)).clk(cx, clear_day);
    let bk = ov_r.is_some().then_some(bk);
    let t_row = u.row(8.0).child(u.b(title, 13.5)).cs(bk);
    let s_row = match v.dashboard_hovered_trend_bar {
        Some(ref ht) => u.mono(ht.clone(), 10.5, p.dashboard.teal),
        None => u.m(sub, 10.5),
    };
    let left = u.col(3.0).c2(t_row, s_row);
    let xs = [
        ("dm-tok", "Tokens", DM::Tokens),
        ("dm-cost", k!(d, "cost"), DM::Cost),
        ("dm-sess", k!(d, "activeSessions"), DM::Sessions),
    ];
    let segs = d.segs(m, &xs, cx, |w, mv| w.dashboard_metric = mv);
    let ag_bg = pick(by_ag, ha(ac, 0.22), h(d.3.capsule_bg));
    let ag_b = u.c(k!(d, "byAgent"), 10.5, pick(by_ag, ac, sec));
    let ag_b = ag_b.id("trend-group-toggle");
    let ag_b = ag_b.pbx(d, [9.0, 4.5, 6.5], ag_bg, d.bd(0.65));
    let hdr = d.btw(8.0, left, u.row(6.0).c2(segs, ag_b.clk(cx, tog_tg)));
    let hdr = hdr.wrap().items_start();
    let plot = if show_h {
        render_hourly_plot(d, m, by_ag, cx)
    } else {
        render_daily_plot(d, m, by_ag, col, cx)
    };
    d.card(18.0, 12.0).flex_1().jb().c2(hdr, plot)
}
fn render_hourly_plot(d: D, m: DM, ag_req: bool, cx: Cx<'_, '_>) -> Div {
    let D(_, sn, u, p, s) = d;
    let by_ag = ag_req && !sn.hourly_bars_by_agent.is_empty();
    let mv = |&(_, t, c, sc): &Hr| mval(m, t, c, sc);
    let (max_v, ch) = (hourly_max(sn, m, by_ag), 166.0 * s);
    let bh = |val: u64| {
        let h = ((6.0 + (val as f32 / max_v as f32) * 154.0) * s).clamp(6.0 * s, ch - 4.0);
        pick(val == 0, 2.5 * s, h)
    };
    let mk_h = |ht: String| cx.listener(move |w, h: &bool, _, cx| hov_bar(w, *h, &ht, cx));
    let bars = sn.hourly_bars.iter().map(|&(hr, toks, cost, sess)| {
        let base = fmt_tip(&format!("{hr:02}:00"), toks, cost, sess);
        if by_ag {
            let mk_sg = |(ag, hrs): &(String, Vec<Hr>)| {
                let (av, k) = (hrs.get(hr as usize).map_or(0, mv), AK::from_id(ag));
                (av > 0).then(|| (k.display_name(), av, agent_brand_hex(k, p)))
            };
            let segs: Vec<_> = sn.hourly_bars_by_agent.iter().filter_map(mk_sg).collect();
            let tot_v: u64 = segs.iter().map(|x| x.1).sum();
            let (th, mut ht) = (bh(tot_v), base);
            if !segs.is_empty() {
                let f = |(n, val, _): &(&str, u64, u32)| format!("{n} {}", fmt_tick(*val, m));
                let ps: Vec<_> = segs.iter().map(f).collect();
                ht = format!("{ht} · {}", ps.join(" / "));
            }
            let pcs = segs.into_iter().map(|(_, sv, col)| {
                let ph = (th * (sv as f32 / tot_v.max(1) as f32)).max(2.0);
                div().wf().h(px(ph)).bg(ha(col, 0.88))
            });
            let el = idv(format!("hbar-ag-{hr}")).flex_1().h(px(th));
            let el = el.rounded(px(3.0)).clip().flex().flex_col_reverse();
            let el = el.when(tot_v == 0, |e| e.bg(d.bd(0.25)));
            el.cs(pcs).on_hover(mk_h(ht)).ae()
        } else {
            let val = mval(m, toks, cost, sess);
            let z = val == 0;
            let bg = ha(pick(z, p.border_subtle, p.dashboard.teal), pick(z, 0.25, 0.85));
            let el = idv(format!("hbar-{hr}")).flex_1().h(px(bh(val)));
            let el = el.rounded(px(3.0)).bg(bg).hov(h(p.accent));
            el.on_hover(mk_h(base)).ae()
        }
    });
    let br = d.erow(4.0).size_full().cs(bars);
    let pl = div().f1().h_full().relative();
    let plot = pl.c2(gridlines(p.border_subtle), br).ae();
    let xa = div().w1().pl(u.px(48.0)).jb().mf();
    let xs = ["00:00", "06:00", "12:00", "18:00", "23:00"];
    let x_axis = xa.txt(9.5 * s, p.text_muted).cs(xs);
    let leg = by_ag.then(|| ag_leg(&sn.hourly_bars_by_agent, p));
    chart_shell(d, 166.0, max_v, m, leg, plot).child(x_axis)
}
fn render_daily_plot(d: D, m: DM, ag_req: bool, cc: u32, cx: Cx<'_, '_>) -> Div {
    let D(v, sn, _, p, _) = d;
    let by_ag = ag_req && !sn.daily_bars_by_agent.is_empty();
    let (pts, vals, ag_c, max_v) = build_daily_series(sn, m, by_ag, p);
    let (pts_rc, n, h_col) = (Rc::new(pts), vals.len(), p.accent);
    let fh = |l: &str| pts_rc.iter().position(|x| l.starts_with(x.0.as_str()));
    let hov_i = v.dashboard_hovered_trend_bar.as_deref().and_then(fh);
    let paint = move |b: Bounds<Pixels>, win: &mut Window| {
        let [ox, oy, rw, rh] = b_xywh(b);
        let (w, h) = (rw.max(10.0), rh.max(10.0));
        let rect = [ox, w, h, oy + h - 2.0];
        if let Some(hi) = hov_i.filter(|_| n > 0) {
            let cw = w / n as f32;
            let hr = [ox + hi as f32 * cw, oy, cw.max(2.0), h, 0.0];
            rr(win, hr, ha(h_col, 0.08));
        }
        if by_ag {
            for (c, s) in &ag_c {
                paint_curve(win, rect, max_v, s, *c, 0.06);
            }
        } else {
            paint_curve(win, rect, max_v, &vals, cc, 0.14);
        }
    };
    let ev = move |w: &mut Ws, pos: Option<[f32; 3]>, dn: bool, cx: WsCx<'_, '_>| {
        let th = pos.and_then(|[x, _, bw]| trend_hit_test(x, bw, n));
        daily_ev(w, th.and_then(|i| pts_rc.get(i)), dn, cx);
    };
    let (rb, gl) = (&v.dashboard_trend_bounds, Some(gridlines(p.border_subtle)));
    let host = cv_host(("dash-trend-canvas-host", rb, gl), cx, paint, ev);
    let leg = by_ag.then(|| ag_leg(&sn.daily_bars_by_agent, p));
    chart_shell(d, 172.0, max_v, m, leg, host.f1().h_full().relative().ae())
}
fn render_distribution_card(d: D, cx: Cx<'_, '_>) -> SD {
    let (D(v, sn, u, p, s), (fg, sec, _, ac)) = (d, d.cols());
    let (tab, m) = (v.dashboard_dist_tab, v.dashboard_metric);
    let rows = build_dist_rows(sn, tab, m, p);
    let max_v = rows.iter().map(|r| r.0 .2).max().unwrap_or(1).max(1);
    let xs = [
        ("dist-agent", k!(d, "byAgent"), DDT::Agent),
        ("dist-model", k!(d, "byModel"), DDT::Model),
        ("dist-proj", k!(d, "byProject"), DDT::Project),
    ];
    let segs = d.segs(tab, &xs, cx, |w, dt| w.dashboard_dist_tab = dt);
    let vm = u.c(k!(d, "viewModels"), 11.0, ac).id("dist-view-models");
    let vm = vm.hfg(p.dashboard.teal).clk(cx, |w| set_tab(w, DTab::Models));
    let mut body: Vec<El> = Vec::new();
    if rows.is_empty() {
        body.push(u.m(k!(d, "empty"), 11.5).py(u.px(28.0)).ae());
    } else {
        for ((key, name, raw_v, rtxt), (col, ag, val)) in rows {
            let ic = if let Some(ak) = ag {
                ag_mk(ak, 13.5 * s, p)
            } else {
                let ip = pick(tab == DDT::Model, ic!("sparkles"), ic!("folder"));
                u.icon(ip, 12.5, col).ae()
            };
            let lf = u.row(7.0).f1c().c2(ic, u.sb(name, 12.0, fg).ellip());
            let top = d.btw(8.0, lf, u.mono(rtxt, 11.0, sec).fs0());
            let r0 = (raw_v as f32 / max_v as f32).clamp(0.03, 1.0);
            let bar = u.bar(r0, 3.5, col, d.bd(0.45));
            let el = u.col(5.0).id(ss(format!("dist-row-{key}"))).wf();
            let el = el.pad(6.0 * s, 4.0 * s).rc(d, 6.5);
            let el = el.hov(ha(p.row_hover_bg, 0.55));
            let el = el.clk(cx, move |w| tog_dist(w, tab, val.clone()));
            body.push(el.c2(top, bar).ae());
        }
    }
    let card = d.card(18.0, 12.0).id("dash-dist-list").w(u.px(500.0)).fs0();
    let (hd, ls) = (d.btw(0.0, segs, vm), u.col(9.0).wf().cs(body));
    card.jb().c2(hd, ls)
}
fn render_composition_card(d: D) -> Div {
    let (D(_, sn, u, p, s), (fg, _, mu, _)) = (d, d.cols());
    let (i0, cr) = (sn.input_tokens, sn.cache_read_tokens);
    let (cw, out) = (sn.cache_write_tokens, sn.output_tokens);
    let known = i0 + cr + cw + out;
    let other = sn.total_tokens.saturating_sub(known);
    let tot = (known + other).max(1) as f32;
    let items = [
        (k!(d, "pricing.input"), i0, p.dashboard.comp_input, 0.01f32),
        (k!(d, "pricing.cacheRead"), cr, p.dashboard.comp_cache_read, 0.01),
        (k!(d, "pricing.cacheWrite"), cw, p.purple, 0.005),
        (k!(d, "pricing.output"), out, p.dashboard.mint, 0.01),
        ("其他", other, mu, 0.0),
    ];
    let hp = format!("{:.1}%", sn.cache_hit_rate);
    let ht = d.tf("statusline.telemetry.cacheHit", &[&hp]);
    let mc = p.dashboard.mint;
    let b0 = u.c(ht, 10.5, mc);
    let badge = b0.pbx(d, [8.0, 2.5, 6.0], ha(mc, 0.14), ha(mc, 0.30));
    let t1 = u.b(k!(d, "composition"), 13.5);
    let hl = u.col(3.0).c2(t1, u.m(k!(d, "compositionSubtitle"), 11.0));
    let hdr = d.btw(8.0, hl, badge).items_start();
    let seg = |&(_, v, c, r): &(&str, u64, u32, f32)| {
        let w = relative((v as f32 / tot).clamp(r, 1.0));
        div().w(w).h_full().bg(rgb(c))
    };
    let st = div().wf().h(u.px(7.0)).rounded_full().clip();
    let stack = st.frow().gap(px(1.5)).cs(items[..4].iter().map(seg));
    let mk = |(lb, val, col, _)| {
        let sq = div().wh(7.0 * s, 7.0 * s).rounded(px(2.0)).bg(rgb(col));
        let pct = format!("({:.1}%)", val as f32 / tot * 100.0);
        let (tv, pv) = (u.c(ftok(val), 11.0, fg), u.c(pct, 11.0, mu));
        let lf = u.row(7.5).c2(sq, u.sec(lb, 11.5));
        d.btw(0.0, lf, u.row(6.0).mf().c2(tv, pv))
    };
    let rows = u.col(10.5).wf().cs(items.into_iter().map(mk));
    d.card(18.0, 14.0).flex_1().c3(hdr, stack, rows)
}
fn render_account_quota_card(d: D) -> Div {
    let D(v, _, u, p, s) = d;
    let (now, wins) = (Local::now().timestamp(), collect_quotas(v));
    let (t1, t2) = (u.b(k!(d, "quota"), 13.5), u.m(k!(d, "quotaSubtitle"), 11.0));
    let hdr = div().w1().ib().jb().gap(u.px(8.0)).c2(t1, t2);
    let body = if wins.is_empty() {
        let b = u.center().wf().py(u.px(36.0)).rc(d, 9.0);
        let b = b.bg(ha(p.capsule_bg, 0.65)).txt(11.5 * s, p.text_muted);
        b.child(k!(d, "quotaUnavailable"))
    } else {
        let mk = |(k, acc, qw, ws): (AK, String, Qws, i64)| {
            let fb = format!("{} ({})", qw.label, k.compact_name());
            let base = pick(qw.display_title.is_empty(), fb, qw.display_title.clone());
            let ttl = pick(acc.is_empty(), base.clone(), format!("{base} · {acc}"));
            render_quota_row(d, k, &ttl, &qw, ws, now)
        };
        u.col(11.5).wf().cs(wins.into_iter().take(16).map(mk))
    };
    d.card(18.0, 13.0).flex_1().c2(hdr, body)
}
fn render_quota_row(d: D, k: AK, ttl: &str, qw: &Qws, ws: i64, now: i64) -> Div {
    let D(_, _, u, p, sc) = d;
    let ((fg, _, mu, _), (up, rst)) = (d.cols(), (qw.used_percent, qw.resets_at_epoch));
    let rem_l = k!(d, "quotaRemaining", &100u8.saturating_sub(up).to_string());
    let bcol = pick(up >= 85, p.danger, pick(up >= 65, p.warning, p.telemetry.quota_ok));
    let elap = quota_elapsed_ratio(ws, rst, now);
    let r_s = format_reset_clock_and_countdown(rst, now);
    let r_txt = r_s.map_or_else(|| "重置 —".into(), |rs| format!("重置 {rs}"));
    let (ur, cs) = (
        (up as f32 / 100.0).clamp(0.0, 1.0),
        [p.telemetry.progress_track, bcol, p.telemetry.progress_marker],
    );
    let pc_mk = |(pt, pc)| u.c(pt, 9.5, pc).pil(d, [5.5, 1.0, 4.0], ha(pc, 0.16));
    let (l1, l2) = (ag_mk(k, 13.0 * sc, p), u.sb(ttl.to_string(), 11.5, fg));
    let lf = u.row(6.5).c2(l1, l2).cs(q_pace(up, elap, p).map(pc_mk));
    let top = d.btw(0.0, lf, u.mono(rem_l, 11.5, fg).bold());
    let paint = move |b: Bounds<Pixels>, _: Bounds<Pixels>, w: &mut Window, _: &mut App| {
        paint_qbar(w, b, sc, ur, up, elap, cs);
    };
    let bar = canvas(|b, _, _| b, paint).wf().h(u.px(9.0));
    let ft = d.btw(0.0, format!("已用 {up}%"), r_txt).mf();
    u.col(4.5).wf().c3(top, bar, ft.txt(10.0 * sc, mu))
}

type TableCacheTuple = (Rc<Vec<Sess>>, Rc<Vec<Mod>>, Rc<Vec<Bar>>, u64);
type DailySeriesBundle = (Vec<Bar>, Vec<u64>, Vec<(u32, Vec<u64>)>, u64);

pub(crate) struct DashboardTableCache {
    pub mode: DSM,
    pub model: Option<String>,
    pub sessions: Rc<Vec<Sess>>,
    pub models: Rc<Vec<Mod>>,
    pub days: Rc<Vec<Bar>>,
    pub max_day_tok: u64,
}
impl DashboardTableCache {
    pub(crate) fn build(snap: &Snap, mode: DSM, model: Option<String>) -> Self {
        let mut sessions = filter_and_project_sessions(&snap.by_session, model.as_deref());
        match mode {
            DSM::Recent => sessions.sort_by(|a, b| b.day.cmp(&a.day)),
            DSM::Cost => sessions.sort_by_key(|a| std::cmp::Reverse(a.cost_microusd)),
            DSM::Tokens => sessions.sort_by_key(|a| std::cmp::Reverse(a.total_tokens)),
        }
        let mf = model.as_deref();
        let ok = |x: &&Mod| mf.is_none_or(|f| f.eq_ignore_ascii_case(&x.0));
        let mut models: Vec<Mod> = snap.by_model.iter().filter(ok).cloned().collect();
        models.sort_by(|a, b| pick(mode == DSM::Cost, b.2.cmp(&a.2), b.1.cmp(&a.1)));
        let it = snap.daily_bars.iter().filter(|x| x.1 > 0);
        let mut days: Vec<Bar> = it.cloned().collect();
        match mode {
            DSM::Recent => days.reverse(),
            DSM::Cost => days.sort_by_key(|a| std::cmp::Reverse(a.2)),
            DSM::Tokens => days.sort_by_key(|a| std::cmp::Reverse(a.1)),
        }
        let max_day_tok = days.iter().map(|x| x.1).max().unwrap_or(1).max(1);
        let (sessions, models, days) = (Rc::new(sessions), Rc::new(models), Rc::new(days));
        Self {
            mode,
            model,
            sessions,
            models,
            days,
            max_day_tok,
        }
    }
}

fn render_session_row(d: D, s: &Sess, pop: Option<&str>, cx: Cx<'_, '_>) -> El {
    let (D(v, _, u, p, sc), (fg, sec, mu, ac)) = (d, d.cols());
    let (ak, ok) = (AK::from_id(&s.agent_kind), map_origin_i18n_key(&s.origin));
    let (exp, ocol) = (pop == Some(s.session_key.as_str()), origin_col(ok, p));
    let pd = fmod(&s.model, None);
    let multi = format!("{pd} (+{})", s.models.len().saturating_sub(1));
    let md = pick(s.models.len() > 1, multi, pd);
    let line2 = match s.title.as_deref().map(str::trim) {
        Some(t) if !t.is_empty() && !t.starts_with('/') => format!("{t} · {}", s.project_path),
        _ => s.project_path.clone(),
    };
    let lid = live_sid(v, &s.native_session_id);
    let pc = PricingCatalog::global();
    let no_px = pc.lookup_with_match(&s.model).is_none();
    let unp = s.total_tokens > 0 && s.cost_microusd == 0 && no_px;
    let ((cc, ct), sk) = (d.cost_lbl(unp, s.cost_microusd), s.session_key.clone());
    let badge = u.mono(d.t(ok), 9.5, ocol).fs0();
    let badge = badge.pil(d, [5.0, 1.0, 4.0], d.bd(0.65));
    let md_el = u.mono(md, 12.0, sec).ellip();
    let m_top = u.row(7.0).clip().c3(u.b(ak.id(), 12.5), badge, md_el);
    let meta = u.col(2.5).f1().c2(m_top, u.mono(line2, 11.0, mu).ellip());
    let ic_p = pick(exp, ic!("chevron-down"), ic!("chevron-right"));
    let chev = u.icon(ic_p, 10.5, mu).fs0();
    let lf = u.row(10.0).f1c().c3(chev, ag_mk(ak, 15.0 * sc, p), meta);
    let r1 = u.c(ftok(s.total_tokens), 12.5, fg).bold();
    let r2 = u.c(ct, 12.5, cc).bold();
    let r_sub = u.m(format!("{} req · {}", s.request_count, s.day), 10.5);
    let rt = u.col(2.5).fs0().items_end().mf();
    let rt = rt.c2(u.row(12.0).c2(r1, r2), r_sub);
    let rid = format!("dash-session-row-{}", s.session_key);
    let row = d.trow(rid, 10.0, None);
    let row = row.clk(cx, move |w| tog_pop(w, sk.clone()));
    let mut row = row.col(6.0 * sc).child(d.btw(12.0, lf, rt));
    if exp {
        let nid = s.native_session_id.clone();
        let jb = lid.map(|lsid| {
            let jid = ss(format!("sess-jump-term-{lsid}"));
            let b = u.c(k!(d, "jumpToTerminal"), 10.5, ac).id(jid);
            let b = b.pil(d, [8.0, 2.5, 5.0], ha(ac, 0.2));
            b.clk_s(cx, move |w, cx| {
                w.switch_to_agent_workspace(Some(&lsid), cx)
            })
        });
        let cb = (!nid.is_empty()).then(|| {
            let (nc, cid) = (nid.clone(), ss(format!("sess-copy-id-{}", s.session_key)));
            let b = u.sec("复制 ID", 10.5).id(cid);
            let b = b.pil(d, [8.0, 2.5, 5.0], h(p.card_bg));
            b.clk_s(cx, move |w, cx| copy_sid(w, cx, &nc))
        });
        let btns = u.row(8.0).cs(jb).cs(cb);
        let b0 = u.col(6.0).ml(u.px(34.0));
        let b0 = b0.pil(d, [10.0, 6.0, 6.5], h(d.3.capsule_bg));
        let mut bx = b0.mf().text_size(u.px(10.5));
        if s.models.len() > 1 {
            let mc = s.models.iter().map(|(m, mt, mc, mr)| {
                let (md, tk, cs) = (fmod(m, None), ftok(*mt), fmt_cost3(*mc));
                let t = format!("{md} · {tk} · {cs} · {mr} req");
                u.sec(t, 10.5).pil(d, [6.0, 2.0, 4.0], h(p.card_bg))
            });
            bx = bx.child(u.row(6.0).wrap().cs(mc));
        }
        let sid_l = u.sec(format!("Session ID: {nid}"), 10.5);
        row = row.child(bx.child(u.between().c2(sid_l, btns)));
    }
    row.ae()
}
fn render_model_row(d: D, row: &Mod, fl: [bool; 2], cx: Cx<'_, '_>) -> El {
    let D(_, _, u, p, sc) = d;
    let ((fg, _, mu, ac), [isf, sp]) = (d.cols(), fl);
    let (m, toks, cost, reqs) = (row.0.as_str(), row.1, row.2, row.3);
    let no_px = PricingCatalog::global().lookup_with_match(m).is_none();
    let (cc, ct) = d.cost_lbl(toks > 0 && cost == 0 && no_px, cost);
    let (md, mc, mp) = (fmod(m, None), m.to_string(), m.to_string());
    let l1 = ic!(u, "sparkles", 12.5, p.purple);
    let l2 = u.mono(md.clone(), 12.0, fg).semi().ellip();
    let l3 = u.mono(format!("{reqs} req"), 10.5, mu);
    let lf = u.row(8.0).f1c().c3(l1, l2, l3);
    let ic = ic!(u, "info", 12.0, pick(sp, ac, mu));
    let ib = u.center().id(ss(format!("model-pricing-btn-{m}")));
    let ib = ib.wh(22.0 * sc, 22.0 * sc).rc(d, 5.0);
    let ib = ib.clk_s(cx, move |w, _| tog_pop(w, mp.clone()));
    let rc = u.c(ct, 12.0, cc).bold().w(u.px(80.0));
    let rt = u.row(12.0).mf().c3(ib.child(ic), u.b(ftok(toks), 12.0), rc);
    let bg = isf.then(|| ha(p.purple, 0.14));
    let el = d.trow(format!("dash-model-row-{m}"), 9.0, bg);
    let el = el.clk(cx, move |w| tog_model(w, mc.clone()));
    let pe = sp.then(|| {
        let b = u.c(model_price_note(d, m, &md), 10.5, ac).wf();
        b.pil(d, [9.0, 5.0, 5.5], h(d.3.capsule_bg))
    });
    el.col(5.0 * sc).child(d.btw(10.0, lf, rt)).cs(pe).ae()
}
fn render_detail_table_card(d: D, cx: WsCx<'_, '_>) -> Div {
    let (D(v, sn, u, p, s), (fg, sec, mu, ac)) = (d, d.cols());
    let (tab, mode) = (v.dashboard_detail_tab, v.dashboard_sort_mode);
    let sf = v.effective_input_surface() == IS::DashboardSearch;
    let mf = v.dashboard_model_filter.clone();
    let pop = v.dashboard_pricing_popover_model.clone();
    let slbl = sort_lbl(d, mode);
    let (fs, sm, sd, max_dt) = tbl_cache(v, sn, mode, &mf);
    const PAGE: usize = 12;
    let total = tab_len(tab, fs.len(), sm.len(), sd.len());
    let pages = total.div_ceil(PAGE).max(1);
    let cur_p = v.dashboard_page.min(pages - 1);
    let (sk, end) = (cur_p * PAGE, (cur_p * PAGE + PAGE).min(total));
    let (ma, pa) = (mf.as_deref(), pop.as_deref());
    let pe: Vec<El> = match tab {
        DTab::Sessions => {
            let mk = |r: &Sess| render_session_row(d, r, pa, cx);
            fs[sk..end].iter().map(mk).collect()
        }
        DTab::Models => {
            let mk = |r: &Mod| {
                let fl = [ma == Some(r.0.as_str()), pa == Some(r.0.as_str())];
                render_model_row(d, r, fl, cx)
            };
            sm[sk..end].iter().map(mk).collect()
        }
        DTab::Days => {
            let mk = |(day, toks, cost, sc): &Bar| {
                let dc = day.clone();
                let l1 = u.mono(day.clone(), 12.0, fg).semi().w(u.px(96.0));
                let l2 = u.mono(format!("{sc} sessions"), 11.0, mu).w(u.px(96.0));
                let r0 = (*toks as f32 / max_dt as f32).clamp(0.03, 1.0);
                let l3 = div().w(u.px(160.0)).child(u.bar(r0, 4.5, p.dashboard.teal, d.bd(0.5)));
                let lf = u.row(14.0).c3(l1, l2, l3);
                let rc = u.c(fmt_cost3(*cost), 12.0, p.dashboard.coral).bold().w(u.px(80.0));
                let rt = u.row(16.0).mf().c2(u.b(ftok(*toks), 12.0), rc);
                let r = d.trow(format!("dash-day-row-{day}"), 9.0, None);
                let r = r.clk(cx, move |w| pick_day(w, dc.clone()));
                r.row_between().gap(u.px(12.0)).c2(lf, rt).ae()
            };
            sd[sk..end].iter().map(mk).collect()
        }
    };
    let (buf, ime, ph) = (&v.dashboard_search_buf, &v.ime_marked_text, k!(d, "search"));
    let (sid, isf, blk) = ("dash-search-box", IS::DashboardSearch, v.cursor_blink_on);
    let se = r_in_bare(sid, isf, buf, ph, sf, blk, ime, 11.5 * s, p, cx);
    let (k1, k2) = (k!(d, "detail.sessions"), k!(d, "detail.models"));
    let t_specs = [
        ("dt-sessions", DTab::Sessions, k1, fs.len()),
        ("dt-models", DTab::Models, k2, sn.by_model.len()),
        ("dt-days", DTab::Days, k!(d, "detail.days"), sd.len()),
    ];
    let mk_tab = |(id, dt, lb_t, cnt): (&'static str, DTab, &'static str, usize)| {
        let act = tab == dt;
        let cbg = ha(pick(act, ac, p.border_subtle), pick(act, 0.2, 0.55));
        let cb = u.mono(cnt.to_string(), 10.0, pick(act, ac, mu));
        let cb = cb.pil(d, [5.5, 1.0, 4.5], cbg);
        let lb = u.c(lb_t, 12.5, pick(act, fg, mu)).fw(act);
        let bd = pick(act, h(ac), tb());
        let el = u.row(6.0).id(id).pb(u.px(6.0)).b2(bd);
        el.clk(cx, move |w| set_tab(w, dt)).c2(lb, cb)
    };
    let tabs = u.row(16.0).cs(t_specs.into_iter().map(mk_tab));
    let s_bd = ha(pick(sf, ac, p.border_subtle), 0.7);
    let s_ic = ic!(u, "search", 12.0, pick(sf, ac, mu));
    let has_q = !buf.as_str().is_empty();
    let clr = has_q.then(|| u.m("✕", 10.5).id("dash-search-clear").clk(cx, clr_search));
    let s0 = u.row(6.0).wh(236.0 * s, 30.0 * s).px(u.px(9.0));
    let s0 = s0.sb(d, h(d.3.capsule_bg), s_bd, 7.0);
    let sbox = s0.c2(s_ic, div().flex_1().child(se)).cs(clr);
    let sr = u.row(5.5).id("dash-sort-btn").h(u.px(30.0)).px(u.px(10.0));
    let sr = sr.sb(d, h(d.3.capsule_bg), d.bd(0.75), 7.0);
    let sr = sr.hov(h(p.row_hover_bg)).clk(cx, cycle_sort);
    let sbtn = sr.c2(ic!(u, "sliders", 11.0, sec), u.sec(slbl, 11.0));
    let h0 = d.btw(10.0, tabs, u.row(8.0).c2(sbox, sbtn));
    let hdr = h0.pb(u.px(8.0)).wrap().b1(d.bd(0.55));
    let rows = if pe.is_empty() {
        let e = u.center().py(u.px(26.0)).txt(12.0 * s, mu);
        vec![e.child(k!(d, "empty")).ae()]
    } else {
        pe
    };
    let cov_on = v.dashboard_show_coverage_notes;
    let cb = u.c(k!(d, "coverageNotes"), 11.0, pick(cov_on, ac, sec));
    let cb = cb.id("dash-coverage-toggle").hfg(ac).clk(cx, tog_cov);
    let cov = cov_on.then(|| {
        let cn = u.m(k!(d, "localCoverageNote"), 11.0).wf().p(u.px(11.0));
        cn.rc(d, 8.0).bg(rgb(d.3.capsule_bg)).lh(d, 17.0)
    });
    let ft = u.col(8.0).wf().pt(u.px(8.0)).bt(d.bd(0.45));
    let fl = d.btw(0.0, cb, u.m(k!(d, "costLegend"), 11.0));
    let foot = ft.child(fl).cs(cov);
    let pager = (pages > 1).then(|| {
        let pbtn = |id: &'static str, lb: &'static str, en: bool, tgt: usize| {
            let pb = u.c(lb, 11.0, pick(en, fg, mu)).id(id);
            let pb = pb.pil(d, [10.0, 4.5, 6.0], h(d.3.capsule_bg));
            pb.clk(cx, move |w| set_page(w, en, tgt))
        };
        let p0 = cur_p.saturating_sub(1);
        let pg_t = format!("page {} / {pages} · {total} 条", cur_p + 1);
        let prev = pbtn("dash-page-prev", "← prev", cur_p > 0, p0);
        let next = pbtn("dash-page-next", "next →", cur_p + 1 < pages, cur_p + 1);
        let pg = u.between().wf().pt(u.px(6.0));
        pg.c3(prev, u.mono(pg_t, 11.0, mu), next)
    });
    let card = d.card(18.0, 10.0).child(hdr).cs(rows);
    card.cs(pager).child(foot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dashboard_layout_filters_origins_hit_tests_and_table_cache() {
        let lay = compute_dashboard_layout;
        assert_eq!(lay(600.0, 1.0), (16.0, 568.0));
        assert_eq!(lay(800.0, 1.0), (22.0, 756.0));
        assert_eq!(lay(1130.0, 1.0), (26.0, 1078.0));
        assert_eq!(lay(1600.0, 1.0), (32.0, 1496.0));
        assert_eq!(lay(1600.0, 1.25), (40.0, 1520.0));
        let mo = map_origin_i18n_key;
        assert_eq!(mo("editor"), "dashboard.source.ide");
        assert_eq!(mo("ide"), "dashboard.source.ide");
        assert_eq!(mo("desktop"), "dashboard.source.desktop");
        assert_eq!(mo("cli"), "dashboard.source.cli");
        let mm = |s: &str, a, b, c: u64| (s.into(), a, b, c);
        let dd = |s: &str, a, b, c: usize| (s.into(), a, b, c);
        let mut sess = Sess::default();
        (sess.session_key, sess.model) = ("s1".into(), "alpha".into());
        sess.models = vec![mm("alpha", 300, 3000, 2), mm("beta", 300, 4500, 1)];
        (sess.total_tokens, sess.cost_microusd, sess.request_count) = (600, 7500, 3);
        let f = filter_and_project_sessions(&[sess], Some("beta"));
        let s0 = &f[0];
        assert_eq!((f.len(), s0.model.as_str()), (1, "beta"));
        assert_eq!((s0.total_tokens, s0.cost_microusd), (300, 4500));
        assert_eq!(s0.request_count, 1);
        let hh = |x, y| heatmap_hit_test(x, y, 686.0, 53, 10.0, 3.0);
        assert_eq!((hh(5.0, 5.0), hh(11.5, 5.0)), (Some((0, 0)), None));
        assert_eq!(hh(14.0, 14.0), Some((1, 1)));
        assert_eq!((hh(680.0, 82.0), hh(-1.0, 0.0)), (Some((52, 6)), None));
        let th = |x| trend_hit_test(x, 900.0, 90);
        assert_eq!((th(0.0), th(455.0)), (Some(0), Some(45)));
        assert_eq!((th(900.0), th(-5.0)), (Some(89), None));
        let (d0, d1) = (dd("2026-12-01", 0, 0, 0), dd("2026-12-02", 1000, 400, 1));
        let snap = Snap {
            by_model: vec![mm("model-a", 100, 500, 1), mm("model-b", 300, 200, 2)],
            daily_bars: vec![d0, d1, dd("2026-12-03", 2500, 900, 2)],
            ..Snap::default()
        };
        let bc = DashboardTableCache::build(&snap, DSM::Cost, None);
        assert_eq!((bc.models[0].0.as_str(), bc.days.len()), ("model-a", 2));
        assert_eq!(bc.days[0].0, "2026-12-03");
        assert_eq!(bc.max_day_tok, 2500);
        let bt = DashboardTableCache::build(&snap, DSM::Tokens, None);
        assert_eq!(bt.models[0].0, "model-b");
    }
}
