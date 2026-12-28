use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    mem::discriminant,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

use gpui::{
    div, prelude::*, px, rgb, AnyElement, Context, Div, FontWeight as FW, Hsla, InteractiveElement,
    IntoElement, MouseButton, ParentElement, SharedString as SS, Stateful,
    StatefulInteractiveElement, Styled, Window,
};
use snaildock_domain::{
    app_version_with_build as app_ver, AgentKind, HandoffScope as HS, I18n, Language, ThemeId,
};
use snaildock_platform::{app_data_dir, reveal_in_finder};
use snaildock_runtime::BusyReason;

use crate::{
    icons::render_agent_mark as mark,
    orchestration::{
        render_orchestration_board_modal as r_ob, render_orchestration_plan_approval_modal as r_op,
    },
    prompt_search::render_global_prompt_search_card as r_gps,
    sidebar::shorten_home_path,
    text_input::{
        render_single_line_input as r_in, render_single_line_input_bare as r_in_b,
        InputSurfaceId as IS,
    },
    theme::ThemePalette,
    ui_kit::{on_click, on_click_cx, pick, Ui, UiExt},
    workspace::{
        open_about_window_with_parent, open_workspace_window, ActiveDrawer, ActiveModal as Mod,
        SnailDockWorkspaceView, MainRoute as MR, SettingsTab as ST,
    },
    worktree_ui::{
        render_worktree_close_modal as r_wc, render_worktree_merge_modal as r_wm,
        render_worktree_trust_modal as r_wt,
    },
};

type Ws = SnailDockWorkspaceView;
type WsCx<'a, 'b> = &'a mut Context<'b, Ws>;
type Cx<'a, 'b> = &'a Context<'b, Ws>;
type P = ThemePalette;
type SD = Stateful<Div>;
type El = AnyElement;
type AK = AgentKind;
const IC_SB: &str = "icons/ui/sidebar-left.svg";

macro_rules! ic {
    ($n:literal) => {
        concat!("icons/ui/", $n, ".svg")
    };
    ($u:expr, $n:literal, $z:expr, $c:expr) => {
        $u.icon(concat!("icons/ui/", $n, ".svg"), $z, $c)
    };
}
macro_rules! pi {
    ($id:expr, $c:expr, $t:expr, $s:expr, @$ic:literal $(; $f:ident = $v:expr)*) => {
        pi!($id, $c, $t, $s, PaletteIcon::Ui(ic!($ic)) $(; $f = $v)*)
    };
    ($id:expr, $c:expr, $t:expr, $s:expr, $ic:expr) => {
        PaletteCommandItem {
            id: $id.into(), category: $c.into(), title: $t.into(), subtitle: $s.into(),
            shortcut: None, badge: None, preview_theme: None, icon: $ic,
        }
    };
    ($id:expr, $c:expr, $t:expr, $s:expr, $ic:expr ; $($f:ident = $v:expr);+) => {{
        let mut it = PaletteCommandItem {
            id: $id.into(), category: $c.into(), title: $t.into(), subtitle: $s.into(),
            shortcut: None, badge: None, preview_theme: None, icon: $ic,
        };
        $(it.$f = $v;)*
        it
    }};
}
macro_rules! fns {
    ($(fn $n:ident($($a:ident: $t:ty),*) $(-> $r:ty)? $b:block)*) => {
        $(fn $n($($a: $t),*) $(-> $r)? $b)*
    };
    (self; $(fn $n:ident($s:ident $(, $a:ident: $t:ty)*) $(-> $r:ty)? $b:block)*) => {
        $(fn $n($s $(, $a: $t)*) $(-> $r)? $b)*
    };
}
macro_rules! mx {
    ($($n:ident($s:ident $(, $a:ident: $t:ty)*) => $e:expr;)*) => {
        trait Mx: Styled + Sized { $(fn $n(self $(, $a: $t)*) -> Self { let $s = self; $e })* }
        impl<T: Styled + Sized> Mx for T {}
        trait Ae: IntoElement + Sized { fn ae(self) -> El { self.into_any_element() } }
        impl<T: IntoElement + Sized> Ae for T {}
        trait Pe: ParentElement + Sized {
            fn c2(self, a: impl IntoElement, b: impl IntoElement) -> Self { self.child(a).child(b) }
            fn c3(self, a: impl IntoElement, b: impl IntoElement, c: impl IntoElement) -> Self { self.child(a).child(b).child(c) }
            fn co<E: IntoElement>(self, it: impl IntoIterator<Item = E>) -> Self { self.children(it) }
        }
        impl<T: ParentElement + Sized> Pe for T {}
        trait Clk: StatefulInteractiveElement + Sized {
            fn oy(self) -> Self { self.overflow_y_scroll() }
            fn clk(self, cx: Cx<'_, '_>, f: impl Fn(&mut Ws) + 'static) -> Self { self.on_click(on_click(cx, f)) }
            fn clk_cx(self, cx: Cx<'_, '_>, f: impl Fn(&mut Ws, &mut Context<Ws>) + 'static) -> Self { self.on_click(on_click_cx(cx, f)) }
        }
        impl<T: StatefulInteractiveElement + Sized> Clk for T {}
        trait Hv: InteractiveElement + Styled + Sized {
            fn hov_bg(self, bg: Hsla) -> Self { self.cursor_pointer().hover(move |x| x.bg(bg)) }
            fn hov_bd(self, bd: Hsla) -> Self { self.cursor_pointer().hover(move |x| x.border_color(bd)) }
        }
        impl<T: InteractiveElement + Styled + Sized> Hv for T {}
    };
}
mx! {
    f1(s) => s.flex_1().min_w(px(0.0));
    fs0(s) => s.flex_shrink_0();
    wf(s) => s.w_full();
    clip(s) => s.overflow_hidden();
    trc(s) => s.f1().truncate();
    nw(s) => s.whitespace_nowrap();
    wrap(s) => s.flex_wrap();
    frow(s) => s.flex().flex_row();
    je(s) => s.justify_end();
    med(s) => s.font_weight(FW::MEDIUM);
    bold(s) => s.font_weight(FW::BOLD);
    bb(s, c: Hsla) => s.border_b_1().border_color(c);
    bt(s, c: Hsla) => s.border_t_1().border_color(c);
    bd1(s, c: Hsla) => s.border_1().border_color(c);
    ptr(s) => s.cursor_pointer();
    sa(s, bg: Hsla, bd: Hsla, r: f32, z: f32) => s.surface_a(bg, bd, r * z);
    spa(s, xy: (f32, f32), bg: Hsla, bd: Hsla, r: f32, z: f32) => s.pad(xy.0 * z, xy.1 * z).surface_a(bg, bd, r * z);
    spr(s, xy: (f32, f32), r: f32, bg: Hsla, z: f32) => s.pad(xy.0 * z, xy.1 * z).rounded(px(r * z)).bg(bg);
}

fns! {
    fn h(c: u32) -> Hsla { rgb(c).into() }
    fn sid(s: String) -> SS { SS::from(s) }
    fn tr(v: &Ws, k: &'static str) -> &'static str { I18n::global().get(v.coordinator.settings.language, k) }
    fn toast_k(v: &mut Ws, k: &'static str) { v.coordinator.show_toast(tr(v, k)); }
    fn toast_k1(v: &mut Ws, k: &'static str, a: &str) { v.coordinator.show_toast(I18n::global().format(v.coordinator.settings.language, k, &[a])); }
    fn go_ws(v: &mut Ws) { (v.active_modal, v.route) = (None, MR::Workspace); }
    fn save_sync(v: &mut Ws, cx: WsCx<'_, '_>) { v.coordinator.save_settings(); v.sync_native_menus(cx); }
    fn reveal_cfg(v: &mut Ws, path: &Path, k: AK) { reveal_in_finder(path); toast_k1(v, "toast.agents.revealedConfig", k.short_name()); }
    fn reveal_data_dir(v: &mut Ws, sub: Option<&str>, toast: &'static str) { let d = sub.map_or_else(app_data_dir, |s| app_data_dir().join(s)); if sub.is_some() { let _ = std::fs::create_dir_all(&d); } reveal_in_finder(&d); toast_k(v, toast); }
    fn skip_ob(v: &mut Ws) { v.coordinator.settings.welcome_completed = true; v.coordinator.save_settings(); v.active_modal = None; }
    fn connect_hook(v: &mut Ws, k: AK, cx: WsCx<'_, '_>) { _ = v.coordinator.connect_l3_hook(k); v.sync_native_menus(cx); }
    fn finish_ob_launch(v: &mut Ws, ag: AK, dir: &str, prompt: Option<&str>) { let exp = snaildock_adapters::expand_tilde(dir); _ = std::fs::create_dir_all(&exp); if let Ok(ns) = v.coordinator.spawn_session(&exp.to_string_lossy(), ag, None) { if let Some(pt) = prompt { v.coordinator.paste_text_to_session(&ns, pt); } } v.coordinator.settings.welcome_completed = true; v.coordinator.save_settings(); go_ws(v); }
    fn focus_busy_item(v: &mut Ws, s_opt: Option<&str>, cx: WsCx<'_, '_>) { v.active_modal = None; let Some(s_id) = s_opt else { v.route = MR::ProjectDeck; return; }; if v.coordinator.is_session_visible(s_id) { v.coordinator.select_session(s_id); v.route = MR::Workspace; } else { let sf = s_id.to_string(); cx.defer(move |cx| { let _ = crate::workspace::focus_window_for_session(cx, &sf); }); } }
    fn quit_app(v: &mut Ws, detach: bool, w: &mut Window, cx: WsCx<'_, '_>) { v.flush_persisted_state_with_window(w, cx); crate::workspace::flush_other_window_states(v.window_uid, cx); crate::workspace::mark_app_shutting_down(); if detach { v.coordinator.prepare_hot_detach("user-detach-quit", 86400); } else { v.coordinator.shutdown_all_sessions_for_full_quit(); } snaildock_platform::clear_instance_lock(); cx.quit(); }
    fn exec_ho_rev(v: &mut Ws, is_rev: bool, cx: WsCx<'_, '_>) { if let Some(sid) = v.modal_target_session_id.clone() { let (txt, ag, sc) = (v.modal_primary_buf.as_str().to_string(), v.modal_selected_agent, v.modal_handoff_scope); if is_rev { if let Ok(cid) = v.coordinator.start_cross_review_with_scope(&sid, ag, &txt, sc) { v.open_review_child_side_by_side(&sid, &cid, cx); } } else if let Err(err) = v.coordinator.request_handoff_with_scope(&sid, ag, &txt, sc) { toast_k1(v, "handoff.toast.launchFailed", &err.to_string()); } } v.active_modal = None; }
    fn open_np_existing(v: &mut Ws, cx: WsCx<'_, '_>) { let pr = pick(v.coordinator.settings.language == Language::En, "Select Existing Project Folder", "选择已有项目文件夹"); v.prompt_folder_async(pr, cx, |v, f, cx| { if !v.is_agent_installed(v.modal_selected_agent) { toast_k1(v, "toast.workspace.agentNotInstalled", v.modal_selected_agent.display_name()); return; } let ps = f.to_string_lossy().to_string(); _ = v.coordinator.spawn_session(&ps, v.modal_selected_agent, None); v.set_deck_project_override(ps, cx); go_ws(v); }); }
    fn pick_np_parent(v: &mut Ws, cx: WsCx<'_, '_>) { let pr = tr(v, "newProject.changeLocationPrompt").to_string(); v.prompt_folder_async(&pr, cx, |v, f, _| { let ps = f.to_string_lossy().to_string(); v.new_project_parent_buf.set_text(ps.clone()); v.coordinator.settings.new_project_parent_dir = Some(ps); v.coordinator.save_settings(); }); }
    fn pick_ob_dir(v: &mut Ws, cx: WsCx<'_, '_>) { v.prompt_folder_async("选择工作区目录", cx, |v, f, _| v.onboarding_dir_buf.set_text(f.to_string_lossy().to_string())); }
    fn spawn_cur(v: &mut Ws, kind: AK, acct: Option<String>) {
        if !v.is_agent_installed(kind) {
            return toast_k1(v, "toast.workspace.agentNotInstalled", kind.display_name());
        }
        if let Some(p) = v.coordinator.active_project_path() {
            _ = v.coordinator.spawn_session(&p, kind, acct);
            v.route = MR::Workspace;
        } else {
            v.modal_primary_buf.clear();
            v.new_project_open_existing_mode = false;
            (v.modal_selected_agent, v.active_modal) = (kind, Some(Mod::NewProject));
            v.focus_input_surface(IS::ModalPrimary);
        }
    }
    fn palette_hook(v: &mut Ws, ag_id: &str, cx: WsCx<'_, '_>) { if let Some(k) = AK::AI_AGENTS.into_iter().find(|k| k.id() == ag_id) { let ok = v.coordinator.connect_l3_hook(k).is_ok(); toast_k1(v, pick(ok, "toast.agents.hookConnected", "toast.agents.repairHookFailed"), k.short_name()); v.sync_native_menus(cx); } }
    fn jump_attn(v: &mut Ws) { if v.coordinator.jump_next_attention() { (v.can_jump_back_attention, v.route) = (true, MR::Workspace); } else { v.coordinator.show_toast("当前没有等待处理的 Agent 会话"); } }
    fn flip_compact(v: &mut Ws, cx: WsCx<'_, '_>) {
        let was_hidden = v.sidebar_hidden;
        let sc = &mut v.coordinator.settings.sidebar_compact;
        *sc = !*sc;
        v.coordinator.save_settings();
        if was_hidden {
            v.set_sidebar_hidden(false, cx);
        } else {
            v.snap_sidebar_transition_to_model();
        }
    }
    fn apply_th(v: &mut Ws, th: ThemeId, cx: WsCx<'_, '_>) { v.theme_preview_override = None; v.apply_theme(th); v.sync_native_menus(cx); }
    fn pick_ag(v: &mut Ws, k: AK, inst: bool, on: fn(&mut Ws, AK)) { if !inst { toast_k1(v, "newProject.toolNotInstalled", k.compact_name()); } else { on(v, k); } }
    fn close_sess(v: &mut Ws, sid: &str, cx: WsCx<'_, '_>) { if !sid.is_empty() { v.close_session_and_sync(sid, cx); } v.active_modal = None; }
    fn reset_rename(v: &mut Ws) { if let Some(sid) = v.modal_target_session_id.clone() { v.coordinator.rename_session(&sid, ""); } v.active_modal = None; }
    fn is_risky_dir(ws_dir: &str) -> bool { let home = dirs::home_dir().map_or_else(String::new, |x| x.to_string_lossy().into_owned()); let tw = ws_dir.trim_end_matches('/'); tw.is_empty() || matches!(tw, "/" | "~") || tw == home || tw == format!("{home}/Desktop") }
    fn is_crit(r: &BusyReason) -> bool { matches!(r, BusyReason::MarkdownConflict | BusyReason::WaitingApproval) }
    fn hover_pal(t: &mut Ws, idx: usize, pth: Option<ThemeId>, cx: WsCx<'_, '_>) { if t.palette_selected_idx != idx { (t.palette_selected_idx, t.theme_preview_override) = (idx, pth); cx.notify(); } }
    fn modal_ov(u: Ui<'_>, id: &'static str, bg_a: f32, guard: bool, cx: Cx<'_, '_>) -> SD {
        let dn = cx.listener(move |t, _, w, cx| {
            if !(guard && t.active_modal == Some(Mod::OrchestrationPlanApproval)) {
                if matches!(t.active_modal, Some(Mod::Settings | Mod::AddAccount)) {
                    t.close_settings_modal(Some(w), cx);
                } else {
                    (t.theme_preview_override, t.active_modal) = (None, None);
                    cx.notify();
                }
            }
        });
        div().id(id).absolute().inset_0().occlude().bg(u.a(u.pal.scrim, bg_a)).on_scroll_wheel(|_, _, cx| cx.stop_propagation()).on_mouse_down(MouseButton::Left, dn)
    }
    fn filter_palette(q: &str, all: Vec<PaletteCommandItem>) -> Vec<PaletteCommandItem> {
        let mut sc: Vec<_> = all.into_iter().filter_map(|it| Some(([fuzzy_score(q, &it.title).map(|s| s + 30), fuzzy_score(q, &it.subtitle), fuzzy_score(q, &it.category)].into_iter().flatten().max()?, it))).collect();
        sc.sort_by_key(|a| std::cmp::Reverse(a.0));
        sc.into_iter().map(|(_, it)| it).collect()
    }
    fn probe_np(v: &Ws, dir: PathBuf) -> (bool, bool) {
        let (mut c, now) = (v.new_project_path_probe_cache.borrow_mut(), Instant::now());
        if let Some((cp, at, cf, cd)) = &*c { if cp == &dir && now.duration_since(*at) < Duration::from_secs(1) { return (*cf, *cd); } }
        let md = std::fs::metadata(&dir).ok();
        let (f, d) = (md.as_ref().is_some_and(|x| x.is_file()), md.as_ref().is_some_and(|x| x.is_dir()));
        *c = Some((dir, now, f, d));
        (f, d)
    }
    fn launch_install_shell(v: &mut Ws, k: AK) {
        let cmd = match k {
            AK::Claude => "npm install -g @anthropic-ai/claude-code\n",
            AK::Codex => "npm install -g @openai/codex\n",
            AK::CodeBuddy => "npm install -g @tencent-ai/codebuddy-code\n",
            AK::Grok => "npm install -g @xai-org/grok-cli\n",
            AK::Agy => "echo '请安装 Antigravity CLI (agy)'\n",
            AK::Shell => "",
        };
        let proj = v.coordinator.active_project_path().unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| "/tmp".into()).to_string_lossy().into_owned());
        if let Ok(sid) = v.coordinator.spawn_session(&proj, AK::Shell, None) { if !cmd.is_empty() { v.coordinator.paste_text_to_session(&sid, cmd); } }
        go_ws(v);
    }
    fn inp(v: &Ws, u: Ui<'_>, cx: WsCx<'_, '_>, id: &'static str) -> El {
        let (sf, buf, pk, sz) = match id {
            "cmd-palette-input" => (IS::CommandPalette, &v.palette_buf, "palette.searchPlaceholder", 14.0),
            "np-project-name-input" => (IS::ModalPrimary, &v.modal_primary_buf, "newProject.namePlaceholder", 13.5),
            "rv-focus-input" => (IS::ModalPrimary, &v.modal_primary_buf, "review.modal.focusPlaceholder", 12.5),
            "ho-next-goal-input" => (IS::ModalPrimary, &v.modal_primary_buf, "handoff.modal.nextGoalPlaceholder", 12.5),
            "rename-session-input" => (IS::ModalPrimary, &v.modal_primary_buf, "session.renamePlaceholder", 13.0),
            _ => (IS::OnboardingWorkspaceDir, &v.onboarding_dir_buf, "~/projects/my-ai-workspace", 12.5),
        };
        let (ph, act, blk, ime, fs, p) = (pick(pk.starts_with('~'), pk, tr(v, pk)), v.effective_input_surface() == sf, v.cursor_blink_on, &v.ime_marked_text, sz * u.s, u.pal);
        if matches!(id, "cmd-palette-input" | "np-project-name-input") { r_in_b(id, sf, buf, ph, act, blk, ime, fs, p, cx).ae() }
        else { r_in(id, sf, buf, ph, act, blk, ime, fs, p, cx).ae() }
    }
    fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
        if query.is_empty() { return Some(0); }
        let (ql, cl) = (query.to_lowercase(), candidate.to_lowercase());
        if let Some(pos) = cl.find(&ql) { return Some(200 + pick(pos == 0, 120, 80 - (pos as i32).min(40))); }
        let (qc, cc): (Vec<char>, Vec<char>) = (ql.chars().collect(), cl.chars().collect());
        let (mut qi, mut score, mut prev) = (0usize, 0i32, None);
        for (ci, &ch) in cc.iter().enumerate() {
            if qi < qc.len() && ch == qc[qi] {
                let word = ci == 0 || " -_/·([：:".contains(cc[ci - 1]);
                score += pick(word, 28, 10) + pick(prev == Some(ci.wrapping_sub(1)), 18, 0);
                (prev, qi) = (Some(ci), qi + 1);
            }
        }
        (qi == qc.len()).then_some(score)
    }
    fn palette_cache_key(view: &Ws) -> u64 {
        let (mut h, c) = (DefaultHasher::new(), &view.coordinator);
        let (st, mux) = (&c.settings, c.muxd_status().is_some_and(|s| s.connected));
        (view.palette_buf.as_str().trim(), st.language as u8, &c.active_session_id, st.sidebar_compact, mux).hash(&mut h);
        (discriminant(&st.theme), discriminant(&view.route)).hash(&mut h);
        (st.agent_accounts.len(), c.agent_statuses.len()).hash(&mut h);
        for a in &st.agent_accounts { (&a.id, &a.label, &a.config_dir, a.agent_kind.id()).hash(&mut h); }
        for s in &c.agent_statuses { (s.kind.id(), s.installed, s.hook_connected).hash(&mut h); }
        let vis = c.visible_sessions(); vis.len().hash(&mut h);
        for s in vis { (&s.id, &s.project_path, &s.model, &s.model_display_name, &s.title, &s.custom_title, s.effective_agent_kind().id()).hash(&mut h); }
        h.finish()
    }
    fn render_palette_icon(icon: &PaletteIcon, u: Ui<'_>) -> El {
        match icon {
            PaletteIcon::Agent(k) => mark(*k, 16.0 * u.s, u.pal),
            PaletteIcon::Theme(th) => { let sw = ThemePalette::for_theme(*th); u.row(2.5).w(u.px(18.0)).justify_center().co([sw.accent, sw.ready, sw.purple].map(|c| u.dot(5.5, c))).ae() }
            PaletteIcon::Ui(p) => u.icon(p, 15.0, u.pal.text_secondary).fs0().ae(),
        }
    }
    fn quit_copy(lang: Language, p: &P, busy_n: usize, total: usize, mux: bool) -> (String, String, u32, &'static str) {
        let (en, t) = (lang == Language::En, |k: &'static str| I18n::global().get(lang, k));
        let (title, msg, bcol) = if busy_n > 0 {
            let msg = match (mux, en) {
                (true, true) => format!("{busy_n} busy item(s) detected. With snaildock-muxd active, you can hot-relaunch or exit while keeping all terminals running in the background."),
                (true, false) => format!("检测到 {busy_n} 项忙碌任务（点击条目可直接查看）。snaildock-muxd 在线：你可以选择「后台保持并退出」或「热重启界面」，终端与 AI 会话均不会中断。"),
                (false, true) => format!("Quitting will interrupt the {busy_n} item(s) below. Click an item to inspect."),
                (false, false) => format!("退出将中断以下 {busy_n} 项（点击条目可直接跳转查看）。"),
            };
            (pick(en, "Busy tasks still in progress", "仍有忙碌任务未完成").into(), msg, pick(mux, p.accent, p.danger))
        } else {
            let msg = match (mux, en) {
                (true, true) => format!("{total} active session(s) are hosted by snaildock-muxd. Choose whether to keep them running in the background or terminate all."),
                (true, false) => format!("当前有 {total} 个会话由 snaildock-muxd 托管。选择「后台保持」后下次打开将瞬间无缝接管，也可选择「彻底退出」终止全部会话。"),
                (false, _) => I18n::global().format(lang, "alert.quitActiveSessionsMessage", &[&total.to_string()]),
            };
            (t("alert.quitActiveSessionsTitle").into(), msg, p.warning)
        };
        (title, msg, bcol, pick(mux, pick(en, "Quit & Stop All", "彻底退出（关闭终端）"), t("menu.quitSnailDock")))
    }
}
fn oel<T, E: IntoElement>(o: Option<&T>, f: impl FnOnce(&T) -> E) -> El {
    o.map_or_else(|| div().ae(), |x| f(x).ae())
}

#[derive(Clone, Copy)]
struct M<'a, 'b>(&'a Ws, Ui<'a>, &'a P, f32, Language, Cx<'a, 'b>);
impl<'a, 'b> M<'a, 'b> {
    fn new(v: &'a Ws, u: Ui<'a>, cx: Cx<'a, 'b>) -> Self {
        Self(v, u, u.pal, u.s, v.coordinator.settings.language, cx)
    }
    fn t(self, k: &str) -> &str {
        I18n::global().get(self.4, k)
    }
    fns! {
        self;
        fn cols(self) -> (u32, u32, u32, u32) { let p = self.2; (p.text_primary, p.text_secondary, p.text_muted, p.accent) }
        fn tp(self, pfx: &str, k: &str) -> String { I18n::global().get(self.4, &format!("{pfx}.{k}")).into() }
        fn bi(self, zh: &'static str, en: &'static str) -> &'static str { pick(self.4 == Language::En, en, zh) }
        fn bd(self, al: f32) -> Hsla { self.1.a(self.2.border_subtle, al) }
        fn cbg(self) -> Hsla { h(self.2.card_bg) }
        fn r2(self, g: f32, a: impl IntoElement, b: impl IntoElement) -> Div { self.1.row(g).c2(a, b) }
        fn c2(self, g: f32, a: impl IntoElement, b: impl IntoElement) -> Div { self.1.col(g).c2(a, b) }
        fn btw(self, a: impl IntoElement, b: impl IntoElement) -> Div { self.1.between().wf().c2(a, b) }
        fn ba(self, id: impl Into<SS>, l: impl Into<SS>, c: u32, al: f32) -> SD { self.1.btn(id, l, c, self.1.a(c, al)) }
        fn sb(self, id: impl Into<SS>, l: impl Into<SS>) -> SD { self.1.btn(id, l, self.2.text_secondary, self.cbg()) }
        fn cta(self, id: impl Into<SS>, l: impl Into<SS>, bg: u32) -> SD { self.1.cta(id, l, bg, self.2.on_solid(bg)) }
        fn cancel(self, id: impl Into<SS>) -> SD { self.sb(id, self.t("common.cancel")).clk(self.5, |v| v.active_modal = None) }
        fn modal(self, w: f32, pad: f32, gap: f32, bd: Hsla, r: f32) -> Div { self.1.col(gap).w(self.1.px(w)).p(self.1.px(pad)).sa(h(self.2.modal_bg), bd, r, self.3) }
        fn alert(self, w: f32, col: u32, title: impl Into<SS>, msg: impl Into<SS>) -> Div { let hdr = self.r2(8.0, ic!(self.1, "alert", 16.0, col), self.1.b(title, 15.0)); let body = self.1.sec(msg, 12.5).line_height(self.1.px(19.0)); self.modal(w, 20.0, 14.0, self.1.a(col, 0.5), 12.0).c2(hdr, body) }
        fn ag_tiles(self, pfx: &'static str, ags: &[AK], sel: AK, cfg: (f32, f32, bool), on: fn(&mut Ws, AK)) -> Vec<SD> {
            let ((py, bd_a, lg), (fg, sec, _, ac)) = (cfg, self.cols());
            let (M(v, u, p, s, _, cx), hbd) = (self, self.1.a(self.2.border_active, 0.7));
            let (gap, r, isz, fsz) = pick(lg, (6.0, 10.0, 20.0, 11.0), (4.0, 8.0, 16.0, 10.5));
            ags.iter().copied().map(|k| {
                let (act, inst) = (k == sel, !lg || v.is_agent_installed(k));
                let bg = pick(act, u.a(p.row_active_bg, 0.85), pick(lg, u.a(p.card_bg, 0.55), self.cbg()));
                let (bd, fw, nc) = (pick(act, h(ac), self.bd(bd_a)), pick(lg && act, FW::SEMIBOLD, FW::NORMAL), pick(lg && !act, sec, fg));
                let nm = u.c(k.compact_name(), fsz, nc).font_weight(fw);
                let d = u.col(gap).id(sid(format!("{pfx}-ag-{}", k.id()))).flex_1().py(u.px(py)).sa(bg, bd, r, s);
                let d = d.when(lg, |d| d.opacity(pick(inst, 1.0, 0.42)).centered().hov_bd(hbd)).when(!lg, |d| d.items_center().ptr());
                d.clk(cx, move |v| pick_ag(v, k, inst, on)).c2(mark(k, isz * s, u.pal), nm)
            }).collect()
        }
    }
}

#[derive(Clone)]
pub enum PaletteIcon {
    Agent(AgentKind),
    Theme(ThemeId),
    Ui(&'static str),
}

#[derive(Clone)]
pub struct PaletteCommandItem {
    pub id: String,
    pub category: String,
    pub title: String,
    pub subtitle: String,
    pub shortcut: Option<&'static str>,
    pub badge: Option<String>,
    pub preview_theme: Option<ThemeId>,
    pub icon: PaletteIcon,
}

pub(crate) struct PaletteItemsCache {
    key: u64,
    items: Rc<Vec<PaletteCommandItem>>,
}

pub fn cached_palette_items(view: &Ws) -> Rc<Vec<PaletteCommandItem>> {
    let key = palette_cache_key(view);
    let mut cache = view.palette_items_cache.borrow_mut();
    if cache.as_ref().is_none_or(|c| c.key != key) {
        let items = Rc::new(build_palette_items(view));
        *cache = Some(PaletteItemsCache { key, items });
    }
    Rc::clone(&cache.as_ref().unwrap().items)
}

const LAUNCH_CMDS: &[(&str, AK, &str, &str)] = &[
    ("launch-agy", AK::Agy, "启动 Antigravity", ""),
    ("launch-codex", AK::Codex, "启动 Codex", ""),
    ("launch-claude", AK::Claude, "启动 Claude Code", ""),
    ("launch-codebuddy", AK::CodeBuddy, "启动 CodeBuddy", ""),
    ("launch-grok", AK::Grok, "启动 Grok", ""),
    ("launch-shell", AK::Shell, "启动 Shell", "⌘N"),
];
const WS_CMDS: &[(&str, &str, &str, &str)] = &[
    ("ws-matrix", "missionControl", "⇧⌘M", ic!("grid-2x2")),
    ("ws-dashboard", "dashboard", "⇧⌘D", ic!("gauge")),
    ("ws-files", "projectFiles", "⌘O", ic!("folder-open")),
    ("ws-split-workspace", "splitWorkspace", "⌘D", ic!("split-files-left")),
    ("ws-split-orientation", "splitOrientation", "⌥⌘\\", ic!("split-rows")),
    ("ws-split-swap", "splitSwap", "⇧⌘\\", ic!("swap-horizontal")),
    ("ws-prompts", "promptHistory", "⌘L", ic!("history")),
    ("ws-new-window", "newWindow", "⌘T", ic!("layers")),
    ("ws-jump-attention", "jumpAttention", "⌘.", ic!("bell")),
    ("ws-prev-session", "prevSession", "⌘[", ic!("chevron-left")),
    ("ws-toggle-sidebar", "toggleSidebar", "⌘B", IC_SB),
    ("ws-compact-rail", "compactSidebar", "", IC_SB),
    ("ws-zoom-in", "zoomIn", "⌘+", ic!("plus")),
    ("ws-zoom-out", "zoomOut", "⌘-", ic!("sliders")),
    ("ws-zoom-reset", "zoomReset", "⌘0", ic!("refresh")),
    ("ws-settings", "settings", "⌘,", ic!("sliders")),
];
const OB_STARTERS: &[(&str, &str)] = &[
    ("ob-start-explore", "explore"),
    ("ob-start-hello", "hello"),
    ("ob-start-plan", "plan"),
];

pub fn build_palette_items(view: &Ws) -> Vec<PaletteCommandItem> {
    let (c, i18n) = (&view.coordinator, I18n::global());
    let (st, q) = (&c.settings, view.palette_buf.as_str().trim().to_lowercase());
    let (lang, ui) = (st.language, PaletteIcon::Ui);
    let g = |k: &'static str| i18n.get(lang, k);
    let cat = |k: &str| i18n.get(lang, &format!("palette.category.{k}")).to_string();
    let gp = |pfx: &str, k: &str| {
        let t = i18n.get(lang, &format!("{pfx}.{k}Title")).to_string();
        (t, i18n.get(lang, &format!("{pfx}.{k}Sub")).to_string())
    };
    let mut all = Vec::new();
    if !q.is_empty() {
        for s in c.visible_sessions() {
            let fnm = Path::new(&s.project_path).file_name();
            let proj = fnm.map_or_else(|| s.project_path.clone(), |n| n.to_string_lossy().into());
            let (k, id) = (s.effective_agent_kind(), format!("select-sess:{}", s.id));
            let t = format!("{} · {}", k.short_name(), s.display_title());
            let sub = format!("[{proj}] · {}", s.display_model_name());
            all.push(pi!(id, "活跃会话", t, sub, PaletteIcon::Agent(k)));
        }
    }
    let (cat_l, sub_l) = (cat("launch"), g("palette.launch.agentSubtitle"));
    for &(id, k, t, sc) in LAUNCH_CMDS {
        let sc = (!sc.is_empty()).then_some(sc);
        all.push(pi!(id, &cat_l, t, sub_l, PaletteIcon::Agent(k); shortcut = sc));
    }
    for a in &st.agent_accounts {
        let id = format!("launch-acct:{}", a.id);
        let t = format!("启动 {} · {}", a.agent_kind.short_name(), a.label);
        let ic = PaletteIcon::Agent(a.agent_kind);
        all.push(pi!(id, &cat_l, t, &a.config_dir, ic));
    }
    let (cat_ws, (np_t, np_s)) = (cat("workspace"), gp("palette.ws", "newProject"));
    let ho_s = g("handoff.palette.handoffSub");
    let rv_s = "基于客观 Git Diff 发起跨 Agent 独立方案先行审查";
    let ho_t = format!("{}…", g("handoff.modal.title"));
    let rv_t = format!("{}…", g("review.modal.title"));
    all.push(pi!("ws-handoff", &cat_ws, ho_t, ho_s, @"corner-down-left"));
    all.push(pi!("ws-review", &cat_ws, rv_t, rv_s, @"review-deck"));
    all.push(pi!("ws-new-project", &cat_ws, np_t, np_s, @"folder"));
    for &(id, k, sc, icon) in WS_CMDS {
        let ((t, sub), sc) = (gp("palette.ws", k), (!sc.is_empty()).then_some(sc));
        all.push(pi!(id, &cat_ws, t, sub, ui(icon); shortcut = sc));
    }
    let cat_ag = cat("agents");
    let (t1, s1) = gp("palette.agents", "signalCenter");
    let (t2, s2) = gp("palette.agents", "checkAll");
    all.push(pi!("ag-signal-center", &cat_ag, t1, s1, @"layers"));
    all.push(pi!("ag-check-all", &cat_ag, t2, s2, @"refresh"));
    let at = g("palette.accounts.addTitle");
    let asub = g("palette.accounts.addSubtitle");
    all.push(pi!("ag-add-account", &cat_ag, at, asub, @"plus"));
    for s in c.agent_statuses.iter().filter(|s| s.installed) {
        let (k, ic) = (s.kind, PaletteIcon::Agent(s.kind));
        let k1 = "palette.agents.hookConnected";
        let hk = pick(s.hook_connected, k1, "palette.agents.hookMissing");
        let t1 = i18n.format(lang, "palette.agents.reconnectTitle", &[k.short_name()]);
        let t2 = i18n.format(lang, "palette.agents.revealConfigTitle", &[k.short_name()]);
        let cfg = shorten_home_path(&s.config_path.to_string_lossy());
        let (id1, id2) = (format!("ag-hook:{}", k.id()), format!("ag-cfg:{}", k.id()));
        all.push(pi!(id1, &cat_ag, t1, g(hk), ic.clone()));
        all.push(pi!(id2, &cat_ag, t2, cfg, ic));
    }
    let (cat_th, act_t) = (cat("themes"), g("palette.theme.active"));
    let th_s = g("palette.theme.previewHint");
    for th in ThemeId::ALL {
        let id = format!("theme:{}", th.id());
        let t = format!("主题：{}", th.display_name());
        let b = (th == st.theme).then(|| act_t.into());
        let ic = PaletteIcon::Theme(th);
        all.push(pi!(id, &cat_th, t, th_s, ic; badge = b; preview_theme = Some(th)));
    }
    let cat_lang = cat("language");
    for l in Language::ALL {
        let id = format!("lang:{}", l.code());
        let t = i18n.format(lang, "palette.language.itemTitle", &[l.display_name()]);
        let b = (l == lang).then(|| act_t.into());
        all.push(pi!(id, &cat_lang, t, l.code(), ui(ic!("globe")); badge = b));
    }
    let (cat_app, en) = (cat("app"), lang == Language::En);
    let dd = shorten_home_path(&app_data_dir().to_string_lossy());
    let rt_e = "Reload UI (Same Version, Keep Windows & PTYs)";
    let rt = pick(en, rt_e, "重载界面（同版本，窗口与终端不中断）");
    let rs_e = "Hot-reload Tier 2 UI Worker inside Tier 1 Shell with 0 window flicker";
    let rs_z = "仅同版本重载 Tier 2 界面进程，窗口、全屏空间与终端会话均不中断";
    let rs = pick(en, rs_e, rs_z);
    let rst_e = "Restart App (Keep Terminals & Daemons)";
    let rst = pick(en, rst_e, "重启应用（保留终端与后台服务）");
    let rss_e = "Restart Tier 1 Shell while keeping snaildock-muxd PTYs & cored alive";
    let rss_z = "重启外壳应用并保持所有终端与后台服务不断流";
    let rss = pick(en, rss_e, rss_z);
    let mux = c.muxd_status().is_some_and(|s| s.connected);
    let mux = mux.then(|| "muxd".into());
    let (ot, os) = (g("onboarding.reopenTitle"), g("onboarding.reopenSubtitle"));
    let (dt, ut) = (g("palette.app.revealDataDir"), g("menu.checkForUpdates"));
    all.push(pi!("app-onboarding", &cat_app, ot, os, @"sparkles"));
    all.push(pi!("app-datadir", &cat_app, dt, dd, @"folder-open"));
    all.push(pi!("app-hot-relaunch", &cat_app, rt, rs, @"refresh"; badge = mux.clone()));
    all.push(pi!("app-restart", &cat_app, rst, rss, @"refresh"; badge = mux));
    all.push(pi!("app-updates", &cat_app, ut, app_ver(), @"refresh"));
    let (ab_t, sl) = (g("menu.aboutSnailDock"), "DOCK EVERY AI. OWN YOUR SHELL.");
    all.push(pi!("app-about", &cat_app, ab_t, sl, @"info"));
    if !q.is_empty() {
        return filter_palette(&q, all);
    }
    all
}

pub fn execute_palette_command(view: &mut Ws, cmd_id: &str, cx: WsCx<'_, '_>) {
    (view.theme_preview_override, view.active_modal) = (None, None);
    if let Some(sid) = cmd_id.strip_prefix("select-sess:") {
        view.coordinator.select_session(sid);
        view.route = MR::Workspace;
    } else if let Some(aid) = cmd_id.strip_prefix("launch-acct:") {
        let acs = &view.coordinator.settings.agent_accounts;
        if let Some(a) = acs.iter().find(|a| a.id == aid).cloned() {
            spawn_cur(view, a.agent_kind, Some(a.id));
        }
    } else if let Some(tid) = cmd_id.strip_prefix("theme:") {
        if let Some(th) = ThemeId::ALL.into_iter().find(|t| t.id() == tid) {
            apply_th(view, th, cx);
        }
    } else if let Some(code) = cmd_id.strip_prefix("lang:") {
        if let Some(l) = Language::ALL.into_iter().find(|x| x.code() == code) {
            view.coordinator.settings.language = l;
            save_sync(view, cx);
        }
    } else if let Some(ag_id) = cmd_id.strip_prefix("ag-hook:") {
        palette_hook(view, ag_id, cx);
    } else if let Some(ag_id) = cmd_id.strip_prefix("ag-cfg:") {
        let sts = &view.coordinator.agent_statuses;
        if let Some(s) = sts.iter().find(|s| s.kind.id() == ag_id).cloned() {
            reveal_cfg(view, &s.config_path, s.kind);
        }
    } else if let Some(&(_, k, _, _)) = LAUNCH_CMDS.iter().find(|x| x.0 == cmd_id) {
        spawn_cur(view, k, None);
    } else {
        match cmd_id {
            "ws-matrix" => view.route = MR::MissionControl,
            "ws-dashboard" => {
                view.refresh_dashboard_cache();
                view.route = MR::Dashboard;
            }
            "ws-files" => view.toggle_project_deck(None, None, cx),
            "ws-split-workspace" => view.toggle_split_workspace(None, cx),
            "ws-split-orientation" => view.toggle_split_workspace_orientation(cx),
            "ws-split-swap" => view.swap_split_workspace_panes(cx),
            "ws-prompts" => view.toggle_drawer(ActiveDrawer::Prompts, cx),
            "ws-new-project" => view.open_new_project_modal(cx),
            "ws-new-window" => open_workspace_window(cx),
            "ws-jump-attention" => jump_attn(view),
            "ws-prev-session" => {
                view.coordinator.ping_pong_previous_session();
                (view.can_jump_back_attention, view.route) = (false, MR::Workspace);
            }
            "ws-toggle-sidebar" => view.toggle_sidebar(cx),
            "ws-compact-rail" => flip_compact(view, cx),
            "ws-zoom-in" => view.handle_zoom_action(1, cx),
            "ws-zoom-out" => view.handle_zoom_action(-1, cx),
            "ws-zoom-reset" => view.handle_zoom_action(0, cx),
            "ws-handoff" | "ws-review" => {
                match (cmd_id, view.coordinator.active_session_id.clone()) {
                    ("ws-handoff", Some(s)) => view.open_handoff_modal(&s, cx),
                    ("ws-review", Some(s)) => view.open_review_modal(&s, cx),
                    ("ws-review", None) => toast_k(view, "toast.review.rightClickHint"),
                    _ => {}
                }
            }
            "ws-settings" => view.open_settings_modal(ST::Appearance, cx),
            "ag-signal-center" => view.open_settings_modal(ST::Agents, cx),
            "ag-check-all" => view.recheck_agents_async(cx),
            "ag-add-account" => view.open_add_account_modal(cx),
            "app-onboarding" => {
                (view.onboarding_step, view.active_modal) = (1, Some(Mod::Onboarding))
            }
            "app-datadir" => reveal_data_dir(view, None, "toast.workspace.revealedDataDir"),
            "app-hot-relaunch" => view.trigger_hot_relaunch(cx),
            "app-restart" => view.restart_app_preserving_sessions(cx),
            "app-updates" => view.check_and_apply_hot_update(false, cx),
            "app-about" => open_about_window_with_parent(cx, None),
            _ => {}
        }
    }
    cx.notify();
}

pub fn render_active_modal(view: &Ws, pal: &ThemePalette, cx: WsCx<'_, '_>) -> impl IntoElement {
    let Some(modal) = view.active_modal else {
        return div().ae();
    };
    let u = Ui::new(view.coordinator.settings.ui_scale.max(0.75), pal);
    let (s, wt) = (u.s, view.pending_worktree_trust.as_ref());
    let wm = view.pending_worktree_merge.as_ref();
    let wc = view.pending_worktree_close.as_ref();
    let card: El = match modal {
        Mod::CommandPalette => render_command_palette_card(view, u, cx).ae(),
        Mod::GlobalPromptSearch => r_gps(view, s, pal, cx).ae(),
        Mod::Settings | Mod::AddAccount => view
            .settings_window
            .clone()
            .map_or_else(|| div().ae(), |e| e.into_any_element()),
        Mod::NewProject => render_new_project_card(view, u, cx).ae(),
        Mod::Handoff => render_handoff_or_review_card(view, false, u, cx).ae(),
        Mod::CrossReview => render_handoff_or_review_card(view, true, u, cx).ae(),
        Mod::RenameSession => render_rename_session_card(view, u, cx).ae(),
        Mod::Onboarding => render_onboarding_card(view, u, cx).ae(),
        Mod::ConfirmCloseSession => render_confirm_close_session_card(M::new(view, u, cx)).ae(),
        Mod::ConfirmQuitApp => render_confirm_quit_app_card(M::new(view, u, cx)).ae(),
        Mod::WorktreeTrustConfig => oel(wt, |p| r_wt(p, s, pal, cx)),
        Mod::WorktreeMerge => oel(wm, |p| r_wm(p, s, pal, cx)),
        Mod::WorktreeClose => oel(wc, |p| r_wc(p, s, pal, cx)),
        Mod::OrchestrationPlanApproval => r_op(view, s, pal, cx).ae(),
        Mod::OrchestrationBoard => r_ob(view, s, pal, cx).ae(),
    };
    let body = div().on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
    let body = body.child(card);
    match modal {
        Mod::NewProject => {
            let top = pick(view.is_window_fullscreen, 162.0, 190.0);
            let d = body.absolute().top(u.px(top)).left(u.px(16.0));
            let o = modal_ov(u, "new-project-anchored-overlay", 0.22, false, cx);
            o.child(d).ae()
        }
        Mod::CommandPalette | Mod::GlobalPromptSearch => {
            let o = modal_ov(u, "cmd-palette-backdrop-overlay", 0.18, false, cx);
            let o = o.frow().items_start().justify_center();
            o.pt(u.px(54.0)).child(body).ae()
        }
        _ => {
            let o = modal_ov(u, "modal-backdrop-overlay", 0.56, true, cx);
            o.centered().child(body).ae()
        }
    }
}

pub fn palette_child_index_for_item(
    items: &[PaletteCommandItem],
    empty_q: bool,
    sel_idx: usize,
) -> usize {
    if items.is_empty() {
        return 0;
    }
    let target = sel_idx.min(items.len() - 1);
    if !empty_q {
        return target;
    }
    let mut headers = 0usize;
    let mut last_cat = "";
    for it in &items[..=target] {
        if it.category != last_cat {
            headers += 1;
            last_cat = it.category.as_str();
        }
    }
    target + headers
}

fn render_command_palette_card(view: &Ws, u: Ui<'_>, cx: WsCx<'_, '_>) -> SD {
    let search = inp(view, u, cx, "cmd-palette-input");
    let m = M::new(view, u, cx);
    let (M(_, _, p, s, _, cx), (fg, sec, mu, ac)) = (m, m.cols());
    let empty_q = view.palette_buf.as_str().trim().is_empty();
    let items = cached_palette_items(view);
    let sel_idx = view.palette_selected_idx.min(items.len().saturating_sub(1));
    let cw = (600.0 * s).min(view.last_window_width.max(1100.0) - 48.0);
    let ch = (520.0 * s).min(view.last_window_height.max(600.0) - 110.0);
    let (mut rows, mut last_cat) = (Vec::<El>::new(), String::new());
    let (hbg, sc_bg, sc_bd) = (u.a(p.row_hover_bg, 0.72), u.a(p.card_bg, 0.85), m.bd(0.85));
    for (idx, it) in items.iter().enumerate() {
        if empty_q && it.category != last_cat {
            last_cat = it.category.clone();
            let pt = u.px(pick(idx == 0, 4.0, 10.0));
            let d = u.m(last_cat.clone(), 11.0).wf().px(u.px(10.0));
            rows.push(d.pt(pt).pb(u.px(4.0)).med().ae());
        }
        let (sel, cid, pth) = (idx == sel_idx, it.id.clone(), it.preview_theme);
        let bg = pick(sel, u.a(p.row_active_bg, 0.78), u.a(0, 0.0));
        let bd = pick(sel, u.a(p.border_active, 0.72), u.a(0, 0.0));
        let ic = render_palette_icon(&it.icon, u);
        let ttl = u.sb(it.title.clone(), 13.5, fg).nw();
        let sub = u.m(it.subtitle.clone(), 12.0).trc();
        let left = u.row(10.0).f1().c3(ic, ttl, sub);
        let bdg = it.badge.clone().map(|b| u.tag(b, ac, 0.18));
        let mk_sc = |sc: &'static str| u.mono(sc, 11.0, sec).spa((6.5, 2.0), sc_bg, sc_bd, 5.0, s);
        let right = u.row(6.0).fs0().co(bdg).co(it.shortcut.map(mk_sc));
        let mv = cx.listener(move |t, _, _, cx| hover_pal(t, idx, pth, cx));
        let id = sid(format!("pal-item-{cid}"));
        let ck = cx.listener(move |t, _, _, cx| execute_palette_command(t, &cid, cx));
        let r = u.between().id(id).wf().gap(u.px(10.0));
        let r = r.spa((12.0, 8.5), bg, bd, 8.5, s).hov_bg(hbg);
        rows.push(r.on_mouse_move(mv).on_click(ck).c2(left, right).ae());
    }
    if rows.is_empty() {
        rows.push(u.m(m.t("palette.empty"), 12.5).p(u.px(20.0)).ae());
    }
    let pf = |k| m.tp("palette.footer", k);
    let ft_d = format!("↑↓ {} ↵ {}", pf("navigate"), pf("runDismiss"));
    let pv = view.theme_preview_override.is_some();
    let foot = pick(pv, pf("previewing"), ft_d);
    let (cbg, cbd) = (u.a(p.card_bg, 0.7), m.bd(0.8));
    let cnt = u.mono(items.len().to_string(), 11.0, mu);
    let cnt = cnt.spa((7.5, 2.5), cbg, cbd, 5.5, s);
    let cmd_i = ic!(u, "command", 16.0, ac).fs0();
    let hdr = u.row(11.0).wf().pad(16.0 * s, 13.0 * s).bb(m.bd(0.72));
    let hdr = hdr.c3(cmd_i, div().flex_1().child(search), cnt);
    let list = u.col(2.0).id("cmd-palette-list").flex_1();
    let list = list
        .pad(10.0 * s, 8.0 * s)
        .oy()
        .track_scroll(&view.palette_scroll_handle)
        .co(rows);
    let ftr = u.between().wf().pad(16.0 * s, 8.0 * s);
    let ftr = ftr.bg(u.a(p.sidebar_dock_bg, 0.94)).bt(m.bd(0.65));
    let ftr = ftr.txt(11.0 * s, mu).c2(foot, u.mono("⌘K", 11.0, mu));
    let card = u.col(0.0).id("cmd-palette-card").w(px(cw));
    let card = card.max_h(px(ch)).sa(h(p.modal_bg), m.bd(0.95), 13.0, s);
    card.clip().c3(hdr, list, ftr)
}

fn render_new_project_card(view: &Ws, u: Ui<'_>, cx: WsCx<'_, '_>) -> SD {
    let input = inp(view, u, cx, "np-project-name-input");
    let m = M::new(view, u, cx);
    let (M(_, _, p, s, lang, cx), (_, sec, mu, ac)) = (m, m.cols());
    let (sel, np) = (view.modal_selected_agent, |k: &str| m.tp("newProject", k));
    let p_raw = view.new_project_parent_buf.as_str().trim().to_string();
    let p_disp = if p_raw.is_empty() {
        "~/projects".into()
    } else {
        shorten_home_path(&p_raw)
    };
    let nm_raw = view.modal_primary_buf.as_str().trim();
    let mode = view.new_project_open_existing_mode;
    let target = crate::workspace::resolve_new_project_target(&p_raw, nm_raw, mode);
    let (exists_dir, badge) = match target {
        Err(ek) => (false, Some((m.t(ek).to_string(), p.danger))),
        Ok(dir) => match probe_np(view, dir) {
            (true, _) => (false, Some((np("statusFileConflict"), p.danger))),
            (_, true) => (true, Some((np("statusExists"), p.ready))),
            _ => (false, Some((np("statusWillCreate"), ac))),
        },
    };
    let focused = view.effective_input_surface() == IS::ModalPrimary;
    let k1 = "newProject.openAndStart";
    let cta_k = pick(exists_dir, k1, "newProject.createAndStart");
    let cta_lbl = I18n::global().format(lang, cta_k, &[sel.compact_name()]);
    let open_ex = u.row(5.5).id("np-open-existing-link").ptr();
    let open_ex = open_ex.txt(12.5 * s, ac).hover(|st| st.opacity(0.85));
    let oe_l = np("openExistingLink");
    let open_ex = open_ex.clk_cx(cx, open_np_existing);
    let open_ex = open_ex.c2(ic!(u, "folder", 13.5, ac), oe_l);
    let d_txt = u.mono(p_disp, 11.5, sec).max_w(u.px(180.0)).truncate();
    let d_bg = u.a(p.card_bg, 0.9);
    let dir_c = u.row(5.5).id("np-change-dir-chip");
    let dir_c = dir_c.spa((9.5, 4.0), d_bg, m.bd(0.7), 6.5, s);
    let dir_c = dir_c.hov_bd(h(p.border_active)).clk_cx(cx, pick_np_parent);
    let dir_c = dir_c.c2(d_txt, ic!(u, "chevron-down", 11.0, mu));
    let set_ag: fn(&mut Ws, AK) = |v, k| v.modal_selected_agent = k;
    let ags = m.ag_tiles("np", &AK::ALL, sel, (9.5, 0.72, true), set_ag);
    let on_ac = p.on_solid(ac);
    let enter = u.mono("↵", 11.5, on_ac);
    let enter = enter.spr((5.0, 1.0), 4.5, u.a(on_ac, 0.16), s);
    let cta = u.row(7.0).id("np-confirm-cta").wf().h(u.px(40.0));
    let cta = cta.mt(u.px(2.0)).rounded(u.px(10.0)).bg(rgb(ac)).centered();
    let cta = cta.ptr().hover(|st| st.opacity(0.92));
    let cta_t = u.c(cta_lbl, 13.5, on_ac).bold();
    let cta = cta.clk_cx(cx, |v, cx| v.confirm_new_project_modal(cx));
    let cta = cta.c2(cta_t, enter);
    let ibd = pick(focused, u.a(p.border_active, 0.85), m.bd(0.9));
    let ibox = u.row(10.0).wf().h(u.px(44.0)).px(u.px(13.0));
    let ibox = ibox.sa(h(p.capsule_bg), ibd, 10.0, s);
    let f_ic = ic!(u, "folder", 15.5, ac).fs0();
    let ibox = ibox.c2(f_ic, div().flex_1().child(input));
    let loc_l = m.r2(8.0, u.m(np("locationLabel"), 12.0), dir_c);
    let bdg_el = badge.map(|(msg, c)| u.tag(msg, c, 0.16));
    let loc_r = u.between().wf().gap(u.px(8.0)).child(loc_l).co(bdg_el);
    let ag_t = u.m(np("toolLabel"), 12.0);
    let ag_row = m.c2(8.0, ag_t, u.row(6.5).wf().co(ags)).wf();
    let hdr = m.btw(u.b(np("title"), 16.5), open_ex);
    let card = u.col(13.0).id("new-project-popover-card").w(u.px(376.0));
    let card = card.p(u.px(18.0)).sa(h(p.modal_bg), m.bd(0.95), 14.0, s);
    card.c3(hdr, ibox, loc_r).c2(ag_row, cta)
}

fn render_handoff_or_review_card(view: &Ws, is_rev: bool, u: Ui<'_>, cx: WsCx<'_, '_>) -> Div {
    let iid = pick(is_rev, "rv-focus-input", "ho-next-goal-input");
    let input = inp(view, u, cx, iid);
    let m = M::new(view, u, cx);
    let (M(_, _, p, s, _, cx), (fg, sec, _, ac)) = (m, m.cols());
    let sel = view.modal_selected_agent;
    let (accent, pfx) = pick(is_rev, (p.purple, "rv"), (ac, "ho"));
    let agents = pick(is_rev, AK::AI_AGENTS.as_slice(), AK::ALL.as_slice());
    let (l1, l2) = ("最近变更与近期指令（推荐）", "整个会话与全部提交");
    let s1 = (HS::RecentRecommended, "scope-recent", l1);
    let s2 = (HS::FullSession, "scope-full", l2);
    let scopes = [s1, s2].into_iter().map(|(sc, id, l)| {
        let act = view.modal_handoff_scope == sc;
        let bg = pick(act, u.a(ac, 0.22), m.cbg());
        let bd = pick(act, h(ac), m.bd(0.6));
        let d = div().id(id).flex_1().spa((9.5, 5.5), bg, bd, 7.0, s);
        let d = d.txt(11.5 * s, pick(act, fg, sec)).ptr();
        d.clk(cx, move |v| v.modal_handoff_scope = sc).child(l)
    });
    let ag_pills = agents.iter().copied().map(|k| {
        let act = k == sel;
        let bg = pick(act, u.a(p.row_active_bg, 0.9), m.cbg());
        let bd = pick(act, h(accent), m.bd(0.65));
        let id = sid(format!("{pfx}-ag-{}", k.id()));
        let d = u.row(6.0).id(id).spa((9.5, 5.5), bg, bd, 7.5, s).ptr();
        let d = d.clk(cx, move |v| v.modal_selected_agent = k);
        d.c2(mark(k, 14.0 * s, u.pal), u.t(k.short_name(), 11.5))
    });
    let cf_k = pick(is_rev, "review.modal.confirm", "handoff.modal.confirm");
    let confirm = m.cta(format!("{pfx}-confirm"), m.t(cf_k), accent);
    let confirm = confirm.clk_cx(cx, move |v, cx| exec_ho_rev(v, is_rev, cx));
    let rv_n = "基于当前仓库客观 Git Diff 与任务指令生成审查单，先输出分级修复方案，不擅自改代码。";
    let note = pick(is_rev, rv_n, m.t("handoff.modal.note"));
    let t_k = pick(is_rev, "review.modal.title", "handoff.modal.title");
    let p_tag = is_rev.then(|| u.tag(m.t("review.submenu.planFirstBadge"), p.purple, 0.22));
    let hdr = u.row(8.0).child(u.b(m.t(t_k), 16.0)).co(p_tag);
    let foot = m.r2(8.0, m.cancel(format!("{pfx}-cancel")), confirm).je();
    let pills = u.row(6.0).wrap().co(ag_pills);
    let sc_row = u.row(6.0).wf().co(scopes);
    let d = m.modal(500.0, 18.0, 12.0, h(accent), 13.0);
    d.c3(hdr, u.m(note, 11.5), pills).c3(sc_row, input, foot)
}

fn render_rename_session_card(view: &Ws, u: Ui<'_>, cx: WsCx<'_, '_>) -> Div {
    let input = inp(view, u, cx, "rename-session-input");
    let m = M::new(view, u, cx);
    let rl = m.t("session.renameReset");
    let rst = u.btn("rename-reset-auto", rl, m.2.accent, m.cbg());
    let rst = rst.clk(m.5, reset_rename);
    let hdr = m.btw(u.b(m.t("session.renameTitle"), 15.0), rst);
    let d = m.modal(410.0, 18.0, 12.0, h(m.2.border_active), 12.0);
    d.c3(hdr, input, u.m(m.t("session.renameHint"), 11.0))
}

fn render_onboarding_card(view: &Ws, u: Ui<'_>, cx: WsCx<'_, '_>) -> Div {
    let dir_in = (view.onboarding_step != 1).then(|| inp(view, u, cx, "ob-ws-dir-input"));
    let m = M::new(view, u, cx);
    let (M(_, _, p, s, _, cx), (fg, _, mu, ac)) = (m, m.cols());
    let (step, ob) = (view.onboarding_step, |k: &str| m.tp("onboarding", k));
    let statuses = view.coordinator.agent_statuses.clone();
    let any_inst = statuses.iter().any(|x| x.installed);
    let ws_dir = view.onboarding_dir_buf.as_str().to_string();
    let (sel_ag, risky) = (view.onboarding_selected_agent, is_risky_dir(&ws_dir));
    let step_b = |n: u8, id: &'static str, lbl: String| {
        let c = pick(step == n, fg, mu);
        let bg = pick(step == n, u.a(ac, 0.24), m.cbg());
        let b = u.btn(id, lbl, c, bg);
        b.clk(cx, move |v| v.onboarding_step = n)
    };
    let s1_l = ob(pick(any_inst, "step1.ready", "step1.zero"));
    let s1 = step_b(1, "ob-step-1", s1_l);
    let s2 = step_b(2, "ob-step-2", ob("step2"));
    let skip = u.m(ob("skipToWorkspace"), 11.0).id("ob-skip-btn");
    let skip = skip.ptr().clk(cx, skip_ob);
    let top = m.btw(m.r2(8.0, s1, s2), skip);
    let body = if let Some(dir_in) = dir_in {
        let fnm = Path::new(&ws_dir).file_name();
        let dnm = fnm.map_or_else(|| ws_dir.clone(), |n| n.to_string_lossy().into_owned());
        let cta_l = I18n::format_template(ob("s2.launchCta"), &[&dnm, sel_ag.short_name()]);
        let browse = u.btn("ob-browse-folder", ob("s2.browseFolder"), ac, m.cbg());
        let browse = browse.clk_cx(cx, pick_ob_dir);
        let set_ob: fn(&mut Ws, AK) = |v, k| v.onboarding_selected_agent = k;
        let ags = m.ag_tiles("ob", &AK::ALL, sel_ag, (7.0, 0.6, false), set_ob);
        let starters = OB_STARTERS.iter().copied().map(|(id, k)| {
            let (pt, dir) = (ob(&format!("starter.{k}Prompt")), ws_dir.clone());
            let lb = format!("💡 {}", ob(&format!("starter.{k}Label")));
            let b = m.sb(id, lb).rounded_full();
            let b = b.clk(cx, move |v| finish_ob_launch(v, sel_ag, &dir, Some(&pt)));
            b.hover(move |st| st.bd1(h(ac)))
        });
        let st_r = u.row(6.0).wrap().co(starters);
        let st_box = m.c2(5.0, u.m(ob("starter.title"), 11.0), st_r);
        let back = m.sb("ob-back-step1", ob("s2.backStep1"));
        let back = back.clk(cx, |v| v.onboarding_step = 1);
        let done = m.cta("onboarding-done", cta_l, ac);
        let done = done.clk(cx, move |v| finish_ob_launch(v, sel_ag, &ws_dir, None));
        let warn = risky.then(|| {
            let txt = I18n::format_template(ob("s2.riskyPathWarn"), &["~/projects/my-ai-workspace"]);
            u.c(txt, 11.0, p.warning)
        });
        let dir_row = m.r2(8.0, div().flex_1().child(dir_in), browse);
        let (t2, s2_t) = (u.b(ob("s2.title"), 17.0), u.m(ob("s2.sub"), 11.5));
        let col = u.col(10.0).c3(t2, s2_t, dir_row).co(warn);
        col.c3(u.row(6.0).co(ags), st_box, m.btw(back, done))
    } else {
        let rows = statuses.into_iter().map(|st| {
            let k = st.kind;
            let right: El = if st.hook_connected {
                let lb = format!("✓ {}", ob("s1.connected"));
                u.tag(lb, p.ready, 0.2).ae()
            } else if st.installed {
                let (id, lb) = (format!("ob-hook-{}", k.id()), m.t("connections.authorize"));
                let b = m.ba(id, lb, ac, 0.22);
                b.clk_cx(cx, move |v, cx| connect_hook(v, k, cx)).ae()
            } else {
                let (id, lb) = (format!("ob-install-{}", k.id()), ob("s1.installAndWake"));
                let b = m.ba(id, lb, p.warning, 0.18);
                b.clk(cx, move |v| launch_install_shell(v, k)).ae()
            };
            let t_k = u.t(k.display_name(), 12.5).med();
            let info = m.c2(0.0, t_k, u.m(m.t(k.tagline_key()), 10.5));
            let row = m.btw(m.r2(9.0, mark(k, 16.0 * s, u.pal), info), right);
            row.spr((12.0, 8.5), 8.5, m.cbg(), s)
        });
        let p_ck = cx.listener(|v, _, _, cx| v.open_settings_modal(ST::General, cx));
        let p_lnk = u.m(ob("s1.configureProxy"), 10.5).id("ob-proxy-link");
        let p_lnk = p_lnk.pad(8.0 * s, 3.5 * s).ptr().on_click(p_ck);
        let p_lnk = p_lnk.hover(move |st| st.text_color(rgb(ac)));
        let next_l = format!("{} →", ob("s1.nextToWorkspace"));
        let next = m.cta("ob-next-step2", next_l, ac);
        let next = next.clk(cx, |v| v.onboarding_step = 2);
        let ttl = ob(pick(any_inst, "s1.readyTitle", "s1.zeroTitle"));
        let foot = m.btw(p_lnk, next).pt(u.px(4.0));
        u.col(10.0).child(u.b(ttl, 17.0)).co(rows).child(foot)
    };
    m.modal(620.0, 22.0, 14.0, h(ac), 14.0).c2(top, body)
}

fn render_confirm_close_session_card(m: M<'_, '_>) -> Div {
    let M(v, u, p, _, _, cx) = m;
    let sid = v.modal_target_session_id.clone().unwrap_or_default();
    let (l, dg) = (m.t("common.closeSession"), p.danger);
    let pr = u.btn("confirm-close-proceed", l, dg, u.a(dg, 0.25));
    let pr = pr.bd1(u.a(dg, 0.55)).clk_cx(cx, move |v, cx| close_sess(v, &sid, cx));
    let foot = m.r2(10.0, m.cancel("confirm-close-cancel"), pr).je();
    let tt = m.t("alert.closeRunningSessionTitle");
    let ms = m.t("alert.closeRunningSessionMessage");
    m.alert(420.0, p.warning, tt, ms).child(foot)
}

fn render_confirm_quit_app_card(m: M<'_, '_>) -> Div {
    let (M(v, u, p, s, lang, cx), (fg, _, _, ac)) = (m, m.cols());
    let dm_owned = v.dirty_deck_draft_summary(cx);
    let dm = dm_owned.as_ref().map(|(p, cf)| (p.as_path(), *cf));
    let busy = v.coordinator.busy_sessions_snapshot(dm);
    let mux = v.coordinator.muxd_status().is_some_and(|s| s.connected);
    let tot = v.coordinator.sessions.len();
    let (title, msg, bcol, quit_lbl) = quit_copy(lang, p, busy.len(), tot, mux);
    let busy_list = (!busy.is_empty()).then(|| {
        let rows = busy.into_iter().enumerate().map(|(i, it)| {
            let s_opt = it.session_id.clone();
            let col = pick(is_crit(&it.reason), p.danger, p.warning);
            let id = sid(format!("busy-quit-item-{i}"));
            let r = u.between().id(id).wf().gap(u.px(8.0));
            let r = r.spa((10.0, 7.0), m.cbg(), m.bd(0.7), 7.0, s);
            let r = r.hov_bg(h(p.row_hover_bg));
            let r = r.clk_cx(cx, move |v, cx| focus_busy_item(v, s_opt.as_deref(), cx));
            let tag = u.tag(it.reason.label(lang), col, 0.2);
            r.c2(u.t(it.title, 12.0).trc(), tag)
        });
        let lst = u.col(5.0).id("quit-busy-items-list").wf();
        lst.max_h(u.px(190.0)).oy().co(rows)
    });
    let qb = |id: &'static str, l: &'static str, c: (u32, u32), a: (f32, f32)| {
        u.btn(id, l, c.0, u.a(c.1, a.0)).bd1(u.a(c.1, a.1))
    };
    let do_quit = |det: bool| cx.listener(move |v, _, w, cx| quit_app(v, det, w, cx));
    let rl_ck = cx.listener(|v, _, _, cx| v.trigger_hot_relaunch(cx));
    let rl_l = m.bi("重载界面", "Reload UI");
    let dt_l = m.bi("后台保持并退出", "Exit & Keep Terminals");
    let (id_r, id_d) = ("confirm-quit-hot-relaunch", "confirm-quit-detach");
    let rl = mux.then(|| qb(id_r, rl_l, (fg, ac), (0.22, 0.5)).on_click(rl_ck));
    let dt = mux.then(|| qb(id_d, dt_l, (p.ready, p.ready), (0.22, 0.55)).on_click(do_quit(true)));
    let id_p = "confirm-quit-proceed";
    let pr = qb(id_p, quit_lbl, (p.danger, p.danger), (0.28, 0.6));
    let pr = pr.on_click(do_quit(false));
    let can = m.cancel("confirm-quit-cancel");
    let foot = u.row(8.0).wrap().je().child(can);
    let foot = foot.co(rl).co(dt).child(pr);
    m.alert(520.0, bcol, title, msg).co(busy_list).child(foot)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, cat: &str, title: &str, subtitle: &str) -> PaletteCommandItem {
        PaletteCommandItem {
            id: id.into(),
            category: cat.into(),
            title: title.into(),
            subtitle: subtitle.into(),
            shortcut: None,
            badge: None,
            preview_theme: None,
            icon: PaletteIcon::Agent(AgentKind::Codex),
        }
    }

    #[test]
    fn palette_filtering_risky_dir_and_font_size_clamp() {
        let items = vec![
            item("sub", "Theme", "Dark Palette", "open settings panel"),
            item("title", "Workspace", "Open Settings", "configure app"),
            item("cat", "App Settings", "Manage Accounts", "oauth tokens"),
        ];
        let ranked = filter_palette("settings", items.clone());
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].id, "title");
        let fuzzy = filter_palette("oset", items.clone());
        assert!(fuzzy.iter().any(|i| i.id == "title"));
        assert!(filter_palette("zzz_no_match_999", items).is_empty());

        let grouped = vec![
            item("a1", "Workspace", "A1", ""),
            item("a2", "Workspace", "A2", ""),
            item("b1", "Theme", "B1", ""),
            item("c1", "Agents", "C1", ""),
        ];
        assert_eq!(palette_child_index_for_item(&[], true, 0), 0);
        assert_eq!(palette_child_index_for_item(&grouped, true, 0), 1);
        assert_eq!(palette_child_index_for_item(&grouped, true, 1), 2);
        assert_eq!(palette_child_index_for_item(&grouped, true, 2), 4);
        assert_eq!(palette_child_index_for_item(&grouped, true, 3), 6);
        assert_eq!(palette_child_index_for_item(&grouped, true, 99), 6);
        assert_eq!(palette_child_index_for_item(&grouped, false, 0), 0);
        assert_eq!(palette_child_index_for_item(&grouped, false, 2), 2);
        assert_eq!(palette_child_index_for_item(&grouped, false, 99), 3);

        let home = dirs::home_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        assert!(is_risky_dir(""));
        assert!(is_risky_dir("/"));
        assert!(is_risky_dir("~"));
        assert!(is_risky_dir("~/"));
        if !home.is_empty() {
            assert!(is_risky_dir(&home));
            assert!(is_risky_dir(&format!("{home}/")));
            assert!(is_risky_dir(&format!("{home}/Desktop")));
            assert!(!is_risky_dir(&format!("{home}/projects/demo-repo")));
        }
    }
}
