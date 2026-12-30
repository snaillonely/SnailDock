use std::os::unix::io::RawFd;
use std::path::PathBuf;

use crate::grid::ScreenGrid;
use crate::mux_protocol::{GridRow, ParseStateSnapshot as ParseState};
use crate::types::{
    char_display_width, percent_decode, xterm_256_to_color, PromptMark, TermCell, TermColor,
    CELL_FLAG_BOLD, CELL_FLAG_DIM, CELL_FLAG_INVERSE, CELL_FLAG_ITALIC, CELL_FLAG_UNDERLINE,
};

impl ScreenGrid {
    fwd! { mut
        pub(crate) fn feed_bytes_no_io(&mut self, bytes: &[u8], reply_enabled: bool) => self.feed_bytes_inner(bytes, reply_enabled);
        pub(crate) fn feed_bytes_collect_replies(&mut self, bytes: &[u8]) -> Vec<u8> => { self.feed_bytes_inner(bytes, true); self.take_pending_replies() };
        pub(crate) fn feed_bytes(&mut self, bytes: &[u8], mfd: RawFd) => {
            self.feed_bytes_inner(bytes, mfd >= 0);
            self.flush_pending_osc1337_images_inline();
            when!(mfd >= 0 => {
                let r = self.take_pending_replies();
                when!(!r.is_empty() => { let _ = crate::pty::write_pty_fd_bounded(mfd, &r, std::time::Duration::from_millis(150)); });
            });
        };
        #[inline] fn enter_csi(&mut self) => { self.csi_buf.clear(); (self.csi_overflow, self.state) = (false, ParseState::Csi); };
        #[inline] fn enter_osc(&mut self) => { self.clear_and_shrink_osc_buf(); self.state = ParseState::Osc; };
        #[inline] fn finish_osc(&mut self, rep: bool, st: bool) => { self.dispatch_osc(rep, st); self.state = ParseState::Ground; };
        #[inline] pub(crate) fn clear_and_shrink_osc_buf(&mut self) => {
            self.osc_buf.clear();
            when!(self.osc_buf.capacity() > 16 * 1024 => self.osc_buf.shrink_to(4096));
        };
        #[inline] fn set_sgr_color(&mut self, fg: bool, c: TermColor) => if fg { self.cur_attr.fg = c } else { self.cur_attr.bg = c };
        pub(crate) fn dispatch_csi_with_tail(&mut self, ch: char, rep: bool, tail: &[u8]) => {
            let raw = std::mem::take(&mut self.csi_buf);
            self.dispatch_csi_params(&raw, ch, rep, tail);
            self.csi_buf = raw;
        };
        fn queue_cpr(&mut self, pre: &str) => {
            let r = if self.origin_mode { self.cursor_row.saturating_sub(self.scroll_top) } else { self.cursor_row } + 1;
            let c = self.cursor_col.min(self.cols - 1) + 1;
            self.queue_reply(format!("\x1b[{pre}{r};{c}R").as_bytes());
        };
        pub(crate) fn execute_c0(&mut self, b: u8) => match b {
            b'\r' => (self.cursor_col, self.pending_wrap) = (0, false),
            b'\n' | 0x0b | 0x0c => {
                when!(let Some(r) = self.cells.get_mut(self.meta.cursor_row) => r.wrapped = false);
                self.pending_wrap = false;
                self.line_feed();
            }
            0x08 => (self.pending_wrap, self.cursor_col) = (false, self.cursor_col.saturating_sub(1)),
            b'\t' => (self.pending_wrap, self.cursor_col) = (false, (((self.cursor_col / 8) + 1) * 8).min(self.cols - 1)),
            _ => {}
        };
        fn erase_in_line(&mut self, mode: usize, blank: TermCell) => {
            let (r, cc, mc) = (self.cursor_row, self.cursor_col, self.cols - 1);
            match mode {
                0 => { self.clear_wide_overlap(r, cc); self.cells[r].cells[cc.min(self.meta.cols)..].fill(blank); self.cells[r].wrapped = false; }
                1 => { let e = cc.min(mc); self.clear_wide_overlap(r, e); self.cells[r].cells[..=e].fill(blank); }
                2 => self.fill_rows(r..r + 1, blank),
                _ => {}
            }
        };
        fn dispatch_escape(&mut self, b: u8) => {
            self.state = ParseState::Ground;
            match b {
                b'[' => self.enter_csi(),
                b']' => self.enter_osc(),
                b'P' | b'_' | b'^' | b'X' => { self.dcs_buf.clear(); (self.dcs_is_dcs, self.state) = (b == b'P', ParseState::DcsOrApc); }
                0x20..=0x2f => self.state = ParseState::EscapeIntermediate { byte: b },
                b'7' => self.save_cursor(),
                b'8' => self.restore_cursor(),
                b'D' | b'E' => { when!(b == b'E' => self.cursor_col = 0); self.pending_wrap = false; self.line_feed(); }
                b'M' => { self.pending_wrap = false; if self.cursor_row == self.scroll_top { self.scroll_down_region(1); } else { self.cursor_row = self.cursor_row.saturating_sub(1); } }
                b'c' => self.reset_all(),
                _ => {}
            }
        };
        fn dispatch_osc133(&mut self, rest: &str) => {
            let mut parts = rest.split(';');
            match parts.next().unwrap_or("").trim() {
                "A" => {
                    self.command_running = false;
                    ret!(self.in_alt_screen);
                    let ln = self.current_abs_line();
                    while self.prompt_marks.front().is_some_and(|f| f.abs_line < self.meta.evicted_lines) { self.prompt_marks.pop_front(); }
                    if self.prompt_marks.back().map(|m| m.abs_line) != Some(ln) {
                        when!(self.prompt_marks.len() >= 512 => { self.prompt_marks.pop_front(); });
                        self.prompt_marks.push_back(PromptMark { abs_line: ln, exit_code: None });
                    }
                }
                "C" => self.command_running = true,
                "D" => {
                    self.command_running = false;
                    let code = parts.next().and_then(|s| s.trim().parse::<i32>().ok());
                    self.last_command_exit_code = code;
                    when!(let Some(l) = self.prompt_marks.back_mut().filter(|l| l.exit_code.is_none()) => l.exit_code = code);
                }
                _ => {}
            }
        };
        fn set_alt_screen(&mut self, enter: bool, mode: usize) => {
            if enter && !self.in_alt_screen {
                self.saved_main_cursor = self.current_saved_cursor();
                self.alt_cells = Some(std::mem::replace(&mut self.cells, vec![GridRow::blank(self.meta.cols); self.meta.rows]));
                (self.in_alt_screen, self.scroll_offset, self.cursor_row, self.cursor_col, self.pending_wrap) = (true, 0, 0, 0, false);
            } else if !enter && self.in_alt_screen {
                self.in_alt_screen = false;
                if let Some(main) = self.alt_cells.take() {
                    let (r, c) = (self.rows, self.cols);
                    self.cells = main;
                    (self.rows, self.cols) = (self.cells.len().max(1), self.cells.first().map_or(c, |v| v.cells.len()));
                    self.resize(r, c);
                }
                let sm = self.saved_main_cursor;
                (self.cursor_row, self.cursor_col) = (sm.row.min(self.rows - 1), sm.col.min(self.cols - 1));
                when!(mode == 1049 => (self.cur_attr, self.origin_mode, self.auto_wrap) = (sm.attr, sm.origin_mode, sm.auto_wrap));
                self.pending_wrap = false;
            }
        };
        pub(crate) fn apply_sgr_single(&mut self, code: usize) => {
            const SET_M: [u8; 8] = [0, CELL_FLAG_BOLD, CELL_FLAG_DIM, CELL_FLAG_ITALIC, CELL_FLAG_UNDERLINE, 0, 0, CELL_FLAG_INVERSE];
            const CLR_M: [u8; 6] = [CELL_FLAG_BOLD | CELL_FLAG_DIM, CELL_FLAG_ITALIC, CELL_FLAG_UNDERLINE, 0, 0, CELL_FLAG_INVERSE];
            let a = &mut self.cur_attr;
            match code {
                0 => *a = TermCell { hyperlink_id: a.hyperlink_id, ..TermCell::default() },
                1..=4 | 7 => a.flags |= SET_M[code],
                22..=24 | 27 => a.flags &= !CLR_M[code - 22],
                30..=37 => a.fg = TermColor::Ansi((code - 30) as u8),
                39 => a.fg = TermColor::DefaultFg,
                40..=47 => a.bg = TermColor::Ansi((code - 40) as u8),
                49 => a.bg = TermColor::DefaultBg,
                90..=97 => a.fg = TermColor::Ansi((code - 82) as u8),
                100..=107 => a.bg = TermColor::Ansi((code - 92) as u8),
                _ => {}
            }
        };
        fn dispatch_private_csi(&mut self, ch: char, dollar: bool, nums: &[usize], rep: bool, tail: &[u8]) => {
            let p0 = nums.first().copied().unwrap_or(0);
            if dollar {
                ret!(ch != 'p' || !rep);
                let b = |v: bool| if v { 1u8 } else { 2 };
                let st = match p0 {
                    1 => b(self.app_cursor_keys), 6 => b(self.origin_mode), 7 => b(self.auto_wrap), 25 => b(self.cursor_visible),
                    47 | 1047 | 1049 => b(self.in_alt_screen), 1000 | 1002 | 1003 => b(self.mouse_tracking == p0 as u16),
                    1006 => b(self.sgr_mouse), 1007 => b(self.alt_scroll), 1048 => 2, 2004 => b(self.bracketed_paste),
                    2026 => b(self.sync_output_since.is_some()), _ => 0,
                };
                return self.queue_reply(format!("\x1b[?{p0};{st}$y").as_bytes());
            }
            ret!(ch == 'n' => when!(p0 == 6 && rep => self.queue_cpr("?")));
            ret!(ch != 'h' && ch != 'l');
            let set = ch == 'h';
            for &m in nums {
                match m {
                    1 => self.app_cursor_keys = set,
                    6 => (self.origin_mode, self.cursor_row, self.cursor_col, self.pending_wrap) = (set, if set { self.scroll_top } else { 0 }, 0, false),
                    7 => (self.auto_wrap, self.pending_wrap) = (set, self.pending_wrap && set),
                    25 => self.cursor_visible = set,
                    1048 if set => self.save_cursor(), 1048 => self.restore_cursor(),
                    47 | 1047 | 1049 => self.set_alt_screen(set, m),
                    1000 | 1002 | 1003 if set => self.mouse_tracking = m as u16,
                    1000 | 1002 | 1003 => when!(self.mouse_tracking == m as u16 => self.mouse_tracking = 0),
                    1006 => self.sgr_mouse = set, 1007 => self.alt_scroll = set, 2004 => self.bracketed_paste = set,
                    2026 if set => self.begin_sync_output_with_lookahead(has_sync_end_in_tail(tail)),
                    2026 => self.end_sync_output(),
                    _ => {}
                }
            }
        };
    }
    fwd! {
        fn current_abs_line(&self) -> usize => if self.in_alt_screen { self.cursor_row } else { self.evicted_lines + self.scrollback.len() + self.cursor_row };
    }

    fn feed_bytes_inner(&mut self, bytes: &[u8], rep: bool) {
        ret!(bytes.is_empty());
        let mut mutated = false;
        for (i, &b) in bytes.iter().enumerate() {
            mutated |= self.sync_output_since.is_none();
            if self.utf8_expected > 0 {
                let cont = (b & 0xC0) == 0x80;
                if cont {
                    self.utf8_buf.push(b);
                    skip!(self.utf8_buf.len() < self.utf8_expected);
                    let ch = std::str::from_utf8(&self.utf8_buf)
                        .ok()
                        .and_then(|s| s.chars().next());
                    when!(let Some(ch) = ch => self.put_char(ch));
                }
                self.utf8_buf.clear();
                self.utf8_expected = 0;
                skip!(cont);
            }
            if matches!(b, 0x18 | 0x1a) && self.state != ParseState::Ground {
                (self.state, self.csi_overflow) = (ParseState::Ground, false);
                continue;
            }
            if matches!(
                self.state,
                ParseState::Escape | ParseState::EscapeIntermediate { .. } | ParseState::Csi
            ) {
                if b == 0x1b {
                    (self.state, self.csi_overflow) = (ParseState::Escape, false);
                    continue;
                }
                if b < 0x20 {
                    self.execute_c0(b);
                    continue;
                }
                skip!(b == 0x7f);
            }
            match self.state {
                ParseState::Ground => match b {
                    0x1b => self.state = ParseState::Escape,
                    b'\r' | b'\n' | 0x0b | 0x0c | 0x08 | b'\t' | 0x07 | 0x0e | 0x0f => {
                        self.execute_c0(b)
                    }
                    0x20..=0x7e => self.put_char(b as char),
                    0xC2..=0xF4 => {
                        self.utf8_buf.clear();
                        self.utf8_buf.push(b);
                        self.utf8_expected = 2 + usize::from(b >= 0xE0) + usize::from(b >= 0xF0);
                    }
                    _ => {}
                },
                ParseState::Escape => self.dispatch_escape(b),
                ParseState::EscapeIntermediate { .. } => {
                    when!(!(0x20..=0x2f).contains(&b) => self.state = ParseState::Ground)
                }
                ParseState::DcsOrApc => match b {
                    0x07 => self.state = ParseState::Ground,
                    0x1b => self.state = ParseState::DcsOrApcEsc,
                    _ if self.dcs_is_dcs && self.dcs_buf.len() < 16 => self.dcs_buf.push(b as char),
                    _ => {}
                },
                ParseState::DcsOrApcEsc => match b {
                    b'\\' => {
                        if self.dcs_is_dcs {
                            match self.dcs_buf.as_str() {
                                "=1s" => self.begin_sync_output_with_lookahead(
                                    has_sync_end_in_tail(&bytes[i + 1..]),
                                ),
                                "=2s" => self.end_sync_output(),
                                _ => {}
                            }
                        }
                        self.dcs_buf.clear();
                        self.dcs_is_dcs = false;
                        self.state = ParseState::Ground;
                    }
                    0x1b => {}
                    _ => self.state = ParseState::DcsOrApc,
                },
                ParseState::Csi if (0x40..=0x7e).contains(&b) => {
                    when!(!self.csi_overflow => self.dispatch_csi_with_tail(b as char, rep, &bytes[i + 1..]));
                    (self.csi_overflow, self.state) = (false, ParseState::Ground);
                }
                ParseState::Csi if self.csi_buf.len() < 512 => self.csi_buf.push(b as char),
                ParseState::Csi => self.csi_overflow = true,
                ParseState::Osc => match b {
                    0x07 => self.finish_osc(rep, false),
                    0x1b => self.state = ParseState::OscEsc,
                    _ => {
                        let lim = if self.osc_buf.starts_with(b"1337;") {
                            if self.headless {
                                64
                            } else {
                                4 << 20
                            }
                        } else if self.osc_buf.starts_with(b"52;") {
                            if self.headless {
                                64
                            } else {
                                2 << 20
                            }
                        } else {
                            8192
                        };
                        when!(self.osc_buf.len() < lim => self.osc_buf.push(b));
                    }
                },
                ParseState::OscEsc => match b {
                    b'\\' => self.finish_osc(rep, true),
                    0x1b => {}
                    b'[' => self.enter_csi(),
                    b']' => self.enter_osc(),
                    _ => self.state = ParseState::Ground,
                },
            }
        }
        when!(mutated && self.sync_output_since.is_none() => self.grid_mutation_gen = self.grid_mutation_gen.wrapping_add(1));
    }

    pub(crate) fn dispatch_osc(&mut self, rep: bool, st: bool) {
        let raw = std::mem::take(&mut self.osc_buf);
        let dec = String::from_utf8_lossy(&raw);
        if let Some((code, rest)) = dec.split_once(';') {
            match code {
                "0" | "2" => self.title = rest.trim().into(),
                "7" => {
                    when!(let Some(p) = rest.strip_prefix("file://").and_then(|s| s.find('/').map(|i| &s[i..])) => self.cwd = percent_decode(p))
                }
                "8" => {
                    let u = rest.split_once(';').map_or("", |(_, u)| u.trim());
                    self.cur_attr.hyperlink_id = if u.is_empty() {
                        0
                    } else {
                        self.intern_hyperlink(u)
                    };
                }
                "10" | "11" | "12" if rest.trim() == "?" && rep => {
                    let (r, g, b) = match code {
                        "10" => self.palette.fg,
                        "11" => self.palette.bg,
                        _ => self.palette.cursor,
                    };
                    let t = if st { "\x1b\\" } else { "\x07" };
                    let s =
                        format!("\x1b]{code};rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}{t}");
                    self.queue_reply(s.as_bytes());
                }
                "52" if !self.headless => {
                    if let Some((sel_targets, payload)) = rest.split_once(';') {
                        let p = payload.trim();
                        let targets_clip = sel_targets.is_empty()
                            || sel_targets
                                .bytes()
                                .any(|b| matches!(b, b'c' | b's' | b'p' | b'0'));
                        if targets_clip && p != "?" {
                            if p.is_empty() {
                                self.pending_osc52_clipboard = Some(String::new());
                            } else if let Some(bytes) =
                                crate::mux_protocol::decode_base64_bytes(p.as_bytes(), true)
                            {
                                if let Ok(text) = String::from_utf8(bytes) {
                                    self.pending_osc52_clipboard = Some(text);
                                }
                            }
                        }
                    }
                }
                "133" => self.dispatch_osc133(rest),
                "1337" if !self.headless => {
                    if let Some((ps, b64)) =
                        rest.strip_prefix("File=").and_then(|s| s.split_once(':'))
                    {
                        let ok = ps.split(';').any(|kv| kv.trim() == "inline=1")
                            && !b64.is_empty()
                            && self.pending_osc1337_images.len() < 16;
                        when!(ok => { let ln = self.current_abs_line(); self.pending_osc1337_images.push((ln, b64.as_bytes().to_vec())); });
                    }
                }
                _ => {}
            }
        }
        drop(dec);
        self.osc_buf = raw;
        self.clear_and_shrink_osc_buf();
    }

    fn dispatch_csi_params(&mut self, raw: &str, ch: char, rep: bool, tail: &[u8]) {
        if raw.ends_with(' ') || raw.starts_with(['>', '<', '=']) {
            return when!(ch == 'c' && raw.starts_with('>') && rep => self.queue_reply(b"\x1b[>0;276;0c"));
        }
        let (priv_q, dollar) = (raw.starts_with('?'), raw.ends_with('$'));
        let cleaned = raw.trim_start_matches(['?', '!']).trim_end_matches('$');
        ret!(ch == 'm' && !priv_q => self.apply_sgr_raw(cleaned));
        let mut nums = smallvec::SmallVec::<[usize; 8]>::new();
        when!(!cleaned.is_empty() => nums.extend(cleaned.split([';', ':']).map(|s| s.parse().unwrap_or(0))));
        ret!(priv_q => self.dispatch_private_csi(ch, dollar, &nums, rep, tail));
        ret!(dollar);
        let (p0, p1) = (
            nums.first().copied().unwrap_or(0),
            nums.get(1).copied().unwrap_or(0),
        );
        let (mr, mc, n1) = (self.rows - 1, self.cols - 1, p0.max(1));
        when!("AkFBeECaDjG`IZdHfJKXLM@Pr".contains(ch) => self.pending_wrap = false);
        match ch {
            'A' | 'k' | 'F' => {
                let top = if self.origin_mode || self.cursor_row >= self.scroll_top {
                    self.scroll_top
                } else {
                    0
                };
                self.cursor_row = self.cursor_row.saturating_sub(n1).max(top);
                when!(ch == 'F' => self.cursor_col = 0);
            }
            'B' | 'e' | 'E' => {
                let bot = if self.origin_mode || self.cursor_row <= self.scroll_bottom {
                    self.scroll_bottom.min(mr)
                } else {
                    mr
                };
                self.cursor_row = (self.cursor_row + n1).min(bot);
                when!(ch == 'E' => self.cursor_col = 0);
            }
            'C' | 'a' => self.cursor_col = (self.cursor_col + n1).min(mc),
            'D' | 'j' => self.cursor_col = self.cursor_col.saturating_sub(n1),
            'G' | '`' => self.cursor_col = p0.saturating_sub(1).min(mc),
            'I' => {
                (0..n1).for_each(|_| self.cursor_col = (((self.cursor_col / 8) + 1) * 8).min(mc))
            }
            'Z' => {
                (0..n1).for_each(|_| self.cursor_col = self.cursor_col.saturating_sub(1) / 8 * 8)
            }
            'b' => {
                when!(let Some(g) = self.last_graphic_char => (0..n1.min(self.cols.saturating_mul(self.rows))).for_each(|_| self.put_char(g)))
            }
            'd' | 'H' | 'f' => {
                let (base, lim) = if self.origin_mode {
                    (self.scroll_top, self.scroll_bottom.min(mr))
                } else {
                    (0, mr)
                };
                self.cursor_row = (base + p0.saturating_sub(1)).min(lim);
                when!(ch != 'd' => self.cursor_col = p1.saturating_sub(1).min(mc));
            }
            'J' => {
                let (blank, r, tot) = (self.blank_cell(), self.cursor_row, self.cells.len());
                match p0 {
                    0 => {
                        self.erase_in_line(0, blank);
                        self.fill_rows(r + 1..tot, blank);
                    }
                    1 => {
                        self.fill_rows(0..r, blank);
                        self.erase_in_line(1, blank);
                    }
                    2 => self.fill_rows(0..tot, blank),
                    3 => (self.scrollback.clear(), self.scroll_offset = 0).1,
                    _ => {}
                }
            }
            'K' => {
                let b = self.blank_cell();
                self.erase_in_line(p0, b);
            }
            'X' => {
                let (blank, r, cc) = (self.blank_cell(), self.cursor_row, self.cursor_col);
                for c in cc.min(self.cols)..(cc + n1).min(self.cols) {
                    self.clear_wide_overlap(r, c);
                    self.cells[r].cells[c] = blank;
                }
            }
            'L' | 'M' => {
                let (bot, cr) = (self.scroll_bottom.min(mr), self.cursor_row);
                ret!(cr > bot || cr < self.scroll_top);
                let (cnt, blank) = (n1.min(bot - cr + 1), self.blank_cell());
                let (rm, ins) = if ch == 'L' { (bot, cr) } else { (cr, bot) };
                self.cursor_col = 0;
                self.shift_rows(rm, ins, cnt, blank);
            }
            '@' | 'P' => {
                let (blank, r, cc) = (self.blank_cell(), self.cursor_row, self.cursor_col);
                ret!(cc >= self.cols);
                let cnt = n1.min(self.cols.saturating_sub(cc).max(1));
                if ch == '@' {
                    self.clear_wide_overlap(r, cc);
                    for _ in 0..cnt {
                        self.cells[r].cells.pop();
                        self.cells[r].cells.insert(cc, blank);
                    }
                    let last = &mut self.cells[r].cells[mc];
                    when!(!last.wide_continuation() && char_display_width(last.ch) == 2 => *last = blank);
                } else {
                    for _ in 0..cnt {
                        self.clear_wide_overlap(r, cc);
                        self.cells[r].cells.remove(cc);
                        self.cells[r].cells.push(blank);
                    }
                }
            }
            'S' | 'T' => {
                let lim = self.scroll_bottom.min(mr).saturating_sub(self.scroll_top) + 1;
                self.scroll_region(ch == 'S', n1.min(lim));
            }
            'r' => {
                let (t, b) = (n1 - 1, if p1 == 0 { mr } else { p1 - 1 });
                (self.scroll_top, self.scroll_bottom) = if t < b && b < self.rows {
                    (t, b)
                } else {
                    (0, mr)
                };
                (self.cursor_row, self.cursor_col) =
                    (if self.origin_mode { self.scroll_top } else { 0 }, 0);
            }
            'n' if rep && p0 == 6 => self.queue_cpr(""),
            'n' if rep && p0 == 5 => self.queue_reply(b"\x1b[0n"),
            'c' if rep => self.queue_reply(b"\x1b[?62;22c"),
            's' if cleaned.is_empty() => self.save_cursor(),
            'u' if cleaned.is_empty() => self.restore_cursor(),
            _ => {}
        }
    }

    pub(crate) fn apply_sgr_raw(&mut self, raw: &str) {
        ret!(raw.is_empty() => self.apply_sgr_single(0));
        let (toks, mut i): (smallvec::SmallVec<[&str; 12]>, usize) = (raw.split(';').collect(), 0);
        while i < toks.len() {
            let tok = toks[i];
            if tok.contains(':') {
                let subs: smallvec::SmallVec<[Option<usize>; 8]> = tok
                    .split(':')
                    .map(|s| (!s.is_empty()).then(|| s.parse().ok()).flatten())
                    .collect();
                let (code, sub1) = (
                    subs.first().copied().flatten().unwrap_or(0),
                    subs.get(1).copied().flatten(),
                );
                match code {
                    4 => self.cur_attr.set_underline(sub1.unwrap_or(1) != 0),
                    38 | 48 if sub1 == Some(5) => {
                        when!(let Some(idx) = subs.get(2).copied().flatten() => self.set_sgr_color(code == 38, xterm_256_to_color(idx.min(255) as u8)))
                    }
                    38 | 48 if sub1 == Some(2) && subs.len() >= 5 => {
                        let o = if subs.len() >= 6 { 3 } else { 2 };
                        let c = |k: usize| subs[k].unwrap_or(0).min(255) as u8;
                        self.set_sgr_color(code == 38, TermColor::Rgb(c(o), c(o + 1), c(o + 2)));
                    }
                    38 | 48 | 58 => {}
                    _ => self.apply_sgr_single(code),
                }
            } else {
                let code = tok.parse::<usize>().unwrap_or(0);
                let p = |k: usize| toks[k].parse::<usize>().unwrap_or(0).min(255) as u8;
                match code {
                    38 | 48 | 58 => match toks.get(i + 1).and_then(|s| s.parse::<usize>().ok()) {
                        Some(5) if i + 2 < toks.len() => {
                            when!(code != 58 => self.set_sgr_color(code == 38, xterm_256_to_color(p(i + 2))));
                            i += 2;
                        }
                        Some(2) if i + 4 < toks.len() => {
                            when!(code != 58 => self.set_sgr_color(code == 38, TermColor::Rgb(p(i + 2), p(i + 3), p(i + 4))));
                            i += 4;
                        }
                        _ => {}
                    },
                    59 => {}
                    _ => self.apply_sgr_single(code),
                }
            }
            i += 1;
        }
    }
}

static OSC1337_TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fwd! { fn
    pub(crate) fn has_sync_end_in_tail(tail: &[u8]) -> bool => {
        let mut i = 0;
        while i + 7 <= tail.len() {
            let Some(rel) = tail[i..].iter().position(|&b| b == 0x1b) else { break };
            i += rel;
            stop!(i + 7 > tail.len());
            match tail[i + 1] {
                b'[' if tail[i + 2] == b'?' => {
                    ret!(tail.get(i + 3..i + 8) == Some(b"2026l".as_slice()) => true);
                    let (mut j, lim) = (i + 3, (i + 48).min(tail.len()));
                    while j < lim && (tail[j].is_ascii_digit() || tail[j] == b';') { j += 1; }
                    ret!(j < lim && tail[j] == b'l' && std::str::from_utf8(&tail[i + 3..j]).is_ok_and(|p| p.split(';').any(|t| t == "2026")) => true);
                }
                b'P' if tail.get(i + 2..i + 7) == Some(b"=2s\x1b\\".as_slice()) => return true,
                _ => {}
            }
            i += 1;
        }
        false
    };
    pub(crate) fn decode_osc1337_image_to_temp_atomic(b64: &[u8]) -> Option<PathBuf> => {
        let bytes = crate::mux_protocol::decode_base64_bytes(b64, true)?;
        ret!(bytes.len() < 8 => None);
        let ext = match &bytes[..4] { b"\x89PNG" => "png", [0xFF, 0xD8, 0xFF, _] => "jpg", b"GIF8" => "gif", b"RIFF" if bytes.get(8..12) == Some(b"WEBP") => "webp", _ => "png" };
        let dir = std::env::temp_dir().join("snaildock-term-images");
        let _ = std::fs::create_dir_all(&dir);
        let h = bytes.iter().fold(0xcbf29ce484222325u64, |a, &b| (a ^ b as u64).wrapping_mul(0x100000001b3));
        let final_p = dir.join(format!("osc1337-{h:016x}.{ext}"));
        if !final_p.exists() {
            let seq = OSC1337_TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp = dir.join(format!(".osc1337-{h:016x}.{ext}.tmp-{}-{seq}", std::process::id()));
            std::fs::write(&tmp, &bytes).ok()?;
            if std::fs::rename(&tmp, &final_p).is_err() { let _ = std::fs::remove_file(&tmp); ret!(!final_p.exists() => None); }
        }
        Some(final_p)
    };
}
