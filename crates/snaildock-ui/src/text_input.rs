use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::HashMap;
use std::ops::Range;
use std::time::{Duration, Instant};

use gpui::{
    canvas, div, prelude::*, px, rgb, Bounds, ClipboardItem, Context, Div, ElementInputHandler,
    EntityInputHandler, FocusHandle, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, Pixels, SharedString, Styled, UTF16Selection, Window,
};
use ropey::Rope;

use crate::diff_render::MAX_RENDER_LINE_CHARS;
use crate::theme::{hex_with_alpha as ha, ThemePalette};
use crate::ui_kit::{hstack, pick, UiExt};

type Buf = TextInputBuffer;
type Pos = (usize, usize);
type SMeta = (InputSurfaceId, f32, f32);
type SurfMeta = Option<SMeta>;
type SArgs<'a> = (SharedString, InputSurfaceId, &'a str, &'a str, f32);
type SCfg<'a> = (&'a Buf, [bool; 3], &'a ThemePalette);
const UNDO_COALESCE_WINDOW: Duration = Duration::from_millis(300);

trait TiExt: Styled + Sized {
    fn fs0(self) -> Self {
        self.flex_shrink_0()
    }
}
impl<T: Styled + Sized> TiExt for T {}

fn scan_word(iter: impl Iterator<Item = char>, skip_sep: bool) -> usize {
    let (mut n, mut p1) = (0, true);
    for ch in iter {
        let sep = ch.is_whitespace() || ch.is_ascii_punctuation();
        let m1 = pick(skip_sep, sep, !sep);
        if p1 && !m1 {
            p1 = false;
        } else if !p1 && m1 {
            break;
        }
        n += 1;
    }
    n
}

#[derive(Debug, Clone, Default)]
pub struct RopeText {
    rope: Rope,
    flat_cache: OnceCell<String>,
}
impl RopeText {
    pub fn from_string(s: String) -> Self {
        Self {
            rope: Rope::from_str(&s),
            flat_cache: OnceCell::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rope.len_bytes() == 0
    }

    pub fn byte_len(&self) -> usize {
        self.rope.len_bytes()
    }

    pub fn char_len(&self) -> usize {
        self.rope.len_chars()
    }

    pub fn line_count(&self) -> usize {
        self.rope.len_lines().max(1)
    }

    #[cfg(test)]
    pub(crate) fn chunk_count(&self) -> usize {
        self.rope.chunks().count()
    }

    pub fn as_str(&self) -> &str {
        self.rope.slice(..).as_str().unwrap_or_else(|| {
            self.flat_cache
                .get_or_init(|| self.rope.to_string())
                .as_str()
        })
    }

    pub fn char_to_byte(&self, i: usize) -> usize {
        self.rope.char_to_byte(i.min(self.rope.len_chars()))
    }

    pub fn slice_bytes(&self, sb: usize, eb: usize) -> String {
        let n = self.rope.len_bytes();
        let (s, e) = (sb.min(n), eb.min(n));
        if s >= e {
            String::new()
        } else {
            self.rope.byte_slice(s..e).to_string()
        }
    }

    pub fn line_col_of_char(&self, i: usize) -> Pos {
        let c = i.min(self.rope.len_chars());
        let l = self.rope.char_to_line(c);
        (l, c - self.rope.line_to_char(l))
    }

    pub fn prev_word_boundary(&self, from: usize) -> usize {
        let b = from.min(self.char_len());
        b - scan_word(self.rope.chars_at(b).reversed(), true)
    }

    pub fn next_word_boundary(&self, from: usize) -> usize {
        let b = from.min(self.char_len());
        b + scan_word(self.rope.chars_at(b), false)
    }

    pub fn line_text_and_start(&self, l: usize) -> (Cow<'_, str>, usize) {
        let (c, s, _) = self.line_prefix_and_start(l, usize::MAX);
        (c, s)
    }

    pub fn clear(&mut self) {
        self.rope = Rope::new();
        self.flat_cache.take();
    }
    pub fn replace_byte_range(&mut self, start_byte: usize, end_byte: usize, inserted: &str) {
        let len = self.rope.len_bytes();
        let s = start_byte.min(len);
        let e = end_byte.max(s).min(len);
        self.flat_cache.take();
        let (cs, ce) = (self.rope.byte_to_char(s), self.rope.byte_to_char(e));
        if cs < ce {
            self.rope.remove(cs..ce);
        }
        if !inserted.is_empty() {
            self.rope.insert(cs, inserted);
        }
    }
    pub fn line_prefix_and_start(&self, l: usize, max: usize) -> (Cow<'_, str>, usize, bool) {
        let idx = l.min(self.line_count().saturating_sub(1));
        let start = self.rope.line_to_char(idx);
        let mut s = self.rope.line(idx);
        let lc = s.len_chars();
        if lc > 0 && s.char(lc - 1) == '\n' {
            s = s.slice(..lc - 1);
        }
        let trunc = s.len_chars() > max;
        let sl = if trunc { s.slice(..max) } else { s };
        let b = sl.as_str();
        let cow = b.map_or_else(|| Cow::Owned(sl.to_string()), Cow::Borrowed);
        (cow, start, trunc)
    }
    pub fn count_case_insensitive_matches(&self, query: &str) -> usize {
        let q = query.to_lowercase();
        let ql = q.len();
        if ql == 0 || self.is_empty() {
            return 0;
        }
        let (mut total, mut carry, mut win) = (0usize, String::new(), String::new());
        for chunk in self.rope.chunks() {
            let low = chunk.to_lowercase();
            win.clear();
            win.reserve(carry.len() + low.len());
            win.push_str(&carry);
            win.push_str(&low);
            let mut pos = 0;
            while let Some(rel) = win[pos..].find(&q) {
                (total, pos) = (total + 1, pos + rel + ql);
            }
            carry.clear();
            let rem = &win[pos..];
            if !rem.is_empty() && ql > 1 {
                let mut st = rem.len().saturating_sub(ql - 1);
                while st < rem.len() && !rem.is_char_boundary(st) {
                    st += 1;
                }
                carry.push_str(&rem[st..]);
            }
        }
        total
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InputSurfaceId {
    Terminal,
    CommandPalette,
    GlobalPromptSearch,
    ModalPrimary,
    NewProjectParentDir,
    SettingsProxyUrl,
    SettingsProxyBypass,
    AccountLabel,
    AccountDir,
    AccountAlias,
    OnboardingWorkspaceDir,
    DashboardSearch,
    TerminalFind,
    DeckMarkdownFind,
    DeckMarkdownEditor,
    DeckGotoLine,
    OrchestrationReviewComment,
}
#[derive(Debug, Clone, Copy)]
pub struct TextInputDragState {
    pub surface: InputSurfaceId,
    pub font_size: f32,
    pub pad_x: f32,
    pub anchor_idx: usize,
}
#[derive(Debug, Clone)]
struct TextEdit {
    start_byte: usize,
    removed: String,
    inserted: String,
    cursor_before: usize,
    cursor_after: usize,
    at: Instant,
}
#[derive(Debug, Clone)]
pub struct TextInputBuffer {
    text: RopeText,
    pub cursor: usize,
    pub anchor: Option<usize>,
    pub multiline: bool,
    pub scroll_x: f32,
    pub max_bytes: Option<usize>,
    pub limit_exceeded: bool,
    undo_stack: Vec<TextEdit>,
    redo_stack: Vec<TextEdit>,
}
impl Default for TextInputBuffer {
    fn default() -> Self {
        Self::new_single_line("")
    }
}
impl TextInputBuffer {
    fn new_inner(initial: impl Into<String>, multiline: bool) -> Self {
        let text = RopeText::from_string(initial.into());
        let cursor = text.char_len();
        Self {
            text,
            cursor,
            anchor: None,
            multiline,
            scroll_x: 0.0,
            max_bytes: None,
            limit_exceeded: false,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }

    pub fn new_single_line(initial: impl Into<String>) -> Self {
        Self::new_inner(initial, false)
    }

    pub fn new_multiline(initial: impl Into<String>) -> Self {
        Self::new_inner(initial, true)
    }

    pub fn as_str(&self) -> &str {
        self.text.as_str()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn char_len(&self) -> usize {
        self.text.char_len()
    }

    pub fn line_count(&self) -> usize {
        self.text.line_count()
    }

    #[cfg(test)]
    pub(crate) fn rope_chunk_count(&self) -> usize {
        self.text.chunk_count()
    }

    #[cfg(test)]
    pub(crate) fn undo_stack_len(&self) -> usize {
        self.undo_stack.len()
    }

    pub fn count_case_insensitive_matches(&self, q: &str) -> usize {
        self.text.count_case_insensitive_matches(q)
    }

    pub fn cursor_line_col(&self) -> Pos {
        self.text.line_col_of_char(self.cursor)
    }

    fn c2b(&self, idx: usize) -> usize {
        self.text.char_to_byte(idx)
    }

    pub fn selected_range(&self) -> Option<Pos> {
        let a = self.anchor?;
        (a != self.cursor).then(|| (a.min(self.cursor), a.max(self.cursor)))
    }

    pub fn selected_text(&self) -> Option<String> {
        let (lo, hi) = self.selected_range()?;
        Some(self.text.slice_bytes(self.c2b(lo), self.c2b(hi)))
    }

    fn current_line_bounds(&self) -> Pos {
        let (l, s) = self.text.line_text_and_start(self.cursor_line_col().0);
        (s, s + l.chars().count())
    }

    pub fn set_max_bytes(&mut self, max_bytes: Option<usize>) {
        self.max_bytes = max_bytes;
    }

    pub fn take_limit_exceeded(&mut self) -> bool {
        std::mem::take(&mut self.limit_exceeded)
    }

    pub fn clear(&mut self) {
        self.set_text("");
    }

    pub fn set_text(&mut self, s: impl Into<String>) {
        self.text = RopeText::from_string(s.into());
        (self.cursor, self.anchor, self.scroll_x, self.limit_exceeded) =
            (self.text.char_len(), None, 0.0, false);
        self.undo_stack.clear();
        self.redo_stack.clear();
    }

    pub fn undo(&mut self) -> bool {
        self.apply_history(true)
    }

    pub fn redo(&mut self) -> bool {
        self.apply_history(false)
    }

    pub fn backspace(&mut self) -> bool {
        self.del_or(|s| s.cursor > 0 && s.del_range(s.cursor - 1, s.cursor))
    }

    pub fn delete_forward(&mut self) -> bool {
        self.del_or(|s| s.cursor < s.char_len() && s.del_range(s.cursor, s.cursor + 1))
    }

    pub fn delete_word_backward(&mut self) -> bool {
        self.del_or(|s| {
            let t = s.text.prev_word_boundary(s.cursor);
            s.del_range(t, s.cursor)
        })
    }

    pub fn delete_to_line_start(&mut self) -> bool {
        self.del_or(|s| {
            let ls = s.current_line_bounds().0;
            if s.cursor <= ls {
                s.backspace()
            } else {
                s.del_range(ls, s.cursor)
            }
        })
    }

    pub fn delete_to_line_end(&mut self) -> bool {
        let le = self.current_line_bounds().1;
        if self.cursor >= le {
            self.delete_forward()
        } else {
            self.del_range(self.cursor, le)
        }
    }

    pub fn move_left(&mut self, s: bool) {
        self.move_horiz(false, s);
    }

    pub fn move_right(&mut self, s: bool) {
        self.move_horiz(true, s);
    }

    pub fn move_word_left(&mut self, s: bool) {
        self.update_cursor(self.text.prev_word_boundary(self.cursor), s);
    }

    pub fn move_word_right(&mut self, s: bool) {
        self.update_cursor(self.text.next_word_boundary(self.cursor), s);
    }

    pub fn move_line_start(&mut self, s: bool) {
        self.update_cursor(self.current_line_bounds().0, s);
    }

    pub fn move_line_end(&mut self, s: bool) {
        self.update_cursor(self.current_line_bounds().1, s);
    }

    pub fn move_up(&mut self, s: bool) {
        self.move_vert(false, s);
    }

    pub fn move_down(&mut self, s: bool) {
        self.move_vert(true, s);
    }

    pub fn select_all(&mut self) {
        let n = self.char_len();
        if n > 0 {
            (self.anchor, self.cursor, self.scroll_x) = (Some(0), n, 0.0);
        }
    }

    pub fn set_selection_and_cursor(&mut self, a: usize, c: usize) {
        let n = self.char_len();
        let (a, c) = (a.min(n), c.min(n));
        (self.cursor, self.anchor) = (c, (a != c).then_some(a));
    }

    pub fn select_line(&mut self, l: usize) {
        self.set_cursor_line_col(l, 0, false);
        let (a, b) = self.current_line_bounds();
        self.set_selection_and_cursor(a, b);
    }

    pub fn set_cursor_line_col(&mut self, l: usize, col: usize, sel: bool) {
        let i = l.min(self.line_count().saturating_sub(1));
        let (s, st) = self.text.line_text_and_start(i);
        self.update_cursor(st + col.min(s.chars().count()), sel);
    }

    fn del_or(&mut self, f: impl FnOnce(&mut Self) -> bool) -> bool {
        if self.selected_range().is_some() {
            self.delete_selection()
        } else {
            f(self)
        }
    }

    fn del_range(&mut self, lo: usize, hi: usize) -> bool {
        if lo >= hi {
            return false;
        }
        self.edit(self.c2b(lo), self.c2b(hi), "", lo);
        (self.cursor, self.anchor) = (lo, None);
        true
    }

    fn delete_selection(&mut self) -> bool {
        match self.selected_range() {
            Some((lo, hi)) => self.del_range(lo, hi),
            None => {
                self.anchor = None;
                false
            }
        }
    }

    fn update_cursor(&mut self, next: usize, sel: bool) {
        let cl = next.min(self.char_len());
        if sel {
            self.anchor.get_or_insert(self.cursor);
            self.cursor = cl;
            if self.anchor == Some(cl) {
                self.anchor = None;
            }
        } else {
            (self.cursor, self.anchor) = (cl, None);
        }
    }

    fn move_horiz(&mut self, r: bool, sel: bool) {
        if !sel {
            if let Some((lo, hi)) = self.selected_range() {
                let p = pick(r, hi, lo);
                return self.set_selection_and_cursor(p, p);
            }
        }
        self.update_cursor(pick(r, self.cursor + 1, self.cursor.saturating_sub(1)), sel);
    }

    fn edit(&mut self, start: usize, end: usize, ins: &str, after: usize) {
        let (now, before) = (Instant::now(), self.cursor);
        let removed = self.text.slice_bytes(start, end);
        self.text.replace_byte_range(start, end, ins);
        self.redo_stack.clear();
        let ok_i = removed.is_empty() && !ins.is_empty() && !ins.contains('\n') && ins.len() <= 64;
        let can_m = |p: &mut TextEdit| {
            let a = p.removed.is_empty()
                && !p.inserted.contains('\n')
                && p.start_byte + p.inserted.len() == start;
            let b = p.inserted.len() + ins.len() <= 256
                && now.duration_since(p.at) <= UNDO_COALESCE_WINDOW;
            if a && b {
                p.inserted.push_str(ins);
                (p.cursor_after, p.at) = (after, now);
            }
            a && b
        };
        if !(ok_i && self.undo_stack.last_mut().is_some_and(can_m)) {
            let e = TextEdit {
                start_byte: start,
                removed,
                inserted: ins.into(),
                cursor_before: before,
                cursor_after: after,
                at: now,
            };
            self.undo_stack.push(e);
            let mut bytes = 0;
            let it = self.undo_stack.iter().rev().take(120);
            let keep = it.take_while(|e| {
                bytes += e.removed.len() + e.inserted.len();
                bytes <= 8 * 1024 * 1024
            });
            let drop_n = self.undo_stack.len() - keep.count();
            self.undo_stack.drain(..drop_n);
        }
    }

    fn apply_history(&mut self, undo: bool) -> bool {
        let (src, dst) = if undo {
            (&mut self.undo_stack, &mut self.redo_stack)
        } else {
            (&mut self.redo_stack, &mut self.undo_stack)
        };
        let Some(e) = src.pop() else { return false };
        let ua = (e.inserted.len(), e.removed.as_str(), e.cursor_before);
        let ra = (e.removed.len(), e.inserted.as_str(), e.cursor_after);
        let (rm, ins, next) = pick(undo, ua, ra);
        self.text
            .replace_byte_range(e.start_byte, e.start_byte + rm, ins);
        (self.cursor, self.anchor) = (next.min(self.text.char_len()), None);
        dst.push(e);
        true
    }

    pub fn line_col_from_pixel_x(&self, l: usize, rx: f32, fs: f32, cw: f32) -> usize {
        let (line_str, _, _) = self.text.line_prefix_and_start(l, MAX_RENDER_LINE_CHARS);
        let (mut acc, mut col) = (0.0f32, 0usize);
        for ch in line_str.chars() {
            let w = pick((ch as u32) > 0x2E80, fs * 1.02, cw);
            if rx < acc + w * 0.55 {
                return col;
            }
            (acc, col) = (acc + w, col + 1);
        }
        col
    }

    pub fn select_word_at_line_col(&mut self, target_line: usize, target_col: usize) {
        self.set_cursor_line_col(target_line, target_col, false);
        let total = self.char_len();
        if total == 0 {
            return;
        }
        let lo = self.cursor.saturating_sub(512);
        let hi = (self.cursor + 512).min(total);
        let slice = self.text.slice_bytes(self.c2b(lo), self.c2b(hi));
        let cs: Vec<char> = slice.chars().collect();
        if cs.is_empty() {
            return;
        }
        let pv = (self.cursor - lo).min(cs.len() - 1);
        let cls_of = |c: char| match c {
            '\n' => 0u8,
            c if c.is_whitespace() => 1,
            c if c.is_ascii_alphanumeric() || c == '_' || c == '-' => 2,
            c if (c as u32) >= 0x2E80 => 3,
            _ => 4,
        };
        let cls = cls_of(cs[pv]);
        if cls == 0 {
            return;
        }
        let (mut s, mut e) = (pv, pv + 1);
        while s > 0 && cls_of(cs[s - 1]) == cls {
            s -= 1;
        }
        while e < cs.len() && cls_of(cs[e]) == cls {
            e += 1;
        }
        self.set_selection_and_cursor(lo + s, lo + e);
    }
    pub fn sync_single_line_scroll(&mut self, fs: f32, aw: f32, win: &Window) {
        let all = self.selected_range() == Some((0, self.char_len()));
        if self.multiline || aw <= 24.0 || self.text.is_empty() || all {
            self.scroll_x = 0.0;
            return;
        }
        let t = self.as_str();
        let cx = single_line_x_for_char_idx(t, self.cursor, fs, win);
        let tw = single_line_x_for_char_idx(t, self.char_len(), fs, win);
        if cx < self.scroll_x + 6.0 {
            self.scroll_x = (cx - 6.0).max(0.0);
        } else if cx > self.scroll_x + aw - 10.0 {
            self.scroll_x = cx - (aw - 10.0);
        }
        self.scroll_x = self.scroll_x.clamp(0.0, (tw - aw + 10.0).max(0.0));
    }
    pub fn insert_str(&mut self, raw: &str) -> bool {
        self.limit_exceeded = false;
        let clean: String = if self.multiline {
            raw.replace("\r\n", "\n").replace('\r', "\n")
        } else {
            raw.chars().filter(|&c| c != '\r' && c != '\n').collect()
        };
        if clean.is_empty() && self.selected_range().is_none() {
            return false;
        }
        let (lo, hi) = self.selected_range().unwrap_or((self.cursor, self.cursor));
        let (b0, b1) = (self.c2b(lo), self.c2b(hi));
        let next_b = self.text.byte_len().saturating_sub(b1 - b0) + clean.len();
        if self.max_bytes.is_some_and(|lim| next_b > lim) {
            self.limit_exceeded = true;
            return false;
        }
        let next = lo + clean.chars().count();
        self.edit(b0, b1, &clean, next);
        (self.anchor, self.cursor) = (None, next);
        true
    }
    fn move_vert(&mut self, down: bool, sel: bool) {
        let (l, c) = self.cursor_line_col();
        if !self.multiline {
            let (a, b) = self.current_line_bounds();
            self.update_cursor(pick(down, b, a), sel);
        } else if !down && l == 0 || down && l + 1 >= self.line_count() {
            self.update_cursor(pick(down, self.char_len(), 0), sel);
        } else {
            self.set_cursor_line_col(pick(down, l + 1, l - 1), c, sel);
        }
    }
    pub fn handle_key_down<V: 'static>(
        &mut self,
        ev: &KeyDownEvent,
        cx: &mut Context<V>,
    ) -> (bool, bool) {
        let k = ev.keystroke.key.to_ascii_lowercase();
        let m = &ev.keystroke.modifiers;
        let (sh, cmd, alt, ctrl, ml) = (m.shift, m.platform, m.alt, m.control, self.multiline);
        let mut ch = false;
        match (cmd, ctrl && !alt, k.as_str()) {
            (true, _, "a") => self.select_all(),
            (true, _, "c") => {
                let all = (!ml && !self.text.is_empty()).then(|| self.as_str().into());
                if let Some(s) = self.selected_text().or(all) {
                    cx.write_to_clipboard(ClipboardItem::new_string(s));
                }
            }
            (true, _, "x") => {
                if let Some(s) = self.selected_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(s));
                    ch = self.delete_selection();
                }
            }
            (true, _, "z") => ch = self.apply_history(!sh),
            (true, _, "left") | (false, true, "a") | (false, _, "home") => self.move_line_start(sh),
            (true, _, "right") | (false, true, "e") | (false, _, "end") => self.move_line_end(sh),
            (true, _, "up") if ml => self.update_cursor(0, sh),
            (true, _, "down") if ml => self.update_cursor(self.char_len(), sh),
            (true, _, "backspace") | (false, true, "u") => ch = self.delete_to_line_start(),
            (false, true, "k") => ch = self.delete_to_line_end(),
            (false, true, "w") => ch = self.delete_word_backward(),
            (false, true, "d") | (false, _, "delete") => ch = self.delete_forward(),
            (false, true, "b") => self.move_left(sh),
            (false, true, "f") => self.move_right(sh),
            (false, _, "left") if alt => self.move_word_left(sh),
            (false, _, "left") => self.move_left(sh),
            (false, _, "right") if alt => self.move_word_right(sh),
            (false, _, "right") => self.move_right(sh),
            (false, _, "up") if ml => self.move_up(sh),
            (false, _, "down") if ml => self.move_down(sh),
            (false, _, "backspace") if alt => ch = self.delete_word_backward(),
            (false, _, "backspace") => ch = self.backspace(),
            (false, _, "enter") if ml => ch = self.insert_str("\n"),
            (false, _, "tab") if ml => ch = self.insert_str("  "),
            _ => return (false, false),
        }
        (true, ch)
    }
}

fn shape_single_line(text: &str, fs: f32, win: &Window) -> gpui::ShapedLine {
    let run = win.text_style().to_run(text.len());
    win.text_system()
        .shape_line(SharedString::from(text.to_string()), px(fs), &[run], None)
}

pub fn hit_test_single_line_char_idx(text: &str, fs: f32, rel_x: f32, win: &Window) -> usize {
    if text.is_empty() || rel_x <= 0.0 {
        return 0;
    }
    let mut b = shape_single_line(text, fs, win)
        .closest_index_for_x(px(rel_x))
        .min(text.len());
    while b > 0 && !text.is_char_boundary(b) {
        b -= 1;
    }
    text[..b].chars().count()
}

pub fn single_line_x_for_char_idx(text: &str, idx: usize, fs: f32, win: &Window) -> f32 {
    if text.is_empty() || idx == 0 {
        return 0.0;
    }
    let b = text.char_indices().nth(idx).map_or(text.len(), |(b, _)| b);
    f32::from(shape_single_line(text, fs, win).x_for_index(b))
}

pub trait SingleLineInputHost: EntityInputHandler + Sized + 'static {
    fn input_focus_handle(&self) -> FocusHandle;
    fn focus_input_surface(&mut self, surface: InputSurfaceId);
    fn active_input_bounds_mut(&mut self) -> &mut Bounds<Pixels>;
    fn input_bounds_map_mut(&mut self) -> &mut HashMap<InputSurfaceId, (Bounds<Pixels>, f32, f32)>;
    fn dragging_text_input(&self) -> Option<TextInputDragState>;
    fn set_dragging_text_input(&mut self, drag: Option<TextInputDragState>);
    fn reset_cursor_blink(&mut self);
    fn input_buffer_mut(&mut self, surface: InputSurfaceId) -> Option<&mut TextInputBuffer>;

    fn sync_surface_single_line_scroll(&mut self, surface: InputSurfaceId, window: &Window) {
        let Some((b, fs, px_)) = self.input_bounds_map_mut().get(&surface).copied() else {
            return;
        };
        let w = (f32::from(b.size.width) - px_ * 2.0).max(24.0);
        if let Some(buf) = self.input_buffer_mut(surface) {
            buf.sync_single_line_scroll(fs, w, window);
        }
    }

    fn extend_text_input_drag_selection(&mut self, mouse_x: Pixels, window: &Window) {
        let Some(d) = self.dragging_text_input() else {
            return;
        };
        let fallback = *self.active_input_bounds_mut();
        let bnd = self
            .input_bounds_map_mut()
            .get(&d.surface)
            .map_or(fallback, |x| x.0);
        let ox = f32::from(bnd.origin.x);
        let bw = f32::from(bnd.size.width);
        let w = (bw - d.pad_x * 2.0).max(24.0);
        if let Some(buf) = self.input_buffer_mut(d.surface) {
            let rx = (f32::from(mouse_x) - ox - d.pad_x + buf.scroll_x).max(0.0);
            let idx = hit_test_single_line_char_idx(buf.as_str(), d.font_size, rx, window);
            buf.set_selection_and_cursor(d.anchor_idx, idx);
            buf.sync_single_line_scroll(d.font_size, w, window);
        }
    }
}

pub(crate) fn clamp_utf16_range(r: Range<usize>, len: usize) -> Range<usize> {
    let s = r.start.min(len);
    s..r.end.min(len).max(s)
}

pub(crate) fn ime_text_for_range(
    marked: &str,
    range: Range<usize>,
    adj: &mut Option<Range<usize>>,
) -> Option<String> {
    let u16s: Vec<u16> = marked.encode_utf16().collect();
    let r = clamp_utf16_range(range, u16s.len());
    *adj = Some(r.clone());
    String::from_utf16(&u16s[r]).ok()
}

pub(crate) fn ime_selected_text_range(
    marked: &str,
    sel: Option<&Range<usize>>,
) -> Option<UTF16Selection> {
    let len = marked.encode_utf16().count();
    let range = sel.map_or(len..len, |r| clamp_utf16_range(r.clone(), len));
    Some(UTF16Selection {
        range,
        reversed: false,
    })
}

pub(crate) fn ime_marked_text_range(marked: &str) -> Option<Range<usize>> {
    (!marked.is_empty()).then(|| 0..marked.encode_utf16().count())
}

fn focus_surf<V: SingleLineInputHost>(v: &mut V, win: &mut Window, sf: InputSurfaceId) {
    let fh = v.input_focus_handle();
    win.focus(&fh);
    v.focus_input_surface(sf);
}

fn ime_overlay<V: SingleLineInputHost>(
    surf: SurfMeta,
    active: bool,
    cx: &Context<V>,
) -> impl IntoElement {
    let (eb, ei) = (cx.entity().clone(), cx.entity().clone());
    canvas(
        move |b: Bounds<Pixels>, _, cx| {
            eb.update(cx, |this, _| {
                if let Some((sf, fs, px_)) = surf {
                    this.input_bounds_map_mut().insert(sf, (b, fs, px_));
                }
                if active {
                    *this.active_input_bounds_mut() = b;
                }
            });
            b
        },
        move |b, _, win, cx| {
            if active {
                let f = ei.read(cx).input_focus_handle();
                win.handle_input(&f, ElementInputHandler::new(b, ei.clone()), cx);
            }
        },
    )
    .absolute()
    .inset_0()
}
fn on_single_down<V: SingleLineInputHost>(
    this: &mut V,
    ev: &MouseDownEvent,
    win: &mut Window,
    (surf, fs, pad_x): SMeta,
) {
    focus_surf(this, win, surf);
    this.reset_cursor_blink();
    let fallback = *this.active_input_bounds_mut();
    let bnd = this
        .input_bounds_map_mut()
        .get(&surf)
        .map_or(fallback, |x| x.0);
    let aw = (f32::from(bnd.size.width) - pad_x * 2.0).max(24.0);
    if ev.click_count >= 2 {
        if let Some(b) = this.input_buffer_mut(surf) {
            b.select_all();
        }
        this.set_dragging_text_input(None);
    } else if let Some(b) = this.input_buffer_mut(surf) {
        let rx = (f32::from(ev.position.x) - f32::from(bnd.origin.x) - pad_x + b.scroll_x).max(0.0);
        let tgt = hit_test_single_line_char_idx(b.as_str(), fs, rx, win);
        let anc = pick(ev.modifiers.shift, b.anchor.unwrap_or(b.cursor), tgt);
        b.set_selection_and_cursor(anc, tgt);
        b.sync_single_line_scroll(fs, aw, win);
        let ds = TextInputDragState {
            surface: surf,
            font_size: fs,
            pad_x,
            anchor_idx: anc,
        };
        this.set_dragging_text_input(Some(ds));
    }
}
struct RowStyle<'a> {
    caret_w: f32,
    font_size: f32,
    blink_on: bool,
    single_line: bool,
    pal: &'a ThemePalette,
}
impl RowStyle<'_> {
    fn caret(&self) -> Div {
        div()
            .wh(self.caret_w, self.font_size + 3.0)
            .fs0()
            .when(self.blink_on, |d| d.bg(rgb(self.pal.accent)))
    }

    fn seg(&self, s: String) -> Div {
        div().when(self.single_line, |d| d.fs0()).child(s)
    }

    fn opt_c(&self, on: bool) -> Option<Div> {
        on.then(|| self.caret())
    }

    fn opt_s(&self, s: String) -> Option<Div> {
        (!s.is_empty()).then(|| self.seg(s))
    }

    fn sel(&self, base: Div, [b, m, a]: [String; 3], cs: [bool; 3]) -> Div {
        let sd = div().when(self.single_line, |d| d.fs0().rounded(px(2.0)));
        let sd = sd
            .bg(ha(self.pal.accent, pick(self.single_line, 0.38, 0.36)))
            .child(m);
        let r = base.children(self.opt_s(b)).children(self.opt_c(cs[0]));
        let r = r.child(sd).children(self.opt_c(cs[1]));
        r.children(self.opt_s(a)).children(self.opt_c(cs[2]))
    }

    fn cur(&self, base: Div, [b, a]: [String; 2], ext: [Option<String>; 2], act: bool) -> Div {
        let (p, [past, pre]) = (self.pal, ext);
        let pe = pre.map(|s| {
            let d = div().border_b_1().border_color(rgb(p.term_cursor));
            let d = if self.single_line {
                d.fs0()
            } else {
                d.text_color(rgb(p.text_primary))
            };
            d.child(s)
        });
        let r = base.children(self.opt_s(b)).children(past).children(pe);
        r.children(self.opt_c(act)).children(self.opt_s(a))
    }
}
macro_rules! def_single_input {
    ($name:ident, $bare:expr) => {
        #[allow(clippy::too_many_arguments)]
        pub fn $name<V: SingleLineInputHost>(
            id: impl Into<SharedString>,
            sf: InputSurfaceId,
            buf: &TextInputBuffer,
            ph: &str,
            act: bool,
            blk: bool,
            ime: &str,
            fs: f32,
            pal: &ThemePalette,
            cx: &mut Context<V>,
        ) -> impl IntoElement {
            s_inp(
                (id.into(), sf, ph, ime, fs),
                (buf, [act, blk, $bare], pal),
                cx,
            )
        }
    };
}
def_single_input!(render_single_line_input, false);
def_single_input!(render_single_line_input_bare, true);
fn s_inp<V: SingleLineInputHost>(
    a: SArgs<'_>,
    c: SCfg<'_>,
    cx: &mut Context<V>,
) -> impl IntoElement {
    let ((id, surf, ph, ime, fs), (buf, [act, blk, bare], p)) = (a, c);
    let cs: Vec<char> = buf.as_str().chars().collect();
    let cur = buf.cursor.min(cs.len());
    let pre = (act && !ime.is_empty()).then(|| ime.to_string());
    let rs = RowStyle {
        caret_w: 1.5,
        font_size: fs,
        blink_on: blk,
        single_line: true,
        pal: p,
    };
    let base = || {
        let d = hstack(0.0).fs0().txt(fs, p.text_primary);
        d.when(buf.scroll_x > 0.5, |d| d.ml(px(-buf.scroll_x)))
    };
    let row = if cs.is_empty() && pre.is_none() {
        let pd = div().fs0().txt(fs, p.text_muted).child(ph.to_string());
        hstack(0.0).fs0().children(rs.opt_c(act)).child(pd)
    } else if let Some((lo, hi)) = buf.selected_range() {
        let sl = |r: Range<usize>| cs[r].iter().collect();
        let segs = [sl(0..lo), sl(lo..hi), sl(hi..cs.len())];
        rs.sel(base(), segs, [act && cur == lo, act && cur == hi, false])
    } else {
        let (b, a) = (cs[..cur].iter().collect(), cs[cur..].iter().collect());
        rs.cur(base(), [b, a], [None, pre], act)
    };
    let pad_x = pick(bare, 0.0, 10.0);
    let bd = pick(act, rgb(p.accent).into(), ha(p.border_subtle, 0.85));
    let bg = rgb(p.window_bg).into();
    let on_d = cx.listener(move |this, ev: &MouseDownEvent, win, cx| {
        cx.stop_propagation();
        on_single_down(this, ev, win, (surf, fs, pad_x));
        cx.notify();
    });
    let on_m = cx.listener(move |this: &mut V, ev: &MouseMoveEvent, win, cx| {
        if this
            .dragging_text_input()
            .is_some_and(|d| d.surface == surf)
        {
            if ev.dragging() {
                this.extend_text_input_drag_selection(ev.position.x, win);
                cx.notify();
            } else {
                this.set_dragging_text_input(None);
            }
        }
    });
    let r = div().id(id).relative().w_full();
    let r = r.when(bare, |d| d.py(px(2.0)));
    let r = r.when(!bare, |d| d.pad(10.0, 6.0).surface_a(bg, bd, 7.0));
    let r = r.row(0.0).overflow_hidden().whitespace_nowrap();
    let r = r.cursor_text().on_mouse_down(MouseButton::Left, on_d);
    let ov = ime_overlay(Some((surf, fs, pad_x)), act, cx);
    r.on_mouse_move(on_m).child(ov).child(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_text_input_cursor_selection_and_cjk_editing() {
        let mut buf = TextInputBuffer::new_multiline("# 标题\n第二行内容\n第三行");
        buf.set_cursor_line_col(1, 2, false);
        assert_eq!(buf.cursor_line_col(), (1, 2));
        buf.insert_str("插入");
        let exp = "# 标题\n第二插入行内容\n第三行";
        assert!(buf.as_str() == exp && buf.cursor_line_col() == (1, 4));
        buf.backspace();
        assert_eq!(buf.as_str(), "# 标题\n第二插行内容\n第三行");
        assert!(buf.undo() && buf.as_str() == exp);
        let title = "[阶段接棒 来自「[阶段接棒 · ] 你正在接手来自会话「[";
        let mut s = TextInputBuffer::new_single_line(title);
        for (a, c, exp) in [(1, 5, Some("阶段接棒")), (1, 0, Some("[")), (1, 1, None)] {
            s.set_selection_and_cursor(a, c);
            assert_eq!(s.selected_text().as_deref(), exp);
        }
        assert_eq!(s.selected_range(), None);
        s.scroll_x = 120.0;
        s.select_all();
        assert!(s.selected_text().as_deref() == Some(title) && s.scroll_x == 0.0);
        let mut md = TextInputBuffer::new_multiline("hello_world 你好世界\nsecond line");
        for (l, c, exp) in [(0, 3, "hello_world"), (0, 13, "你好世界")] {
            md.select_word_at_line_col(l, c);
            assert_eq!(md.selected_text().as_deref(), Some(exp));
        }
        md.select_line(1);
        assert_eq!(md.selected_text().as_deref(), Some("second line"));
    }
    #[test]
    fn test_rope_multi_chunk_undo_coalescing_prefix_and_streaming_find() {
        let mk = |i| format!("Line {i:03}: 中文段落测试 content_word_{i} end\n");
        let doc: String = (0..400).map(mk).collect();
        let mut buf = TextInputBuffer::new_multiline(doc.clone());
        assert!(buf.rope_chunk_count() > 4 && buf.line_count() == 401 && buf.as_str() == doc);
        buf.set_cursor_line_col(200, 10, false);
        for c in ["a", "b", "c"] {
            buf.insert_str(c);
        }
        assert!(buf.undo_stack_len() == 1 && buf.cursor_line_col() == (200, 13));
        buf.insert_str("\n");
        assert!(buf.undo_stack_len() == 2 && buf.line_count() == 402);
        assert!(buf.undo() && buf.line_count() == 401);
        assert!(buf.undo() && buf.as_str() == doc && buf.cursor_line_col() == (200, 10));
        assert!(buf.redo() && buf.cursor_line_col() == (200, 13));
        let htxt = format!("{}{}", "a".repeat(5000), "b".repeat(5000));
        let huge = TextInputBuffer::new_multiline(htxt);
        let (pref, start_char, trunc) = huge.text.line_prefix_and_start(0, 4096);
        assert!(huge.rope_chunk_count() >= 2 && start_char == 0 && trunc && pref.len() == 4096);
        let (xs, ys) = ("x".repeat(4094), "y".repeat(4094));
        let fb = TextInputBuffer::new_multiline(format!("{xs}ABaBa 中文测试 {ys}中文测试"));
        let a = fb.count_case_insensitive_matches("aba");
        let b = fb.count_case_insensitive_matches("中文测试");
        assert_eq!((a, b), (1, 2));
        let mut u = TextInputBuffer::new_multiline("0123456789xyz");
        u.cursor = 0;
        u.insert_str("a");
        assert!(u.undo() && u.cursor == 0);
        u.cursor = 10;
        assert!(u.redo() && u.cursor == 1);
        u.insert_str("b");
        assert!(u.undo() && u.as_str() == "0123456789xyz" && u.cursor == 0);
    }
}
