use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn is_allowed_synthetic_user_segment(seg: &str) -> bool {
    seg.starts_with("SYNTH_")
        || matches!(
            seg,
            ""
                | "..."
                | "<user>"
                | "<username>"
                | "<REDACTED_USER>"
                | "Shared"
                | "a"
                | "a b"
                | "a%20b"
                | "a&b"
                | "alice"
                | "bob"
                | "demo"
                | "dev"
                | "example"
                | "runner"
                | "test"
                | "u"
                | "user"
                | "username"
                | "x"
        )
}

fn extract_user_segments_from_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    for prefix in ["/Users/", "/home/"] {
        let mut rest = line;
        while let Some(idx) = rest.find(prefix) {
            let after = &rest[idx + prefix.len()..];
            let end = after
                .find(|c: char| {
                    matches!(
                        c,
                        '/' | '\\'
                            | '|'
                            | '?'
                            | '#'
                            | '"'
                            | '\''
                            | '`'
                            | ')'
                            | ']'
                            | '}'
                            | '>'
                            | ','
                            | ';'
                            | '\r'
                            | '\n'
                    )
                })
                .unwrap_or(after.len());
            let seg = after[..end].trim();
            out.push(seg.to_string());
            rest = &after[end..];
        }
    }
    for slug_prefix in ["-Users-", "-home-"] {
        let mut rest = line;
        while let Some(idx) = rest.find(slug_prefix) {
            let after = &rest[idx + slug_prefix.len()..];
            let end = after
                .find(|c: char| {
                    matches!(
                        c,
                        '-' | '/'
                            | '\\'
                            | '|'
                            | '"'
                            | '\''
                            | '`'
                            | ')'
                            | ']'
                            | '}'
                            | ' '
                            | '\r'
                            | '\n'
                    )
                })
                .unwrap_or(after.len());
            let seg = after[..end].trim();
            out.push(seg.to_string());
            rest = &after[end..];
        }
    }
    out
}

#[test]
fn s03_tracked_files_contain_only_generic_synthetic_user_directory_examples() {
    assert!(!is_allowed_synthetic_user_segment("personal_real_name_probe"));
    assert!(is_allowed_synthetic_user_segment("dev"));
    assert!(is_allowed_synthetic_user_segment("a%20b"));

    let root = repo_root();
    let ls = Command::new("git")
        .current_dir(&root)
        .args(["ls-files"])
        .output()
        .unwrap();
    assert!(ls.status.success());
    let files = String::from_utf8(ls.stdout).unwrap();

    let mut violations = Vec::new();
    for rel in files.lines() {
        // Vendored upstream GPUI crate is third-party Apache-2.0 source audited separately under S09.
        if rel.starts_with("vendor/") {
            continue;
        }
        let full = root.join(rel);
        let Ok(bytes) = fs::read(&full) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        for (line_idx, line) in text.lines().enumerate() {
            for seg in extract_user_segments_from_line(line) {
                if !is_allowed_synthetic_user_segment(&seg) {
                    // Never print the raw segment in failure output so logs stay redacted!
                    violations.push(format!(
                        "{}:{} (non-generic user directory segment, len={})",
                        rel,
                        line_idx + 1,
                        seg.len()
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "tracked non-vendor files must use generic synthetic user segments only; redacted hits: {:?}",
        violations
    );
}
