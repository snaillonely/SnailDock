use std::path::{Path, PathBuf};

pub use snaildock_terminal::detect_visible_links_with_softwrap;
use snaildock_terminal::{percent_decode, split_trailing_line_range, LOCAL_PATH_PREFIXES};

use crate::ui_kit::pick;

const TRIM_END: [char; 10] = ['.', ',', ';', '。', '，', '；', '）', '】', '」', '』'];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedTerminalLink {
    Url(String),
    LocalPath {
        path: PathBuf,
        line_range: Option<(usize, usize)>,
    },
}

/// Returns `true` for regular files that SnailDock's Project Deck can preview directly.
pub fn is_previewable_local_file(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str());
    let low = ext.map(str::to_ascii_lowercase);
    path.is_file() && !matches!(low.as_deref(), Some("dmg" | "pkg" | "mpkg" | "app"))
}

fn resolve_local(raw: &str, cwd: &str, root: &str) -> Option<PathBuf> {
    let ok = |p: PathBuf| p.exists().then_some(p);
    match raw {
        "" => None,
        s if s.starts_with('/') => ok(s.into()),
        "~" => ok(dirs::home_dir()?),
        s if s.starts_with("~/") => ok(dirs::home_dir()?.join(&s[2..])),
        _ => {
            let bases = [cwd, pick(root == cwd, "", root)];
            let hit = bases.into_iter().filter(|b| !b.is_empty());
            if let Some(p) = hit.map(|b| Path::new(b).join(raw)).find_map(ok) {
                return Some(p);
            }
            let dot = raw.starts_with('.') && !raw.starts_with("./") && !raw.starts_with("../");
            dot.then(|| ok(dirs::home_dir()?.join(raw))).flatten()
        }
    }
}

/// Resolve a clicked terminal token (OSC 8 URI, URL, `.app` bundle, directory, or file[:line]).
pub fn resolve_terminal_link(
    token: &str,
    cwd: &str,
    project_root: &str,
) -> Option<ResolvedTerminalLink> {
    use ResolvedTerminalLink::{LocalPath, Url};
    let t = token.trim().trim_end_matches(TRIM_END);
    if t.is_empty() {
        return None;
    }
    for sc in ["https://", "http://", "mailto:"] {
        if let Some(i) = t.find(sc).filter(|&i| t.len() - i > sc.len()) {
            return Some(Url(t[i..].into()));
        }
    }
    if t.starts_with("www.") && t[4..].contains('.') {
        return Some(Url(format!("https://{t}")));
    }
    let norm = if let Some(pos) = t.find("file://") {
        let a = &t[pos + 7..];
        let p = pick(a.starts_with('/'), a, a.find('/').map_or(a, |i| &a[i..]));
        percent_decode(p)
    } else {
        let s = t.strip_prefix('@').unwrap_or(t);
        let p = LOCAL_PATH_PREFIXES.iter().find_map(|a| s.find(a));
        let i = p.filter(|&i| i > 0 && !s[..i].is_ascii());
        i.map_or(s, |i| &s[i..]).replace("\\ ", " ")
    };
    let hit = resolve_local(&norm, cwd, project_root)
        .map(|p| (p, None))
        .or_else(|| {
            let (s, lr) = split_trailing_line_range(&norm);
            (s != norm)
                .then(|| resolve_local(s, cwd, project_root))
                .flatten()
                .map(|p| (p, lr))
        });
    hit.map(|(path, line_range)| LocalPath { path, line_range })
}

#[cfg(test)]
mod tests {
    use super::ResolvedTerminalLink::{LocalPath, Url};
    use super::*;

    #[test]
    fn resolve_terminal_link_handles_apps_dirs_files_file_urls_and_web_urls() {
        let urls = [
            ("https://example.com/a?b=1", "https://example.com/a?b=1"),
            (
                "请访问https://github.com/rust-lang/rust。",
                "https://github.com/rust-lang/rust",
            ),
            ("www.apple.com/mac,", "https://www.apple.com/mac"),
        ];
        for (raw, exp) in urls {
            assert_eq!(resolve_terminal_link(raw, "", ""), Some(Url(exp.into())));
        }
        let tmp = std::env::temp_dir().join(format!("snaildock-link-test-{}", std::process::id()));
        let (app, code) = (tmp.join("Demo App.app"), tmp.join("sample.rs"));
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(&code, "fn main() {}\n").unwrap();
        assert!(!is_previewable_local_file(&app) && is_previewable_local_file(&code));
        let (cwd, a) = (tmp.to_str().unwrap(), app.to_str().unwrap());
        let fu = format!("file://{}", a.replace(' ', "%20"));
        let esc = a.replace(' ', "\\ ");
        let ff = format!("file://{}#L10-L25", code.to_str().unwrap());
        type LinkCase<'a> = (
            &'a str,
            &'a str,
            &'a str,
            &'a PathBuf,
            Option<(usize, usize)>,
        );
        let cases: [LinkCase<'_>; 7] = [
            (a, "", "", &app, None),
            (&fu, "", "", &app, None),
            (&esc, "", "", &app, None),
            ("sample.rs:15-118", cwd, "", &code, Some((15, 118))),
            ("sample.rs:42:10", cwd, "", &code, Some((42, 42))),
            ("@sample.rs#L42", "", cwd, &code, Some((42, 42))),
            (&ff, "", "", &code, Some((10, 25))),
        ];
        for (raw, c, p, path, lr) in cases {
            let exp = Some(LocalPath {
                path: path.clone(),
                line_range: lr,
            });
            assert_eq!(resolve_terminal_link(raw, c, p), exp);
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
