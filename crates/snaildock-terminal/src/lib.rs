macro_rules! ret {
    ($c:expr) => {
        if $c {
            return;
        }
    };
    ($c:expr => $v:expr) => {
        if $c {
            return $v;
        }
    };
}
macro_rules! skip {
    ($c:expr) => {
        if $c {
            continue;
        }
    };
}
macro_rules! stop {
    ($c:expr) => {
        if $c {
            break;
        }
    };
}
macro_rules! when {
    (let $p:pat = $v:expr => $e:expr) => {
        if let $p = $v {
            $e;
        }
    };
    ($c:expr => $e:expr) => {
        if $c {
            $e;
        }
    };
}
macro_rules! pub_struct {
    ($($(#[$m:meta])* $v:vis struct $n:ident { $($(#[$fm:meta])* $f:ident : $t:ty),* $(,)? })*) => {
        $($(#[$m])* $v struct $n { $($(#[$fm])* pub $f: $t,)* })*
    };
}
macro_rules! pub_enum {
    ($($(#[$m:meta])* $v:vis enum $n:ident { $($(#[$vm:meta])* $var:ident $({ $($(#[$fm:meta])* $f:ident : $t:ty),* $(,)? })?),* $(,)? })*) => {
        $($(#[$m])* $v enum $n { $($(#[$vm])* $var $({ $($(#[$fm])* $f: $t,)* })?,)* })*
    };
}
macro_rules! default_struct {
    ($($(#[$m:meta])* $v:vis struct $n:ident { $($f:ident : $t:ty $(= $d:expr)?),* $(,)? })*) => {
        $($(#[$m])* $v struct $n { $(pub $f: $t,)* } impl Default for $n { fn default() -> Self { Self { $($f: default_struct!(@v $($d)?),)* } } })*
    };
    (@v $d:expr) => { $d };
    (@v) => { Default::default() };
}
macro_rules! fwd {
    ($($(#[$m:meta])* $v:vis fn $n:ident(&$s:ident $(, $a:ident: $t:ty)*) $(-> $r:ty)? => $e:expr;)*) => { $($(#[$m])* $v fn $n(&$s $(, $a: $t)*) $(-> $r)? { $e })* };
    (mut $($(#[$m:meta])* $v:vis fn $n:ident(&mut $s:ident $(, $a:ident: $t:ty)*) $(-> $r:ty)? => $e:expr;)*) => { $($(#[$m])* $v fn $n(&mut $s $(, $a: $t)*) $(-> $r)? { $e })* };
    (fn $($(#[$m:meta])* $v:vis fn $n:ident($($a:ident: $t:ty),*) $(-> $r:ty)? => $e:expr;)*) => { $($(#[$m])* $v fn $n($($a: $t),*) $(-> $r)? { $e })* };
}

mod composer;
mod grid;
mod links;
mod mux_client;
pub mod mux_protocol;
mod parser;
mod pty;
mod types;

pub use crate::grid::{FlatHistoryRows, HostedGrid};
pub use crate::links::{
    detect_links_in_plain_line, detect_visible_links_with_softwrap, split_trailing_line_range,
    LOCAL_PATH_PREFIXES,
};
pub use crate::mux_client::{
    MuxAttachResult, MuxClaimInputOutcome, MuxClient, MuxDaemonStatus, MuxPingDetails,
    MuxTransferOutcome, MuxTransferQueryOutcome, MuxWriteOpOutcome,
};
pub use crate::mux_protocol::{
    GridCheckpoint, MuxEvent, MuxEventEnvelope, MuxOwnerTransferItem, MuxRequest,
    MuxRequestEnvelope, MuxSessionOwnerStatus, MuxSessionSummary, MuxTerminalModes,
    MuxTransferredSession, ParseStateSnapshot, SavedCursorSnapshot, CAP_BINARY_CHECKPOINT,
    CAP_CLAIM_INPUT, CAP_GRID_CHECKPOINT, CAP_IDEMPOTENT_WRITE_OP, CAP_INPUT_OWNERSHIP,
    CAP_SEQUENCED_OUTPUT, CAP_STRICT_READONLY_ATTACH, CAP_TRANSFER_OWNERS, FRAME_TAG_ATTACHED_BIN,
    FRAME_TAG_EVENT_JSON, FRAME_TAG_PTY_OUTPUT_SEQ, FRAME_TAG_REQUEST_JSON, FRAME_TAG_WRITE_INPUT,
    MUX_PROTOCOL_VERSION, MUX_REQUIRED_CAPABILITIES,
};
pub use crate::pty::{spawn_posix_pty, write_pty_fd_bounded, PtyInputWriter, PtyTerminal};
pub use crate::types::{
    char_display_width, percent_decode, split_span_at_grid_col, split_span_by_col_range,
    DetectedLink, PinnedBottomComposer, PinnedComposerStatus, PromptMark, SearchMatch, StyledSpan,
    TermCell, TermColor, TerminalColorPalette, TerminalSnapshot,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grid::{ScreenGrid, TermShared};
    use crate::mux_protocol::*;
    use crate::parser::{decode_osc1337_image_to_temp_atomic as dec_img, has_sync_end_in_tail};
    use std::fmt::Debug;
    use std::io::{Cursor, Read};
    use std::sync::{atomic::Ordering, Arc};
    use std::time::{Duration, Instant};

    fwd! { fn
        fn grid(r: usize, c: usize) -> ScreenGrid => ScreenGrid::new(r, c, "/tmp");
        fn feed(g: &mut ScreenGrid, s: &[u8]) => g.feed_bytes(s, -1);
        fn feed_all(g: &mut ScreenGrid, xs: &[&[u8]]) => xs.iter().for_each(|s| g.feed_bytes(s, -1));
        fn snap0(g: &mut ScreenGrid, v: u64) -> String => g.shared_snapshot(Some(v)).plain_lines[0].clone();
        fn span(t: &str, w: usize) -> StyledSpan => StyledSpan { text: t.into(), fg: TermColor::DefaultFg, bg: TermColor::DefaultBg, bold: false, dim: false, italic: false, underline: false, inverse: false, start_col: 0, col_width: w };
        fn feed_pipe(g: &mut ScreenGrid, seq: &[u8]) -> String => {
            let (mut fds, mut buf) = ([-1; 2], [0u8; 512]);
            eq(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            g.feed_bytes(seq, fds[1]);
            unsafe { libc::close(fds[1]) };
            let n = unsafe { libc::read(fds[0], buf.as_mut_ptr() as *mut _, buf.len()) };
            unsafe { libc::close(fds[0]) };
            std::str::from_utf8(&buf[..n.max(0) as usize]).unwrap().into()
        };
        fn comp_grid(r: usize, c: usize, sb: usize, rule: &str, body: &str, tail: &str) -> ScreenGrid => {
            let mut g = grid(r, c);
            (1..=sb).for_each(|i| feed(&mut g, format!("hist {i}\r\n").as_bytes()));
            let s = format!("\x1b[?25l\x1b[1;1HHeader\x1b[10;1H{rule}\r\n{body}\r\n{rule}\r\nfooter{tail}");
            feed(&mut g, s.as_bytes());
            g
        };
    }
    fn eq<T: PartialEq + Debug>(a: T, b: T) {
        assert_eq!(a, b);
    }

    struct SlowRdr<'a>(&'a [u8], usize, bool);
    impl Read for SlowRdr<'_> {
        fwd! { mut
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> => {
                if !self.2 { self.2 = true; return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "eintr")); }
                ret!(self.1 >= self.0.len() => Ok(0));
                (buf[0], self.1) = (self.0[self.1], self.1 + 1);
                Ok(1)
            };
        }
    }

    fwd! { fn
        #[test]
        fn grid_wrap_scrollback_resize_seed_history_and_snapshot_cache() => {
            let mut g = grid(10, 20);
            feed(&mut g, b"--------------------\r\nNEXT");
            let s = g.snapshot();
            eq((s.plain_lines[0].as_str(), s.plain_lines[1].as_str(), s.cursor_row, s.cursor_col), ("--------------------", "NEXT", 1, 4));

            let mut sb = grid(4, 20);
            for i in 0..10 { feed(&mut sb, format!("{}LINE-{i:02}", if i > 0 { "\r\n" } else { "" }).as_bytes()); }
            sb.scroll_offset = 3;
            eq(sb.snapshot().plain_lines[0].as_str(), "LINE-03");
            (10..15).for_each(|i| feed(&mut sb, format!("\r\nLINE-{i:02}").as_bytes()));
            eq(sb.snapshot().plain_lines[0].as_str(), "LINE-03");
            feed(&mut sb, b"\x1b[3J");
            eq((sb.scrollback.len(), sb.scroll_offset), (0, 0));

            let mut rz = grid(10, 40);
            for i in 1..=10 { feed(&mut rz, format!("row-{i:02}{}", if i < 10 { "\r\n" } else { " > prompt" }).as_bytes()); }
            rz.resize(6, 40);
            let rs1 = rz.snapshot();
            eq((rs1.scrollback_len, rs1.cursor_row), (4, 5));
            rz.resize(10, 40);
            let rs2 = rz.snapshot();
            eq((rs2.scrollback_len, rs2.cursor_row), (0, 9));
            assert!(rs2.plain_lines[0].starts_with("row-01"));

            let mut he = grid(6, 60);
            feed(&mut he, "\x1b[1;2;3;4;7;32;44mA\x1b[92;104mB\x1b[38;5;200;48;5;42mC\x1b[38;2;5;45;250;48;2;10;20;30m你好\x1b[0m\r\n".as_bytes());
            let exp = he.snapshot_history_flat(200).encode_ansi();
            let (mut vs, mut ss) = (grid(6, 60), grid(6, 60));
            vs.seed_history_ansi(&exp, Some("--- restored ---"), false);
            ss.seed_history_ansi(&exp, Some("--- restored ---"), true);
            let (vn, sn) = (vs.snapshot(), ss.snapshot());
            assert!(vn.plain_lines.iter().any(|l| l.contains("restored")));
            assert!(sn.scrollback_len >= 1 && sn.plain_lines.iter().all(|l| l.is_empty()));

            let mut alt = grid(6, 40);
            feed(&mut alt, b"before\r\n\x1b[?1049h\x1b[1;1HAltTUI");
            let raw = alt.snapshot_history_flat(50).encode_ansi();
            let txt = String::from_utf8_lossy(&raw);
            assert!(txt.contains("before") && txt.contains("AltTUI"));

            let s1 = he.shared_snapshot(Some(10));
            assert!(Arc::ptr_eq(&s1, &he.shared_snapshot(Some(10))));
            he.resize(7, 64);
            assert!(!Arc::ptr_eq(&s1, &he.shared_snapshot(Some(10))));
        };

        #[test]
        fn links_osc8_softwrap_selection_ranges_and_span_splitting() => {
            for (raw, exp) in [
                ("a.rs#L42", ("a.rs", Some((42, 42)))), ("a.rs#L10-L20", ("a.rs", Some((10, 20)))),
                ("a.rs#L0", ("a.rs", None)), ("a.rs", ("a.rs", None)), ("a.rs:", ("a.rs:", None)),
                ("a.rs:99:14", ("a.rs", Some((99, 99)))), ("a.rs:42", ("a.rs", Some((42, 42)))),
                ("a.rs:10-25", ("a.rs", Some((10, 25)))), ("a.rs:0", ("a.rs:0", None)), ("a.rs:abc", ("a.rs:abc", None)),
            ] { eq(split_trailing_line_range(raw), exp); }

            let mut g = grid(6, 100);
            let l1 = "双击（/Applications/Safari.app）或访问https://example.com/docs?a=1，谢谢。\r\n";
            let l2 = "\x1b]8;;file:///Users/dev/.zshrc\x1b\\中.zshrc:15-118\x1b]8;;\x1b\\\r\n";
            feed_all(&mut g, &[b"see \x1b]8;;file:///Applications/App.app\x1b\\\x1b[34mApp\x1b[0m\x1b]8;;\x1b\\ ok\r\n", l1.as_bytes(), l2.as_bytes(), b"crates/a\\ b.rs:12 hi"]);
            let snap = g.snapshot();
            for (r, c, exp) in [
                (0, 5, Some("file:///Applications/App.app")), (2, 1, Some("file:///Users/dev/.zshrc#L15-L118")),
                (3, 8, Some("crates/a\\ b.rs:12")), (3, 18, None),
            ] { eq(g.extract_link_at_grid_cell(r, c).as_deref(), exp); }
            let det = detect_links_in_plain_line(&snap.plain_lines[1]);
            eq((det[0].target.as_str(), det[1].target.as_str()), ("/Applications/Safari.app", "https://example.com/docs?a=1"));

            let mut sw = grid(5, 20);
            feed(&mut sw, "See crates/snaildock-ui/src/terminal_view.rs:919 中文!".as_bytes());
            let tgt = "crates/snaildock-ui/src/terminal_view.rs:919";
            eq(sw.extract_link_at_grid_cell(1, 5).as_deref(), Some(tgt));
            eq(sw.extract_text_abs_range((2, 7), (0, 4)).as_str(), tgt);
            assert!(sw.word_abs_range_at_vis_cell(99, 0).is_none());
            for (r, c) in [(0, 3), (0, 1), (2, 13), (2, 10)] { assert!(sw.word_abs_range_at_vis_cell(r, c).is_some()); }
            assert!(sw.line_abs_range_at_vis_row(99).is_none() && sw.select_all_abs_range().is_some());
            eq(sw.line_abs_range_at_vis_row(1), Some(((0, 0), (2, 19))));
            let pl = sw.snapshot().plain_lines;
            let sl = detect_visible_links_with_softwrap(&pl, &[true, true, false, false, false], 20);
            assert!(!sl[0].is_empty() && !sl[1].is_empty());

            let sp = span("中文ABCD", 8);
            eq(split_span_at_grid_col(&sp, 2), ("中".into(), "文".into(), "ABCD".into()));
            eq(split_span_at_grid_col(&sp, 99), ("中文ABCD".into(), " ".into(), "".into()));
            let pts = split_span_by_col_range(&sp, 2, 5);
            eq(pts.iter().map(|p| p.0.text.as_str()).collect::<Vec<_>>(), vec!["中", "文AB", "CD"]);
        };

        #[test]
        fn composer_detection_software_cursors_ime_anchors_and_guard_rails() => {
            let (r58, r78) = ("─".repeat(58), "─".repeat(78));
            let (a, b) = (r58.as_str(), r78.as_str());
            for (cols, rule, body, synth, ime) in [
                (60, a, "> 如果我\x1b[7m \x1b[27m", false, (10, 8)),
                (60, a, "> 你好\x1b[47;30m \x1b[0m", false, (10, 6)),
                (60, a, "> 如果我", true, (10, 8)),
                (80, b, "> \x1b[2m占位提示\x1b[0m\x1b[11;74H\x1b[2msend ↵\x1b[0m", true, (10, 2)),
                (80, b, "> \x1b[38;2;120;128;140mAsk...\x1b[0m\x1b[11;74Hsend ↵", true, (10, 2)),
                (80, b, "> \x1b[90mAnsi8\x1b[0m\x1b[11;74H\x1b[7m⏎\x1b[0m", true, (10, 2)),
                (80, b, "> \x1b[38;5;240mGray240\x1b[0m", true, (10, 2)),
            ] {
                let s = comp_grid(14, cols, 0, rule, body, "\x1b[1;1H").snapshot();
                eq((s.synthetic_composer_cursor, (s.ime_cursor_row, s.ime_cursor_col)), (synth, ime));
            }

            let mut bx = grid(14, 50);
            (1..=20).for_each(|i| feed(&mut bx, format!("h {i}\r\n").as_bytes()));
            let (top, bot) = (format!("╭{}╮", "─".repeat(46)), format!("╰{}╯", "─".repeat(46)));
            feed(&mut bx, format!("\x1b[?25l\x1b[10;1H{top}\x1b[11;1H│ ❯ hi█\x1b[12;1H│   line2\x1b[13;1H{bot}\x1b[14;1H? help").as_bytes());
            assert!(bx.snapshot().pinned_composer.is_none());
            bx.scroll_offset = 4;
            let c = bx.snapshot().pinned_composer.expect("pinned rounded box");
            eq((c.live_start_row, c.live_end_row, c.ime_cursor), (9, 13, Some((1, 6))));

            feed(&mut bx, b"\x1b[11;1H\x1b[2K\xe2\x94\x82 \xe2\x9d\xaf hi\x1b[12;1H\x1b[2K\xe2\x94\x82   line2");
            eq(bx.snapshot().pinned_composer.unwrap().ime_cursor, Some((2, 9)));
            let tr = format!("{}┼{}", "─".repeat(22), "─".repeat(22));
            let mut tbl = comp_grid(14, 50, 10, &tr, "> cell", "");
            tbl.scroll_offset = 5;
            assert!(tbl.snapshot().pinned_composer.is_none() && grid(6, 50).detect_pinned_bottom_composer_status(2).is_none());
        };

        #[test]
        fn vt_parser_c0_utf8_esc_osc_csi_sgr_queries_and_osc1337() => {
            let mut g = grid(10, 40);
            g.palette = TerminalColorPalette::from_hex(0xC0CAF5, 0x1A1D2A, 0xF5E0DC);
            let q0 = b"\x1b[4;7H\x1b[?2026$p\x1b[?6n\x1b]11;?\x07\x1b]10;?\x1b\\\x1b]12;?\x1b\\";
            assert!(feed_pipe(&mut g, q0).contains("\x1b[?2026;2$y\x1b[?4;7R\x1b]11;rgb:1a1a/1d1d/2a2a"));

            let mut qg = grid(10, 40);
            let rep = String::from_utf8(qg.feed_bytes_collect_replies(b"\x1b[2;5r\x1b[?6h\x1b[2;3H\x1b[6n\x1b[?6n\x1b[5n\x1b[c\x1b[>c")).unwrap();
            assert!(rep.contains("\x1b[0n") && rep.contains("\x1b[?62;") && rep.contains("\x1b[>0;276;0c"));
            for m in [1, 6, 7, 25, 47, 1000, 1002, 1003, 1006, 1007, 1048, 1049, 2004, 2026, 9999] {
                assert!(!qg.feed_bytes_collect_replies(format!("\x1b[?{m}h\x1b[?{m}$p\x1b[?{m}l\x1b[?{m}$p").as_bytes()).is_empty());
            }

            let mut p = grid(8, 30);
            let mut over = b"\x1b[".to_vec();
            over.extend(std::iter::repeat_n(b'1', 600));
            over.extend_from_slice(b"mOK");
            feed_all(&mut p, &[
                "a\tb\x0b\x0c\x07\x0e\x0f\x01é🦀".as_bytes(), &[0xE4, b'A', 0xFF],
                b"\x1b[31\x18X\x1b[31\x1aY\x1b[31\x1b[32mG\x1b[3\x7f2mH",
                b"\x1b7\x1bD\x1bE\x1b[1;1H\x1bM\x1b8\x1b(B\x1b_apc\x07\x1b^pm\x1b\\\x1bPfoo\x1bXbar\x1b\\",
                b"\x1b]2;a\x1b\x1b\\\x1b]2;a\x1b[33mZ\x1b]2;a\x1b]2;Title\x07\x1b]2;a\x1bQ\x1b]2;\xff\x07\x1b]8;bad\x07",
                b"\x1b]7;file://localhost/Users/a%20b\x07\x1b]133;A\x07\x1b]133;C\x07\x1b]133;D;0\x07",
                b"\x1b[5;2r\x1b[2 q\x1b[>1u\x1b[1E\x1b[1F\x1b[3`\x1b[2d\x1b[2;3f\x1b[0J\x1b[1J\x1b[0K\x1b[1K\x1b[3X",
                b"X\x1b[3b\x1b[2a\x1b[1e\x1b[1j\x1b[1k\x1b[2I\x1b[1Z\x1b[s\x1b[2;10s\x1b[u",
                b"HELLO\x1b[\r5GX\x1b[999999999L\x1b[999999999M\x1b[999999999@\x1b[999999999P\x1b[999999999S\x1b[999999999T",
                &over,
            ]);
            eq((p.cwd.as_str(), p.last_command_exit_code), ("/Users/a b", Some(0)));

            let mut sg = grid(4, 30);
            feed_all(&mut sg, &[
                b"\x1b[38:2::255:128:0;48:2::10:20:30mA\x1b[0;38:5:254;48:5:200;4:3mB\x1b[4:0;38:2:1:2:3;48:2:4:5:6;58:5:9;1:3mC",
                b"\x1b[38;5;42;48;5;99;48;2;7;8;9;58;2;0;1;2;59;1;2;3;4;7;22;23;24;27;31;39;42;49;93;104mD\x1b[mE",
            ]);
            let r0 = &sg.cells[0].cells;
            eq((r0[0].fg, r0[0].bg), (TermColor::Rgb(255, 128, 0), TermColor::Rgb(10, 20, 30)));
            assert!(r0[1].underline() && !r0[1].italic() && !r0[2].underline());

            feed(&mut sg, "\x1b[?7l\x1b[1;30H中A\x1b[1;1H中文\x1b[1;2HX\0".as_bytes());
            sg.next_hyperlink_id = u16::MAX;
            eq((sg.intern_hyperlink("https://x.dev"), sg.intern_hyperlink("https://x.dev")), (1, 1));
            assert!(sg.resolve_hyperlink(0).is_none());
            sg.reset_all();

            let mut big = b"\x1b]1337;Custom=".to_vec();
            big.extend(std::iter::repeat_n(b'A', 65_536));
            big.push(0x07);
            feed(&mut sg, &big);
            assert!(sg.osc_buf.capacity() <= 16 * 1024);

            for raw in [b"\x89PNG\r\n\x1a\n1234".as_slice(), b"\xFF\xD8\xFF\xE00010JFIF", b"GIF89a012345", b"RIFF0000WEBP", b"UNKNOWN12345"] {
                let b64 = b64_encode(raw);
                let p1 = dec_img(b64.as_bytes()).unwrap();
                eq(&p1, &dec_img(b64.as_bytes()).unwrap());
                let _ = std::fs::remove_file(p1);
            }
            let short = b64_encode(b"short");
            for bad in [b"".as_slice(), b"!!!", short.as_bytes()] { assert!(dec_img(bad).is_none()); }

            let (w_tx, w_rx) = async_channel::bounded::<()>(1);
            let sh = TermShared::new(grid(6, 40), Some(w_tx));
            let pend = {
                let mut g = sh.grid.lock();
                g.feed_bytes_no_io(b"\x1b]1337;File=inline=1:iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=\x07", false);
                g.take_pending_osc1337_images()
            };
            ScreenGrid::spawn_async_osc1337_commit(&sh, pend);
            let dl = Instant::now() + Duration::from_secs(2);
            while sh.version.load(Ordering::Acquire) == 1 && Instant::now() < dl { std::thread::sleep(Duration::from_millis(5)); }
            assert!(w_rx.try_recv().is_ok());
            let _ = std::fs::remove_file(sh.grid.lock().inline_images[0].1.clone());

            let mut hg = HostedGrid::new(8, 30, "/tmp");
            hg.seed_history_ansi(b"hello\r\n", Some("div"), false);
            let _ = hg.feed_bytes_collect_replies(b"\x1b]2;HTitle\x07");
            hg.resize(10, 40);
            hg.set_palette(TerminalColorPalette::default());
            hg.recover_after_parse_panic();
            eq((hg.rows(), hg.cols(), hg.cwd(), hg.title()), (10, 40, "/tmp", "HTitle"));
            assert!(!hg.snapshot_history_flat(10).encode_ansi().is_empty());
            let _ = hg.terminal_modes();
        };

        #[test]
        fn sync_output_lifecycle_lookahead_and_panic_recovery() => {
            let mut g = grid(6, 40);
            feed(&mut g, b"\x1b[?2026h\x1b[1;1HFRAME_1\x1b[?2026l");
            assert!(g.cached_sync_snapshot.is_none());
            eq(snap0(&mut g, 1).as_str(), "FRAME_1");
            feed_all(&mut g, &[b"\x1b[?2026h\x1b[1;1H\x1b[2KFRAME_2\x1b[?2026l", b"\x1b[?2026h\x1b[1;1H\x1b[2KTORN_3"]);
            eq(snap0(&mut g, 2).as_str(), "FRAME_2");
            feed(&mut g, b"\x1b[?2026l");
            eq(snap0(&mut g, 3).as_str(), "TORN_3");

            feed(&mut g, b"\x1bP=1s\x1b\\\x1b[1;1H\x1b[2KDCS_HALF");
            eq(snap0(&mut g, 4).as_str(), "TORN_3");
            g.sync_output_since = Some(Instant::now() - Duration::from_millis(250));
            assert!(!g.is_sync_buffering());
            feed(&mut g, b"\x1b[?2026h\x1b[38;2;10");
            g.recover_after_parse_panic();
            assert!(!g.is_sync_buffering());

            // Post-resize anti-blank-flash hold: unsynchronized clear, standalone clear sync frame,
            // and clear-before-?2026h all retain the pre-resize visible frame until redrawn text arrives.
            let mut rg = grid(6, 40);
            feed(&mut rg, b"\x1b[1;1HBEFORE_RESIZE");
            eq(snap0(&mut rg, 10).as_str(), "BEFORE_RESIZE");
            rg.arm_resize_hold();
            rg.resize(6, 60);
            eq(snap0(&mut rg, 11).as_str(), "BEFORE_RESIZE");
            assert!(!rg.is_frame_buffering());
            // Unsynchronized full clear right after SIGWINCH must hold pre-resize frame.
            feed(&mut rg, b"\x1b[H\x1b[2J");
            assert!(rg.is_frame_buffering());
            eq(snap0(&mut rg, 12).as_str(), "BEFORE_RESIZE");
            // Subsequent split ?2026h redraw must keep pre-resize frame instead of snapshotting blank.
            feed(&mut rg, b"\x1b[?2026h\x1b[1;1HPARTIAL");
            assert!(rg.is_frame_buffering());
            eq(snap0(&mut rg, 13).as_str(), "BEFORE_RESIZE");
            // Closing ?2026l with non-blank text releases the hold immediately.
            feed(&mut rg, b"_REDRAWN\x1b[?2026l");
            assert!(!rg.is_frame_buffering());
            eq(snap0(&mut rg, 14).as_str(), "PARTIAL_REDRAWN");
            // Standalone clear-only ?2026h..\x1b[2J..?2026l after resize also holds until timeout or redraw.
            rg.arm_resize_hold();
            rg.resize(6, 80);
            feed(&mut rg, b"\x1b[?2026h\x1b[H\x1b[2J\x1b[?2026l");
            assert!(rg.is_frame_buffering());
            eq(snap0(&mut rg, 15).as_str(), "PARTIAL_REDRAWN");
            rg.resize_hold_until = Some(Instant::now() - Duration::from_millis(1));
            assert!(!rg.is_frame_buffering());
            eq(snap0(&mut rg, 16).as_str(), "");

            for (pat, full) in [
                (b"\x1b[?2026l".as_slice(), true), (b"\x1b[?2026", false), (b"\x1b[?2026h", false),
                (b"\x1b[?25l", false), (b"\x1b[?1;2026;25l", true), (b"\x1bP=2s\x1b\\", true), (b"\x1bP=1s\x1b\\", false),
            ] {
                for take in 0..=pat.len() {
                    let exp = full && take == pat.len();
                    for pre in [0, 1, 7, 1009] {
                        for suf in [0, 1, 8] {
                            let mut b = vec![b'x'; pre];
                            b.extend_from_slice(&pat[..take]);
                            b.resize(b.len() + suf, b'y');
                            eq(has_sync_end_in_tail(&b), exp);
                        }
                    }
                }
            }
        };

        #[test]
        fn checkpoints_mux_protocol_framing_rle_and_corruption_guards() => {
            eq(std::mem::size_of::<TermCell>(), 16);
            (0u8..=127).for_each(|b| eq(char_display_width(b as char), usize::from(!(b as char).is_control())));
            eq(char_display_width('中'), 2);
            for s in [b"".as_slice(), b"a", b"ab", b"abc", b"\x00\xff\xe4\xb8\xad"] { eq(b64_decode(&b64_encode(s)).as_slice(), s); }

            assert!(write_frame_no_flush(&mut Vec::new(), 1, &vec![0u8; MAX_FRAME_LEN + 1]).is_err());
            let mut wire = Vec::new();
            write_frame_no_flush(&mut wire, FRAME_TAG_WRITE_INPUT, &encode_session_bytes("s1", b"ok")).unwrap();
            write_frame_no_flush(&mut wire, FRAME_TAG_PTY_OUTPUT_SEQ, &encode_sequenced_session_bytes("s2", 77, b"seq")).unwrap();

            let (mut rdr, mut pay) = (SlowRdr(&wire, 0, false), Vec::with_capacity(1024 * 1024));
            eq(read_frame_into(&mut rdr, &mut pay).unwrap(), Some(FRAME_TAG_WRITE_INPUT));
            assert!(pay.capacity() <= 64 * 1024);
            eq(decode_session_bytes(&pay).unwrap(), ("s1", b"ok".as_slice()));
            eq(read_frame_into(&mut rdr, &mut pay).unwrap(), Some(FRAME_TAG_PTY_OUTPUT_SEQ));
            eq(decode_sequenced_session_bytes(&pay).unwrap(), ("s2", 77, b"seq".as_slice()));
            assert!(read_frame_into(&mut rdr, &mut pay).unwrap().is_none());
            assert!(read_frame_into(&mut Cursor::new([0u8, 1, 2]), &mut pay).is_err());
            let mut over = ((MAX_FRAME_LEN as u32) + 1).to_be_bytes().to_vec();
            over.push(1);
            assert!(read_frame_into(&mut Cursor::new(over), &mut pay).is_err());
            assert!(decode_session_bytes(&[0]).is_none() && decode_sequenced_session_bytes(&[0; 5]).is_none());

            for pat in [b"".as_slice(), b"\x1b", b"\x1b(", b"\x1b[31", b"\x1b]2;t", b"\x1b]2;t\x1b", b"\x1bP=1", b"\x1bP=1s\x1b"] {
                let mut pg = grid(4, 20);
                feed(&mut pg, pat);
                eq(ScreenGrid::from_checkpoint(pg.to_checkpoint(10)).state, pg.state);
            }

            let mut orig = ScreenGrid::new(24, 100, "/Users/test/项目");
            let bar = "─".repeat(40);
            for i in 0..40 { feed(&mut orig, format!("\x1b[1;38;2;80;180;255m[{i:02}]\x1b[0m \x1b]8;;https://e.com/{i}\x07链\x1b]8;;\x07 {bar}\r\n").as_bytes()); }
            let r0 = &mut orig.cells[0].cells;
            (r0[0].fg, r0[0].bg) = (TermColor::DefaultBg, TermColor::DefaultFg);
            (r0[1].ch, r0[1].fg, r0[1].bg) = ('é', TermColor::Ansi(3), TermColor::Ansi(4));
            (r0[2].ch, r0[2].bg, r0[3].ch) = ('🦀', TermColor::Rgb(1, 2, 3), 'X');
            r0[3].set_wide_continuation(true);
            feed_all(&mut orig, &[b"\x1b]2;\xe4\xb8\xadTitle\x07\x1b[?1049h\x1b[?1h\x1b[?2004h\x1b[?1000h\x1b[?1006h", "\x1b[2;3HALT-界面-".as_bytes(), &[0xE4, 0xB8]]);

            let json_b = serde_json::to_vec(&orig.to_checkpoint(100)).unwrap();
            let bin_b = orig.encode_binary_attached_frame(Some(9), "s-rle", 1, false, 0, 1, 5, true, 100).unwrap();
            assert!(bin_b.len() * 3 < json_b.len());
            let (req_id, body) = decode_binary_attached_frame(&bin_b).unwrap();
            eq(req_id, Some(9));
            let mut res = ScreenGrid::from_checkpoint(body.checkpoint);
            let tail = b"\xad!\x1b[38;2;255;";
            feed(&mut orig, tail);
            feed(&mut res, tail);
            let cp_json = serde_json::to_vec(&res.to_checkpoint(100)).unwrap();
            let mut res2 = ScreenGrid::from_checkpoint(serde_json::from_slice(&cp_json).unwrap());
            feed(&mut orig, b"10;20mZ\x1b[?1049l");
            feed(&mut res2, b"10;20mZ\x1b[?1049l");
            eq(orig.snapshot().plain_lines, res2.snapshot().plain_lines);
            eq(res2.cells[0].cells[3].ch, 'X');

            let bad_muts: [fn(&mut Vec<u8>); 5] = [
                |b| b.truncate(8), |b| b[9..13].copy_from_slice(b"XXXX"),
                |b| b[13..17].copy_from_slice(&u32::MAX.to_le_bytes()),
                |b| { let n = b.len() - 1; b[17..n].fill(0xFF); }, |b| b.truncate(b.len() - 4),
            ];
            for mutate in bad_muts { let mut b = bin_b.clone(); mutate(&mut b); assert!(decode_binary_attached_frame(&b).is_err()); }

            (0..140).for_each(|_| feed(&mut res2, b"\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07\x1b]133;D;1\x07\n"));
            let png = format!("\x1b]1337;File=inline=1:{}\x07", b64_encode(b"\x89PNG\r\n\x1a\n12345678"));
            let stress = b"\x1b]999;unknown\x07\x1b[0;0H\x1b[999;999f\x1b[99A\x1b[99B\x1b[99C\x1b[99D\x1b[99E\x1b[99F\x1b[99G\x1b[99d\x1b[99I\x1b[99Z\x1b[99@\x1b[99P\x1b[99X\x1b[99L\x1b[99M\x1b[99S\x1b[99T\x1b[2J\x1b[3J\x1b[99K\x1b[99J\x1b[?9999h\x1b[?9999lZ\x1b[99b";
            feed_all(&mut res2, &[stress, png.as_bytes()]);
            res2.flush_pending_osc1337_images_inline();
            assert!(!res2.snapshot().inline_images.is_empty());

            let mut gx = grid(10, 40);
            feed(&mut gx, "\x1b[38;5;42;48;5;17m\x1b]8;;file:///tmp/a.rs\x07a.rs:12\x1b]8;;\x07中文".as_bytes());
            eq(gx.extract_link_at_grid_cell(0, 1).as_deref(), Some("file:///tmp/a.rs#L12"));
            let a0 = gx.first_visible_abs_line();
            assert!(gx.extract_text_abs_range((a0, 8), (a0, 10)).contains('中'));
            assert!(!gx.snapshot_history_flat(10).encode_ansi().is_empty());
            feed(&mut gx, b"\x1b[?25l\x1b[2;1H\x1b[7mA\x1b[0m\x1b[3;1H\x1b[7mB\x1b[0m");
            assert!(gx.detect_live_software_cursor().is_none());
            gx.recover_after_parse_panic();
        };

        #[test]
        fn prefork_pty_spawn_and_executable_resolution() => {
            for (prog, path, exp) in [("sh", "/usr/bin:/bin", "/bin/sh"), ("/bin/zsh", "/usr/bin:/bin", "/bin/zsh"), ("missing_bin_xyz_99", "/nonexistent", "missing_bin_xyz_99")] {
                eq(pty::resolve_executable_before_fork(prog, Some(path)).as_str(), exp);
            }
            let (args, env) = (["-c".into(), "printf 'PREFORK_OK:%s:%s\\n' \"$TERM_PROGRAM\" \"$TEST_K\"".into()], [("TEST_K".into(), "yes".into())]);
            let pty = PtyTerminal::spawn_with_waker_and_history("sh", &args, std::path::Path::new("/tmp"), &env, 12, 80, None, Some(b"seeded\r\n"), Some("div"), false).unwrap();
            let dl = Instant::now() + Duration::from_secs(3);
            while Instant::now() < dl {
                ret!(pty.snapshot().plain_lines.iter().any(|l| l.contains("PREFORK_OK:SnailDock:yes")));
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("missing prefork output: {:?}", pty.snapshot().plain_lines);
        };

        #[test]
        fn osc52_clipboard_and_tui_inverse_selection_extraction() => {
            let mut g = grid(12, 60);
            // BEL and ST OSC 52 writes, >8KB payload, and security ignore on "?" read query
            feed(&mut g, b"\x1b]52;c;SGVsbG8gQ29kZXg=\x07");
            eq(g.take_pending_osc52_clipboard().as_deref(), Some("Hello Codex"));
            eq(g.take_pending_osc52_clipboard(), None);
            let big = "代码规模测试 Line\n".repeat(700);
            let big_seq = format!("\x1b]52;;{}\x1b\\", b64_encode(big.as_bytes()));
            feed(&mut g, big_seq.as_bytes());
            eq(g.take_pending_osc52_clipboard().as_deref(), Some(big.as_str()));
            feed(&mut g, b"\x1b]52;c;?\x07");
            eq(g.take_pending_osc52_clipboard(), None);

            // Headless daemon grid must never retain OSC 52 clipboard buffers
            let mut hg = grid(12, 60);
            hg.headless = true;
            feed(&mut hg, big_seq.as_bytes());
            eq(hg.take_pending_osc52_clipboard(), None);

            // TUI inverse-video selection extraction (Codex ?1003h mode)
            feed(&mut g, b"\x1b[?1049h\x1b[?1003h\x1b[2J");
            // Single-cell space block cursor must be ignored
            feed(&mut g, b"\x1b[10;3H\x1b[7m \x1b[27m");
            eq(g.extract_tui_inverse_selection(), None);
            // Full-width bottom status bar must be ignored
            let bar = " ".repeat(60);
            feed(&mut g, format!("\x1b[10;3H \x1b[12;1H\x1b[7m{bar}\x1b[27m").as_bytes());
            eq(g.extract_tui_inverse_selection(), None);
            // Multi-row Codex inverse selection with Chinese + trailing space + footer hint
            feed(
                &mut g,
                "\x1b[2J\x1b[2;6H\x1b[7mOpenAI Codex (v0.180.0) \x1b[3;1H     代码规模\x1b[10;1H\x1b[27m› Ask Codex\x1b[12;3H⌃c copy".as_bytes(),
            );
            eq(
                g.extract_tui_inverse_selection().as_deref(),
                Some("OpenAI Codex (v0.180.0)\n     代码规模"),
            );
            // Disabled when mouse_tracking == 0 (host owns selection instead)
            feed(&mut g, b"\x1b[?1003l");
            eq(g.extract_tui_inverse_selection(), None);
        };
    }
}
