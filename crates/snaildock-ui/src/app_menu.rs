use gpui::{
    div, prelude::*, px, rgb, Context as Cx, Div, Hsla, IntoElement as Ie, MouseButton,
    ParentElement, SharedString as Ss, Stateful, Styled, Window,
};
use snaildock_domain::{AgentKind, I18n, Language, ThemeId};
use snaildock_platform::{app_data_dir, reveal_in_finder};

use crate::icons::{agent_brand_hex, render_agent_mark};
use crate::theme::ThemePalette as Pal;
use crate::ui_kit::{
    close_x, on_click, on_click_cx, on_click_win, on_down, pick, pill_btn, popover_scrim,
    section_hdr, Ui, UiExt,
};
use crate::workspace::{
    open_about_window_with_parent, ActiveModal, SnailDockWorkspaceView as Ws, MainRoute,
    SettingsTab,
};

type StDiv = Stateful<Div>;

const SHORTCUTS: &[(&str, &str)] = &[
    ("menu.shortcuts.quickCommands", "⌘K"),
    ("menu.shortcuts.allSettings", "⌘,"),
    ("menu.shortcuts.jumpWaiting", "⌘."),
    ("menu.shortcuts.returnPrev", "⌘["),
    ("menu.shortcuts.switchProjectSession", "⌘1–9"),
    ("menu.shortcuts.toggleSidebar", "⌘B"),
    ("menu.missionOverview", "⇧⌘M"),
    ("menu.usageStats", "⇧⌘D"),
    ("menu.projectFilesChanges", "⌘O"),
    ("menu.splitWorkspace", "⌘D"),
    ("menu.promptHistory", "⌘L"),
    ("menu.shortcuts.newTerminal", "⌘N"),
    ("menu.newWindow", "⌘T"),
    ("menu.shortcuts.terminalFind", "⌘F"),
];
const FOOTER_ITEMS: &[(&str, &str)] = &[
    ("appmenu-recheck", "menu.popover.recheckShort"),
    ("appmenu-datadir", "menu.popover.dataDirShort"),
    ("appmenu-onboarding", "menu.popover.onboardingShort"),
    ("appmenu-settings", "menu.settings"),
    ("appmenu-check-updates", "menu.checkForUpdates"),
    ("appmenu-about", "menu.aboutSnailDock"),
    ("appmenu-quit", "menu.quitSnailDock"),
];
const CHECKS: [&str; 4] = [
    "firstMessage",
    "parallelAgent",
    "previewFiles",
    "crossReview",
];

trait AExt: Styled + Sized {
    fn rbg(self, u: Ui<'_>, x: f32, y: f32, r: f32, bg: Hsla) -> Self {
        self.pad(x * u.s, y * u.s)
            .rounded(u.px(r))
            .bg(bg)
            .cursor_pointer()
    }
    fn sbox(self, u: Ui<'_>, x: f32, y: f32, bg: Hsla, bd: Hsla, r: f32) -> Self {
        self.pad(x * u.s, y * u.s)
            .surface_a(bg, bd, r * u.s)
            .cursor_pointer()
    }
}
impl<T: Styled + Sized> AExt for T {}

fn spawn_close(v: &mut Ws, k: AgentKind, acc: Option<String>) {
    if let Some(p) = v.coordinator.active_project_path() {
        let _ = v.coordinator.spawn_session(&p, k, acc);
        (v.route, v.show_app_menu_popover) = (MainRoute::Workspace, false);
    }
}

fn open_onboard(v: &mut Ws, agent: Option<AgentKind>) {
    v.show_app_menu_popover = false;
    if let Some(k) = agent {
        v.onboarding_selected_agent = k;
    }
    (v.onboarding_step, v.active_modal) = (1, Some(ActiveModal::Onboarding));
}

fn run_footer(i: usize, v: &mut Ws, win: &mut Window, cx: &mut Cx<Ws>) {
    let (lang, i18n) = (v.coordinator.settings.language, I18n::global());
    if i != 3 {
        v.show_app_menu_popover = false;
    }
    match i {
        0 => v.recheck_agents_async(cx),
        1 => {
            reveal_in_finder(&app_data_dir());
            v.coordinator
                .show_toast(i18n.get(lang, "toast.workspace.revealedDataDir"));
        }
        2 => open_onboard(v, None),
        3 => v.open_settings_modal(SettingsTab::Appearance, cx),
        4 => v.trigger_background_update_check(true, cx),
        5 => open_about_window_with_parent(cx, Some(win.bounds())),
        _ => v.request_quit_app(cx),
    }
}

fn run_check(i: usize, v: &mut Ws, cx: &mut Cx<Ws>) {
    v.show_checklist_popover = false;
    match i {
        0 => v.route = MainRoute::Workspace,
        1 => {
            (v.radial_launcher_project, v.radial_launcher_anchor) =
                (v.coordinator.active_project_path(), None)
        }
        2 => v.open_project_deck(None, None, cx),
        _ => {
            if let Some(sid) = v.coordinator.active_session_id.clone() {
                v.open_review_modal(&sid, cx);
            }
        }
    }
}

pub fn render_exploration_checklist(v: &Ws, pal: &Pal, cx: &mut Cx<Ws>) -> impl Ie {
    let st = &v.coordinator.settings;
    if st.onboarding_checklist_dismissed || v.sidebar_hidden {
        return div().into_any_element();
    }
    let s = st.ui_scale.max(0.75);
    let m = M(Ui::new(s, pal), st.language, cx);
    let (u, ms, ss) = (m.0, &st.onboarding_milestones, &v.coordinator.sessions);
    let has = |k: &str| ms.iter().any(|x| x == k);
    let done = [
        has("launch_agent") || ss.iter().any(|x| !x.prompts.is_empty()),
        has("parallel_sessions") || ss.len() >= 2,
        has("open_deck") || matches!(v.route, MainRoute::ProjectDeck | MainRoute::SplitWorkspace),
        ss.iter().any(|x| x.review_parent_id.is_some()),
    ];
    let (spk, bd) = (
        |sz| u.icon("icons/ui/sparkles.svg", sz, pal.accent),
        u.a(pal.accent, 0.45),
    );
    if !v.show_checklist_popover {
        let cnt = done.iter().filter(|&&b| b).count();
        let d = u
            .row(6.0)
            .id("exploration-checklist-pill")
            .absolute()
            .bottom(u.px(44.0))
            .left(u.px(14.0))
            .sbox(u, 10.0, 4.5, rgb(pal.modal_bg).into(), bd, 999.0)
            .on_click(on_click(m.2, |v| v.show_checklist_popover = true));
        return d
            .child(spk(12.0))
            .child(u.t(
                format!("{} ({cnt}/4)", m.t("onboarding.checklist.pill")),
                11.0,
            ))
            .into_any_element();
    }
    let hide = on_click(m.2, |v| v.show_checklist_popover = false);
    let ttl = u
        .row(6.0)
        .child(spk(12.5))
        .child(u.t(m.t("onboarding.checklist.title"), 12.0));
    let hdr = u
        .between()
        .child(ttl)
        .child(close_x("checklist-collapse-btn", s, pal, hide));
    let rows = CHECKS.iter().enumerate().map(|(i, k)| {
        let ok = done[i];
        let t1 = u.c(
            m.t(&format!("onboarding.checklist.{k}")),
            11.5,
            pick(ok, pal.text_secondary, pal.text_primary),
        );
        let t2 = u.m(m.t(&format!("onboarding.checklist.{k}Hint")), 10.0);
        let mk = u.c(
            pick(ok, "✓", "○"),
            11.5,
            pick(ok, pal.ready, pal.text_muted),
        );
        div()
            .id(Ss::from(format!("onboarding-checklist-item-{i}")))
            .pad(7.0 * s, 5.0 * s)
            .rounded(u.px(7.0))
            .flex()
            .flex_row()
            .items_start()
            .gap(u.px(7.0))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(pal.row_hover_bg)))
            .on_click(on_click_cx(m.2, move |v, cx| run_check(i, v, cx)))
            .children([mk, u.col(1.0).children([t1, t2])])
    });
    let dis = u
        .m(m.t("onboarding.checklist.dismiss"), 10.5)
        .id("onboarding-checklist-popover-dismiss")
        .cursor_pointer()
        .on_click(on_click(m.2, |v| {
            v.coordinator.settings.onboarding_checklist_dismissed = true;
            v.coordinator.save_settings();
            v.show_checklist_popover = false;
        }))
        .hover(|s| s.text_color(rgb(pal.text_primary)));
    let card = m
        .pop("onboarding-checklist-popover", (8.0, 292.0, 11.0), bd)
        .bottom(u.px(44.0))
        .child(hdr)
        .children(rows)
        .child(div().flex().flex_row().justify_end().child(dis));
    m.scrim("onboarding-checklist-scrim", card, |v| {
        v.show_checklist_popover = false
    })
    .into_any_element()
}

struct M<'a, 'b, 'c>(Ui<'a>, Language, &'b Cx<'c, Ws>);
impl<'a, 'b, 'c> M<'a, 'b, 'c> {
    fn t(&self, k: &str) -> String {
        I18n::global().get(self.1, k).into()
    }
    fn ps(&self, id: String, l: impl Into<Ss>, on: bool, f: impl Fn(&mut Ws) + 'static) -> StDiv {
        pill_btn(id, l, self.0.s, on, self.0.pal).on_click(on_click_cx(self.2, move |v, cx| {
            f(v);
            v.sync_native_menus(cx);
        }))
    }
    fn pop(&self, id: &'static str, d: (f32, f32, f32), bd: Hsla) -> StDiv {
        self.0
            .col(d.0)
            .id(id)
            .absolute()
            .left(self.0.px(14.0))
            .w(self.0.px(d.1))
            .p(self.0.px(12.0))
            .surface_a(rgb(self.0.pal.modal_bg).into(), bd, d.2 * self.0.s)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    }
    fn sec(&self, k: &str, body: Div) -> Div {
        self.0
            .col(5.0)
            .children([section_hdr(self.t(k), None, self.0.s, self.0.pal), body])
    }
    fn scrim(&self, id: &'static str, card: StDiv, f: impl Fn(&mut Ws) + 'static) -> StDiv {
        popover_scrim(id, on_down(self.2, f)).child(card)
    }
    fn rw<E: Ie>(&self, g: f32, it: impl IntoIterator<Item = E>) -> Div {
        self.0.row(g).flex_wrap().children(it)
    }
}

pub fn render_app_menu_popover(v: &Ws, pal: &Pal, cx: &mut Cx<Ws>) -> impl Ie {
    let st = &v.coordinator.settings;
    let (s, lang) = (st.ui_scale.max(0.75), st.language);
    let cur_th = st.theme;
    let (show_sc, accounts) = (v.app_menu_show_shortcuts, st.agent_accounts.clone());
    let m = M(Ui::new(s, pal), lang, cx);
    let u = m.0;

    let ag_it = AgentKind::ALL.into_iter().map(|k| {
        let inst = v.is_agent_installed(k);
        let id = Ss::from(format!("appmenu-launch-{}", k.id()));
        let (bg, bd) = (rgb(pal.card_bg).into(), u.a(pal.border_subtle, 0.75));
        let d = u.col(3.5).id(id).flex_1().sbox(u, 0.0, 6.5, bg, bd, 7.5);
        let d = d.opacity(pick(inst, 1.0, 0.45)).items_center();
        let bhex = agent_brand_hex(k, u.pal);
        let d = d.hover(move |s| s.border_color(rgb(bhex)));
        let cb = on_click(m.2, move |v| {
            if inst {
                spawn_close(v, k, None)
            } else {
                open_onboard(v, Some(k))
            }
        });
        let mk = render_agent_mark(k, 15.0 * s, u.pal);
        let nm = u.sec(k.compact_name(), 10.0);
        d.on_click(cb).child(mk).child(nm)
    });
    let agents = u.row(5.0).children(ag_it);
    let accs = (!accounts.is_empty()).then(|| {
        let it = accounts.into_iter().map(|a| {
            let (aid, ak) = (a.id, a.agent_kind);
            let lbl = format!("{} · {}", ak.compact_name(), a.label);
            let id = Ss::from(format!("appmenu-acc-{aid}"));
            let bg = u.a(agent_brand_hex(ak, u.pal), 0.16);
            let d = u.t(lbl, 10.5).id(id).rbg(u, 7.0, 2.5, 5.0, bg);
            d.on_click(on_click(m.2, move |v| {
                spawn_close(v, ak, Some(aid.clone()))
            }))
        });
        m.rw(4.0, it)
    });
    let th_it = ThemeId::ALL.into_iter().map(|th| {
        let on = th == cur_th;
        let bg = pick(on, u.a(pal.accent, 0.24), rgb(pal.card_bg).into());
        let bd = pick(on, rgb(pal.accent).into(), u.a(pal.border_subtle, 0.6));
        let id = Ss::from(format!("appmenu-th-{}", th.id()));
        let d = u.row(5.0).id(id).sbox(u, 8.0, 4.0, bg, bd, 6.0);
        let cb = on_click_cx(m.2, move |v, cx| {
            v.apply_theme(th);
            v.sync_native_menus(cx);
        });
        let dot = u.dot(8.0, Pal::for_theme(th).accent);
        d.on_click(cb).children([dot, u.t(th.display_name(), 11.0)])
    });
    let themes = m.rw(5.0, th_it);
    let ln_it = Language::ALL.into_iter().map(|l| {
        let id = format!("appmenu-lang-{}", l.code());
        m.ps(id, l.display_name(), l == lang, move |v| {
            v.coordinator.settings.language = l;
            v.coordinator.save_settings();
        })
    });
    let langs = m.rw(4.0, ln_it);
    let sc_rows = show_sc.then(|| {
        let d = u.col(3.0).pt(u.px(4.0)).border_t_1();
        let d = d.border_color(u.a(pal.border_subtle, 0.5));
        let row = |&(k, sc): &(&str, &'static str)| {
            u.between().children([u.sec(m.t(k), 11.0), u.m(sc, 11.0)])
        };
        d.children(SHORTCUTS.iter().map(row))
    });
    let sc_cb = on_click(m.2, |v| {
        v.app_menu_show_shortcuts = !v.app_menu_show_shortcuts
    });
    let sc_t = u.c(m.t("menu.popover.shortcutsQuick"), 11.5, pal.accent);
    let sc_a = u.m(pick(show_sc, "▴", "▾"), 10.5);
    let sc_h = u.between().id("appmenu-toggle-shortcuts").cursor_pointer();
    let sc_h = sc_h.on_click(sc_cb).children([sc_t, sc_a]);
    let shield = u.m(m.t("menu.popover.tuiShield"), 10.5);
    let shield = shield.line_height(u.px(15.5));
    let sc_c = u.col(5.0).p(u.px(8.0)).rounded(u.px(8.0));
    let sc_c = sc_c.bg(rgb(pal.card_bg)).child(sc_h).child(shield);
    let sc_card = sc_c.children(sc_rows);
    let f_it = FOOTER_ITEMS.iter().enumerate().map(|(i, &(id, k))| {
        let cb = on_click_win(m.2, move |v, w, cx| run_footer(i, v, w, cx));
        pill_btn(id, m.t(k), s, false, pal).on_click(cb)
    });
    let footer = m.rw(5.0, f_it);
    let r_h = Some(m.t("menu.popover.clickToLaunch").into());
    let lh = section_hdr(m.t("menu.popover.launchAgents"), r_h, s, pal);
    let launch_s = u.col(6.0).children([lh, agents]).children(accs);
    let mh = (v.last_window_height - 120.0 * s).clamp(380.0, 760.0 * s);
    let bd = u.a(pal.border_subtle, 0.9);
    let card = m.pop("brand-app-menu-popover", (10.0, 348.0, 12.0), bd);
    let card = card.top(u.px(96.0)).max_h(px(mh)).overflow_y_scroll();
    let th_s = m.sec("menu.popover.colorTheme", themes);
    let ln_s = m.sec("menu.popover.interfaceLang", langs);
    let card = card.children([launch_s, th_s, ln_s, sc_card, footer]);
    m.scrim("app-menu-backdrop", card, |v| {
        v.show_app_menu_popover = false
    })
}
