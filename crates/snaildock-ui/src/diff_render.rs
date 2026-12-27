use std::{borrow::Cow, cell::RefCell, path::PathBuf, rc::Rc};

use gpui::{
    div, prelude::*, px, rgb, AnyElement, Context, Div, Hsla, IntoElement, SharedString, Stateful,
    Styled,
};
use similar::{ChangeTag, TextDiff};

use crate::theme::{hex_with_alpha as ha, ThemePalette};
use crate::ui_kit::{on_click, on_click_cx, pick, pill_btn as pbtn, Ui, UiExt};

pub trait DiffRenderHost: Sized + 'static {
    fn diff_ui_scale(&self) -> f32;
    fn diff_preview_font_scale(&self) -> f32;
    fn diff_font_family(&self) -> &str;
    fn diff_cache_slots(&self) -> &RefCell<DiffCacheSlots>;
    fn diff_selected_full_path(&self) -> Option<PathBuf>;
    fn set_diff_view_mode(&mut self, slot: DiffCacheSlot, mode: DiffViewMode);
    fn jump_to_diff_line(&mut self, full_path: PathBuf, line: usize, cx: &mut Context<Self>);
}

type OU = Option<usize>;
type OL = Option<DiffSideLine>;
type SL = Vec<DiffSideLine>;
type PDoc = Rc<ParsedDiffFile>;
type RIdx = Rc<Vec<(usize, usize)>>;

pub const MAX_RENDER_LINE_CHARS: usize = 4096;
const SKIP_PREAMBLE: [&str; 6] = [
    "diff --git",
    "index ",
    "--- ",
    "+++ ",
    "new file",
    "deleted file",
];

trait DExt: Styled + Sized {
    fn f1(self) -> Self {
        self.flex_1().min_w(px(0.0))
    }
}
impl<T: Styled + Sized> DExt for T {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffCacheSlot {
    Deck,
    Orchestration,
}
#[derive(Default)]
pub struct DiffCacheSlots([Option<DiffCache>; 2]);
impl DiffCacheSlots {
    fn slot_mut(&mut self, slot: DiffCacheSlot) -> &mut Option<DiffCache> {
        &mut self.0[slot as usize]
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffViewMode {
    Unified,
    #[default]
    Split,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
    Header,
    Meta,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntralineSpan {
    pub text: String,
    pub emphasized: bool,
    pub display_cols: usize,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffSideLine {
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub kind: DiffLineKind,
    pub text: String,
    pub spans: Vec<IntralineSpan>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffRowPair {
    pub left: Option<DiffSideLine>,
    pub right: Option<DiffSideLine>,
    pub is_hunk_header: bool,
    pub header_text: Option<String>,
    pub hunk_idx: usize,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    pub header: String,
    pub old_start: usize,
    pub new_start: usize,
    pub added: usize,
    pub removed: usize,
    pub rows: Vec<DiffRowPair>,
    pub unified_lines: Vec<DiffSideLine>,
}
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedDiffFile {
    pub hunks: Vec<DiffHunk>,
    pub total_added: usize,
    pub total_removed: usize,
}
pub(crate) struct DiffCache {
    source_rev: u64,
    parsed: PDoc,
    mode: DiffViewMode,
    font_size: f32,
    row_indices: RIdx,
    list_state: gpui::ListState,
}
impl DiffCache {
    fn new(source_rev: u64, parsed: PDoc, mode: DiffViewMode, font_size: f32) -> Self {
        let (u, mut idx) = (mode == DiffViewMode::Unified, Vec::new());
        for (i, h) in parsed.hunks.iter().enumerate() {
            idx.extend((0..pick(u, h.unified_lines.len(), h.rows.len())).map(|j| (i, j)));
        }
        let list_state = gpui::ListState::new(idx.len(), gpui::ListAlignment::Top, px(320.0));
        Self {
            source_rev,
            parsed,
            mode,
            font_size,
            row_indices: Rc::new(idx),
            list_state,
        }
    }
}

fn mk_span(text: String, emphasized: bool, display_cols: usize) -> IntralineSpan {
    IntralineSpan {
        text,
        emphasized,
        display_cols,
    }
}

fn mk_line(old_line: OU, new_line: OU, kind: DiffLineKind, t: &str, keep: bool) -> DiffSideLine {
    DiffSideLine {
        old_line,
        new_line,
        kind,
        text: if keep { t.into() } else { String::new() },
        spans: plain_span(t),
    }
}

fn mk_pair(left: OL, right: OL, header_text: Option<String>, hunk_idx: usize) -> DiffRowPair {
    DiffRowPair {
        left,
        right,
        is_hunk_header: header_text.is_some(),
        header_text,
        hunk_idx,
    }
}

fn mk_hunk(header: String, old_start: usize, new_start: usize) -> DiffHunk {
    DiffHunk {
        header,
        old_start,
        new_start,
        added: 0,
        removed: 0,
        rows: Vec::new(),
        unified_lines: Vec::new(),
    }
}

fn trunc_line(text: &str) -> Cow<'_, str> {
    if text.len() > MAX_RENDER_LINE_CHARS {
        if let Some((c, _)) = text.char_indices().nth(MAX_RENDER_LINE_CHARS) {
            return Cow::Owned(format!("{} … (line truncated)", &text[..c]));
        }
        Cow::Borrowed(text)
    } else {
        Cow::Borrowed(text)
    }
}

pub fn char_display_width(ch: char, col_so_far: usize) -> usize {
    match ch {
        '\t' => 4 - (col_so_far % 4),
        c if c.is_control() => 0,
        c => snaildock_terminal::char_display_width(c),
    }
}

pub fn str_display_width(s: &str, start_col: usize) -> usize {
    s.chars()
        .fold(start_col, |c, x| c + char_display_width(x, c))
        - start_col
}

fn plain_span(text: &str) -> Vec<IntralineSpan> {
    let cap = trunc_line(text);
    let w = str_display_width(&cap, 0);
    vec![mk_span(cap.into_owned(), false, w)]
}

fn push_span(out: &mut Vec<IntralineSpan>, col: &mut usize, text: &str, emph: bool) {
    if text.is_empty() {
        return;
    }
    let w = str_display_width(text, *col);
    *col += w;
    match out.last_mut().filter(|s| s.emphasized == emph) {
        Some(l) => {
            l.text.push_str(text);
            l.display_cols += w;
        }
        None => out.push(mk_span(text.into(), emph, w)),
    }
}
pub fn compute_intraline_spans(
    old_text: &str,
    new_text: &str,
) -> (Vec<IntralineSpan>, Vec<IntralineSpan>) {
    let lim = MAX_RENDER_LINE_CHARS;
    let over = |s: &str| s.len() > lim && s.chars().nth(lim).is_some();
    if over(old_text) || over(new_text) {
        return (plain_span(old_text), plain_span(new_text));
    }
    let (mut oo, mut no, mut oc, mut nc) = (Vec::new(), Vec::new(), 0, 0);
    for ch in TextDiff::from_chars(old_text, new_text).iter_all_changes() {
        let (t, v) = (ch.tag(), ch.value());
        if t != ChangeTag::Insert {
            push_span(&mut oo, &mut oc, v, t == ChangeTag::Delete);
        }
        if t != ChangeTag::Delete {
            push_span(&mut no, &mut nc, v, t == ChangeTag::Insert);
        }
    }
    for v in [&mut oo, &mut no] {
        if v.is_empty() {
            v.push(mk_span(String::new(), false, 0));
        }
    }
    (oo, no)
}
fn parse_hunk_starts(header: &str) -> (usize, usize) {
    let (mut os, mut ns) = (1, 1);
    for t in header.split_whitespace() {
        let s = t.get(1..).and_then(|s| s.split(',').next());
        let n = s.and_then(|n| n.parse().ok());
        match (t.as_bytes().first(), n) {
            (Some(b'-'), Some(v)) => os = v,
            (Some(b'+'), Some(v)) => ns = v,
            _ => {}
        }
    }
    (os, ns)
}
fn flush_runs(h: &mut DiffHunk, idx: usize, rem: &mut SL, add: &mut SL) {
    if rem.is_empty() && add.is_empty() {
        return;
    }
    for i in 0..rem.len().min(add.len()) {
        (rem[i].spans, add[i].spans) = compute_intraline_spans(&rem[i].text, &add[i].text);
    }
    for l in rem.iter_mut().chain(add.iter_mut()) {
        l.text.clear();
    }
    for i in 0..rem.len().max(add.len()) {
        let p = mk_pair(rem.get(i).cloned(), add.get(i).cloned(), None, idx);
        h.rows.push(p);
    }
    h.unified_lines.extend(rem.drain(..).chain(add.drain(..)));
}
pub fn parse_unified_diff(raw: &str) -> ParsedDiffFile {
    use DiffLineKind::*;
    let (mut parsed, mut cur, mut ol, mut nl) = (ParsedDiffFile::default(), None, 1, 1);
    let (mut rem, mut add) = (Vec::new(), Vec::new());
    let finish = |p: &mut ParsedDiffFile, mut h: DiffHunk, r: &mut SL, a: &mut SL| {
        flush_runs(&mut h, p.hunks.len(), r, a);
        (p.total_added, p.total_removed) = (p.total_added + h.added, p.total_removed + h.removed);
        p.hunks.push(h);
    };
    for line in raw.lines() {
        if line.starts_with("@@ ") {
            if let Some(prev) = cur.take() {
                finish(&mut parsed, prev, &mut rem, &mut add);
            }
            (ol, nl) = parse_hunk_starts(line);
            let (idx, hdr) = (parsed.hunks.len(), trunc_line(line).into_owned());
            let mut h = mk_hunk(hdr.clone(), ol, nl);
            h.rows.push(mk_pair(None, None, Some(hdr.clone()), idx));
            let mut ul = mk_line(None, None, Header, line, false);
            ul.text = hdr;
            h.unified_lines.push(ul);
            cur = Some(h);
            continue;
        }
        if cur.is_none() && SKIP_PREAMBLE.iter().any(|p| line.starts_with(p)) {
            continue;
        }
        let idx = parsed.hunks.len();
        let h = cur.get_or_insert_with(|| mk_hunk("@@ -1,0 +1,1 @@".into(), 1, 1));
        if let Some(b) = line.strip_prefix('-') {
            (h.removed, ol) = (h.removed + 1, ol + 1);
            rem.push(mk_line(Some(ol - 1), None, Removed, b, true));
        } else if let Some(b) = line.strip_prefix('+') {
            (h.added, nl) = (h.added + 1, nl + 1);
            add.push(mk_line(None, Some(nl - 1), Added, b, true));
        } else {
            flush_runs(h, idx, &mut rem, &mut add);
            let meta = line.starts_with("\\ No newline");
            let l = if meta {
                mk_line(None, None, Meta, line, false)
            } else {
                let b = line.strip_prefix(' ').unwrap_or(line);
                (ol, nl) = (ol + 1, nl + 1);
                mk_line(Some(ol - 1), Some(nl - 1), Context, b, false)
            };
            h.unified_lines.push(l.clone());
            let r = (!meta).then_some(l.clone());
            h.rows.push(mk_pair(Some(l), r, None, idx));
        }
    }
    if let Some(last) = cur.take() {
        finish(&mut parsed, last, &mut rem, &mut add);
    }
    parsed
}
fn kind_style(k: DiffLineKind, p: &ThemePalette) -> (Hsla, u32, u32, &'static str, Hsla) {
    use DiffLineKind::*;
    let (ea, d) = (ha(p.accent, 0.2), p.danger);
    match k {
        Header => (ha(p.accent, 0.13), p.accent, p.accent, "@@", ea),
        Added => (ha(p.ready, 0.11), p.ready, p.ready, "+", ha(p.ready, 0.34)),
        Removed => (ha(d, 0.11), d, d, "-", ha(d, 0.36)),
        Meta => (ha(p.card_bg, 0.5), p.text_muted, p.text_muted, " ", ea),
        Context => (ha(p.window_bg, 0.0), p.text_primary, p.text_muted, " ", ea),
    }
}
fn render_spans(spans: &[IntralineSpan], k: DiffLineKind, pal: &ThemePalette) -> Div {
    let (_, fg, _, _, em) = kind_style(k, pal);
    let it = spans.iter().map(|sp| {
        let s = sp.text.replace('\t', "    ");
        let t = pick(s.is_empty(), " ".into(), s);
        let b = div().rounded(px(2.5)).when(sp.emphasized, |d| d.bg(em));
        b.text_color(rgb(fg)).child(t)
    });
    div().row(0.0).flex_wrap().min_w(px(0.0)).children(it)
}
struct RowCtx<'a> {
    ui: Ui<'a>,
    font_size: f32,
    line_height: f32,
    font_family: String,
    prefix: &'static str,
    target_path: Option<PathBuf>,
}
impl RowCtx<'_> {
    fn id(&self, k: &str, i: usize) -> SharedString {
        format!("{}-diff-{k}-{i}", self.prefix).into()
    }

    fn ln(&self, w: f32, n: OU) -> Div {
        div()
            .w(self.ui.px(w))
            .text_right()
            .txt((self.font_size - 1.0).max(9.5), self.ui.pal.text_muted)
            .child(n.map_or_else(String::new, |v| v.to_string()))
    }

    fn sg(&self, w: f32, fg: u32, s: &'static str) -> Div {
        div().w(self.ui.px(w)).text_color(rgb(fg)).child(s)
    }

    fn lbox(&self, gap: f32, pad: f32, bg: Hsla) -> Div {
        div()
            .row(gap)
            .min_h(px(self.line_height))
            .px(px(pad))
            .bg(bg)
            .font_family(self.font_family.clone())
            .text_size(px(self.font_size))
    }

    fn jump<V: DiffRenderHost>(&self, el: Stateful<Div>, ln: OU, cx: &Context<V>) -> Stateful<Div> {
        el.when_some(
            self.target_path
                .as_ref()
                .and_then(|fp| ln.map(|l| (fp.clone(), l))),
            |d, (fp, ln)| {
                d.cursor_pointer().on_click(on_click_cx(cx, move |v, cx| {
                    v.jump_to_diff_line(fp.clone(), ln, cx);
                }))
            },
        )
    }

    fn unified<V: DiffRenderHost>(
        &self,
        id: usize,
        l: &DiffSideLine,
        cx: &Context<V>,
    ) -> AnyElement {
        let p = self.ui.pal;
        let (bg, _, sfg, sign, _) = kind_style(l.kind, p);
        let body = if l.kind == DiffLineKind::Header {
            div().txt_sb(self.font_size, p.accent).child(l.text.clone())
        } else {
            render_spans(&l.spans, l.kind, p)
        };
        let r = self.lbox(6.0, 8.0, bg).id(self.id("uni-row", id)).w_full();
        let r = self.jump(r, l.new_line.or(l.old_line), cx);
        let (l1, l2) = (self.ln(38.0, l.old_line), self.ln(38.0, l.new_line));
        let (sg, b) = (self.sg(16.0, sfg, sign), div().f1().child(body));
        r.children([l1, l2, sg, b]).into_any_element()
    }

    fn side_cell(&self, side: &OL, is_r: bool) -> Div {
        let p = self.ui.pal;
        let (bg, ln, sign, fg, body) = match side {
            Some(l) => {
                let (bg, _, sfg, sign, _) = kind_style(l.kind, p);
                let ln = pick(is_r, l.new_line.or(l.old_line), l.old_line.or(l.new_line));
                (bg, ln, sign, sfg, render_spans(&l.spans, l.kind, p))
            }
            None => (
                ha(p.card_bg, 0.32),
                None,
                " ",
                p.text_muted,
                div().child(" "),
            ),
        };
        let bd = ha(p.border_subtle, 0.65);
        let d = self.lbox(5.0, 6.0, bg).f1();
        let d = d.when(is_r, |d| d.border_l_1().border_color(bd));
        let (l1, sg) = (self.ln(36.0, ln), self.sg(12.0, fg, sign));
        d.children([l1, sg, div().f1().child(body)])
    }

    fn split<V: DiffRenderHost>(&self, id: usize, pr: &DiffRowPair, cx: &Context<V>) -> AnyElement {
        let p = self.ui.pal;
        if pr.is_hunk_header {
            let (bg, bd) = (ha(p.accent, 0.14), ha(p.border_subtle, 0.6));
            let d = div().id(self.id("split-hdr", id)).w_full().pad(10.0, 4.0);
            let d = d.bg(bg).border_y_1().border_color(bd);
            let d = d.font_family(self.font_family.clone());
            let d = d.txt_sb((self.font_size - 0.5).max(10.0), p.accent);
            let h = pr.header_text.clone().unwrap_or_default();
            return d.child(h).into_any_element();
        }
        let lln = pr.left.as_ref().and_then(|l| l.old_line);
        let ln = pr.right.as_ref().and_then(|l| l.new_line).or(lln);
        let r = div().id(self.id("split-row", id)).w_full().flex();
        let r = self.jump(r.flex_row().items_start(), ln, cx);
        let l = self.side_cell(&pr.left, false);
        let rg = self.side_cell(&pr.right, true);
        r.children([l, rg]).into_any_element()
    }
}
pub fn render_structured_diff<V: DiffRenderHost>(
    view: &V,
    slot: DiffCacheSlot,
    source_rev: u64,
    raw_diff: &str,
    mode: DiffViewMode,
    pal: &ThemePalette,
    cx: &mut Context<V>,
) -> impl IntoElement {
    let s = view.diff_ui_scale().max(0.75);
    let u = Ui::new(s, pal);
    let fs = (12.0 * view.diff_preview_font_scale() * s).clamp(10.0, 22.0);
    let lh = (fs * 1.52).round().max(17.0);
    let (parsed, indices, state) = {
        let mut slots = view.diff_cache_slots().borrow_mut();
        let cache = slots.slot_mut(slot);
        let cur = cache.as_ref().filter(|c| c.source_rev == source_rev);
        if !cur.is_some_and(|c| c.mode == mode && c.font_size == fs) {
            let p = cur.map_or_else(
                || Rc::new(parse_unified_diff(raw_diff)),
                |c| c.parsed.clone(),
            );
            *cache = Some(DiffCache::new(source_rev, p, mode, fs));
        }
        let c = cache.as_ref().unwrap();
        (
            c.parsed.clone(),
            c.row_indices.clone(),
            c.list_state.clone(),
        )
    };
    let dk = slot == DiffCacheSlot::Deck;
    let target = pick(dk, view.diff_selected_full_path(), None);
    let pfx = pick(dk, "deck", "orch");
    if parsed.hunks.is_empty() {
        let m = u.m("当前文件没有可展示的文本差异", 12.5);
        return u.center().flex_1().h_full().child(m);
    }
    let (pal_c, data) = (*pal, parsed.clone());
    let proc = cx.processor(move |view: &mut V, row_id: usize, _, cx| {
        let (h, i) = indices[row_id];
        let font = view.diff_font_family().to_string();
        let rc = RowCtx {
            ui: Ui::new(s, &pal_c),
            font_size: fs,
            line_height: lh,
            font_family: font,
            prefix: pfx,
            target_path: target.clone(),
        };
        match mode {
            DiffViewMode::Unified => rc.unified(row_id, &data.hunks[h].unified_lines[i], cx),
            DiffViewMode::Split => rc.split(row_id, &data.hunks[h].rows[i], cx),
        }
    });
    let body = gpui::list(state, proc).flex_1().w_full().min_h(px(0.0));
    let mbtn = |k: &str, txt: &'static str, t: DiffViewMode| {
        let on = on_click(cx, move |v: &mut V| v.set_diff_view_mode(slot, t));
        pbtn(format!("{pfx}-diff-mode-{k}"), txt, s, mode == t, pal).on_click(on)
    };
    let a = u.c(format!("+{}", parsed.total_added), 11.5, pal.ready);
    let r = u.c(format!("-{}", parsed.total_removed), 11.5, pal.danger);
    let hn = u.m(format!("{} 处变更块", parsed.hunks.len()), 11.5);
    let stats = div().row(10.0).children([a, r, hn]);
    let b1 = mbtn("unified", "统一", DiffViewMode::Unified);
    let b2 = mbtn("split", "双栏对照", DiffViewMode::Split);
    let (bg, bd) = (u.a(pal.card_bg, 0.72), u.a(pal.border_subtle, 0.7));
    let bar = u.between().w_full().pad(12.0, 6.0).bg(bg).border_b_1();
    let btns = div().row(4.0).child(b1).child(b2);
    let bar = bar.border_color(bd).children([stats, btns]);
    div().col(0.0).fill().h_full().child(bar).child(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_unified_diff_intraline_spans_cache_slots_and_long_line_guard() {
        let raw = "diff --git a/src/app.rs b/src/app.rs\nindex 111..222 100644\n--- a/src/app.rs\n+++ b/src/app.rs\n@@ -10,4 +10,5 @@ fn demo() {\n let a = 1;\n-let label = \"旧标题\";\n+let label = \"新标题\";\n+let extra = true;\n return label;\n";
        let p = parse_unified_diff(raw);
        assert_eq!((p.hunks.len(), p.total_removed, p.total_added), (1, 1, 2));
        let h = &p.hunks[0];
        let r0h = h.rows[0].is_hunk_header;
        let got = (h.old_start, h.new_start, h.rows.len(), r0h);
        assert_eq!(got, (10, 10, 5, true));
        let (r2, r3) = (&h.rows[2], &h.rows[3]);
        assert!(r2.left.is_some() && r2.right.is_some() && r3.left.is_none() && r3.right.is_some());
        let o = "\tlet msg = \"你好，旧世界🚀\";";
        let n = "\tlet msg = \"你好，新世界🚀\";";
        let (os, ns) = compute_intraline_spans(o, n);
        fn em(xs: &[IntralineSpan]) -> Vec<&str> {
            xs.iter()
                .filter_map(|s| s.emphasized.then_some(s.text.as_str()))
                .collect()
        }
        let got = (em(&os), em(&ns), os[0].display_cols, os[1].display_cols);
        assert_eq!(got, (vec!["旧"], vec!["新"], 21, 2));
        let mut sl = DiffCacheSlots::default();
        let mk = |r, s, m| Some(DiffCache::new(r, Rc::new(parse_unified_diff(s)), m, 12.0));
        let (dk, or) = (DiffCacheSlot::Deck, DiffCacheSlot::Orchestration);
        *sl.slot_mut(dk) = mk(101, "@@ -1 +1 @@\n-old\n+new\n", DiffViewMode::Split);
        *sl.slot_mut(or) = mk(202, "@@ -1 +1 @@\n-a\n+b\n", DiffViewMode::Unified);
        let rev = |sl: &mut DiffCacheSlots, k| sl.slot_mut(k).as_ref().unwrap().source_rev;
        assert_ne!(rev(&mut sl, dk), rev(&mut sl, or));
        let pad = "a".repeat(MAX_RENDER_LINE_CHARS + 500);
        let (os, ns) = compute_intraline_spans(&format!("{pad}OLD"), &format!("{pad}NEW"));
        assert!(os.len() == 1 && ns.len() == 1 && !os[0].emphasized);
        assert!(os[0].text.ends_with("(line truncated)"));
        let huge = "x".repeat(MAX_RENDER_LINE_CHARS + 800);
        let raw_h = format!("@@ -1,2 +1,2 @@ {huge}\n {huge}\n-{huge}\n+{huge}\n");
        let h0 = &parse_unified_diff(&raw_h).hunks[0];
        let ht = h0.rows[0].header_text.as_deref();
        assert!(h0.header.ends_with("(line truncated)"));
        assert!(ht.is_some_and(|s| s.ends_with("(line truncated)")));
        for row in h0.rows.iter().skip(1) {
            assert!(row.left.as_ref().is_none_or(|l| l.text.is_empty()));
            assert!(row.right.as_ref().is_none_or(|r| r.text.is_empty()));
        }
    }
}
