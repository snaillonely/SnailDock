use gpui::KeyDownEvent;

use crate::ui_kit::pick;

const NAV_KEYS: [&str; 6] = ["up", "down", "right", "left", "home", "end"];
const F5_12: [u8; 8] = [15, 17, 18, 19, 20, 21, 23, 24];

/// Encode special/control/navigation/modified `KeyDownEvent`s into VT/xterm byte sequences.
pub fn encode_special_terminal_key_event(
    ev: &KeyDownEvent,
    app_cursor_keys: bool,
) -> Option<Vec<u8>> {
    let m = &ev.keystroke.modifiers;
    if m.platform {
        return None;
    }
    let (key, shift, alt, ctrl) = (ev.keystroke.key.as_str(), m.shift, m.alt, m.control);
    if alt && !ctrl {
        match key {
            "left" if !shift => return Some(b"\x1bb".into()),
            "right" if !shift => return Some(b"\x1bf".into()),
            "backspace" => return Some(vec![0x1b, 0x7f]),
            "d" | "D" if !shift => return Some(b"\x1bd".into()),
            k if k.len() == 1 => {
                let b = k.as_bytes()[0];
                return Some(vec![0x1b, pick(shift, b.to_ascii_uppercase(), b)]);
            }
            _ => {}
        }
    }
    if key == "enter" {
        return Some(pick(shift || alt, &b"\x1b\r"[..], &b"\r"[..]).into());
    }
    if ctrl && key.len() == 1 {
        let b = key.as_bytes()[0].to_ascii_lowercase();
        if matches!(b, b'a'..=b'z' | b' ' | b'@' | b'['..=b'_' | b'/') {
            return Some(vec![pick(b == b'/', 0x1f, b & 0x1f)]);
        }
    }
    let mp = 1 + u8::from(shift) + u8::from(alt) * 2 + u8::from(ctrl) * 4;
    if let Some(i) = NAV_KEYS.iter().position(|&k| k == key) {
        let (ch, pfx) = (
            b"ABCDHF"[i] as char,
            pick(app_cursor_keys, "\x1bO", "\x1b["),
        );
        return Some(pick(mp > 1, format!("\x1b[1;{mp}{ch}"), format!("{pfx}{ch}")).into());
    }
    match key {
        "backspace" => Some(vec![0x7f]),
        "escape" => Some(vec![0x1b]),
        "pageup" => Some(b"\x1b[5~".into()),
        "pagedown" => Some(b"\x1b[6~".into()),
        "tab" => Some(pick(shift, &b"\x1b[Z"[..], &b"\t"[..]).into()),
        "delete" => Some(pick(mp > 1, format!("\x1b[3;{mp}~"), "\x1b[3~".to_string()).into()),
        _ => {
            let s = key.strip_prefix('f').filter(|s| !s.starts_with('0'))?;
            match s.parse::<usize>().ok()? {
                n @ 1..=4 => Some(vec![0x1b, b'O', b'O' + n as u8]),
                n @ 5..=12 => Some(format!("\x1b[{}~", F5_12[n - 5]).into()),
                _ => None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Keystroke, Modifiers};

    fn ev(key: &str, shift: bool, alt: bool, control: bool, platform: bool) -> KeyDownEvent {
        KeyDownEvent {
            keystroke: Keystroke {
                modifiers: Modifiers {
                    control,
                    alt,
                    shift,
                    platform,
                    function: false,
                },
                key: key.to_string(),
                key_char: None,
            },
            is_held: false,
        }
    }

    #[test]
    fn encodes_terminal_special_meta_ctrl_nav_and_function_keys() {
        // Platform (Cmd) shortcuts must pass through to app bindings
        assert_eq!(
            encode_special_terminal_key_event(&ev("c", false, false, false, true), false),
            None
        );
        // Option/Alt-as-Meta word navigation & ASCII
        assert_eq!(
            encode_special_terminal_key_event(&ev("left", false, true, false, false), false),
            Some(b"\x1bb".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("right", false, true, false, false), false),
            Some(b"\x1bf".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("backspace", false, true, false, false), false),
            Some(vec![0x1b, 0x7f])
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("d", false, true, false, false), false),
            Some(b"\x1bd".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("a", false, true, false, false), false),
            Some(b"\x1ba".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("a", true, true, false, false), false),
            Some(b"\x1bA".to_vec())
        );
        // Enter variants
        assert_eq!(
            encode_special_terminal_key_event(&ev("enter", false, false, false, false), false),
            Some(b"\r".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("enter", true, false, false, false), false),
            Some(b"\x1b\r".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("enter", false, true, false, false), false),
            Some(b"\x1b\r".to_vec())
        );
        // Control characters
        assert_eq!(
            encode_special_terminal_key_event(&ev("a", false, false, true, false), false),
            Some(vec![0x01])
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("c", false, false, true, false), false),
            Some(vec![0x03])
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("/", false, false, true, false), false),
            Some(vec![0x1f])
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("[", false, false, true, false), false),
            Some(vec![0x1b])
        );
        // Navigation normal vs application cursor mode + modifiers
        assert_eq!(
            encode_special_terminal_key_event(&ev("up", false, false, false, false), false),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("up", false, false, false, false), true),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("up", true, false, false, false), false),
            Some(b"\x1b[1;2A".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("right", false, false, true, false), false),
            Some(b"\x1b[1;5C".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("home", false, false, false, false), false),
            Some(b"\x1b[H".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("end", false, false, false, false), true),
            Some(b"\x1bOF".to_vec())
        );
        // Editing / paging / tab
        assert_eq!(
            encode_special_terminal_key_event(&ev("backspace", false, false, false, false), false),
            Some(vec![0x7f])
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("escape", false, false, false, false), false),
            Some(vec![0x1b])
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("pageup", false, false, false, false), false),
            Some(b"\x1b[5~".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("pagedown", false, false, false, false), false),
            Some(b"\x1b[6~".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("tab", false, false, false, false), false),
            Some(b"\t".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("tab", true, false, false, false), false),
            Some(b"\x1b[Z".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("delete", false, false, false, false), false),
            Some(b"\x1b[3~".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("delete", true, false, false, false), false),
            Some(b"\x1b[3;2~".to_vec())
        );
        // Function keys F1-F12 and invalid F-keys
        assert_eq!(
            encode_special_terminal_key_event(&ev("f1", false, false, false, false), false),
            Some(b"\x1bOP".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("f4", false, false, false, false), false),
            Some(b"\x1bOS".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("f5", false, false, false, false), false),
            Some(b"\x1b[15~".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("f12", false, false, false, false), false),
            Some(b"\x1b[24~".to_vec())
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("f0", false, false, false, false), false),
            None
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("f01", false, false, false, false), false),
            None
        );
        assert_eq!(
            encode_special_terminal_key_event(&ev("f13", false, false, false, false), false),
            None
        );
    }
}
