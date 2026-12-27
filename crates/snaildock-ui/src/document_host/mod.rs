//! Host adapter layer connecting the five native document workbench crates
//! (`snaildock-document`, `snaildock-code`, `snaildock-code-gpui`, `snaildock-markdown`,
//! `snaildock-markdown-gpui`) to `snaildock-ui`'s three window hosts.

pub mod file_bridge;
pub mod handoff;
pub mod lsp_broker;
pub mod router;
pub mod session_store;

use snaildock_code_gpui::CodeTheme;
use snaildock_domain::Settings;
use snaildock_markdown_gpui::MarkdownTheme;

use crate::theme::ThemePalette;

pub use file_bridge::{
    fit_image_size, invalidate_image_dimensions_cache, read_image_dimensions,
    read_image_dimensions_and_size, FileSaveError,
};
#[cfg(test)]
pub(crate) use file_bridge::fit_markdown_image_size;
pub use handoff::{
    apply_restored_handoff_to_session_with_conflict_root, char_offset_to_utf8_byte,
    extract_window_handoff, utf8_byte_to_char_offset, write_conflict_copy_file,
    RestoredConflictCopy, RestoredHandoffDocument,
};
pub use lsp_broker::LspBroker;
pub use router::{
    handle_markdown_action, render_workbench_bars, render_workbench_body,
    render_workbench_status_bar, DocumentWorkbench, WorkbenchJumpOutcome, WorkbenchKind,
};
pub use session_store::{DocumentSessionStore, SessionKey};

pub const WORKBENCH_MONO_FONT: &str = "MesloLGS NF";
pub const WORKBENCH_MD_BODY_FONT_SIZE: f32 = 13.5;

pub fn code_theme_from_palette(pal: &ThemePalette, settings: &Settings) -> CodeTheme {
    let us = settings.ui_scale.max(0.75);
    let fs = (12.0 * us * settings.preview_font_scale.clamp(0.80, 1.50)).clamp(9.5, 26.0);
    let mono = if settings.font_family.trim().is_empty() {
        WORKBENCH_MONO_FONT
    } else {
        settings.font_family.as_str()
    };
    CodeTheme::from_palette_rgb(
        pal.is_light(),
        pal.window_bg,
        pal.drawer_bg,
        pal.topbar_bg,
        pal.card_bg,
        pal.row_hover_bg,
        pal.row_active_bg,
        pal.border_subtle,
        pal.border_active,
        pal.text_primary,
        pal.text_secondary,
        pal.text_muted,
        pal.accent,
        pal.ready,
        pal.warning,
        pal.danger,
        pal.purple,
        pal.cyan,
        pal.info,
        mono.to_string(),
        fs,
        us,
    )
}

pub fn markdown_theme_from_palette(pal: &ThemePalette, settings: &Settings) -> MarkdownTheme {
    let mono = if settings.font_family.trim().is_empty() {
        WORKBENCH_MONO_FONT
    } else {
        settings.font_family.as_str()
    };
    MarkdownTheme::from_palette_rgb(
        pal.is_light(),
        pal.window_bg,
        pal.drawer_bg,
        pal.topbar_bg,
        pal.card_bg,
        pal.row_hover_bg,
        pal.row_active_bg,
        pal.border_subtle,
        pal.border_active,
        pal.text_primary,
        pal.text_secondary,
        pal.text_muted,
        pal.accent,
        pal.ready,
        pal.warning,
        pal.danger,
        pal.purple,
        pal.cyan,
        pal.info,
        mono.to_string(),
        settings.ui_scale.max(0.75),
        settings.preview_font_scale.clamp(0.80, 1.50),
    )
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use snaildock_code::{shared_code_engine, LanguageId, NavigationConfidence, SemanticStatus};
    use snaildock_document::{
        CancellationToken, DocumentId, DocumentScope, EditTransaction, ResourceBudget, Revision,
        SourceSelection, SourceSnapshot, TrustScope, ViewId,
    };
    use snaildock_domain::{
        DeckDraftSnapshot, HandoffEnvelope, SECTION_DECK_DRAFTS, SECTION_DOCUMENT_WORKBENCH_V2,
    };
    use snaildock_runtime::FilePreviewKind;

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let d = std::env::temp_dir().join(format!(
            "snaildock_dochost_{tag}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn multi_view_shared_session_and_worktree_isolation() {
        let root_a = temp_dir("wt_a");
        let root_b = temp_dir("wt_b");
        let file_a = root_a.join("lib.rs");
        let file_b = root_b.join("lib.rs");
        fs::write(&file_a, "fn alpha() {}\n").unwrap();
        fs::write(&file_b, "fn beta() {}\n").unwrap();

        let store = DocumentSessionStore::new(ResourceBudget::default());
        let v1 = ViewId::next();
        let v2 = ViewId::next();
        let v3 = ViewId::next();

        // Two views opening the same file in the same workspace share ONE DocumentSession!
        let a1 = store.open_or_attach(v1, &file_a, Some(&root_a), TrustScope::Trusted, "TRUNC");
        let a2 = store.open_or_attach(v2, &file_a, Some(&root_a), TrustScope::Trusted, "TRUNC");
        assert!(std::sync::Arc::ptr_eq(&a1.session, &a2.session));
        assert_eq!(store.attached_view_count(&a1.key), 2);

        // Editing via view 1 immediately updates the shared session seen by view 2!
        {
            let mut g = a1.session.lock();
            let rev = g.revision();
            g.apply_transaction(EditTransaction::replace_all(
                rev,
                14,
                "fn alpha_edited() {}\n",
                "test",
            ))
            .unwrap();
        }
        assert_eq!(
            a2.session.lock().current.text.as_str(),
            "fn alpha_edited() {}\n"
        );
        assert!(a2.session.lock().is_dirty());

        // Different worktree gets a completely isolated session!
        let b1 = store.open_or_attach(v3, &file_b, Some(&root_b), TrustScope::Trusted, "TRUNC");
        assert!(!std::sync::Arc::ptr_eq(&a1.session, &b1.session));
        assert_eq!(b1.session.lock().current.text.as_str(), "fn beta() {}\n");

        // Atomic save + external conflict verification via file_bridge!
        let (disk, _) =
            file_bridge::save_session_atomic(&mut a1.session.lock(), &a1.alias_lock, false)
                .unwrap();
        assert_eq!(
            fs::read_to_string(&file_a).unwrap(),
            "fn alpha_edited() {}\n"
        );
        assert!(!a1.session.lock().is_dirty());
        assert_eq!(a1.session.lock().disk_base, Some(disk));

        // External write on disk -> next dirty save must reject with ExternalConflict!
        fs::write(&file_a, "fn externally_modified() {}\n").unwrap();
        {
            let mut g = a1.session.lock();
            let rev = g.revision();
            let len = g.current.byte_len();
            g.apply_transaction(EditTransaction::replace_all(
                rev,
                len,
                "fn local_unsaved() {}\n",
                "test",
            ))
            .unwrap();
        }
        let err = file_bridge::save_session_atomic(&mut a1.session.lock(), &a1.alias_lock, false)
            .unwrap_err();
        assert_eq!(err, FileSaveError::ExternalConflict);
        assert!(a1.session.lock().has_conflict());

        store.detach_view(&a1.key, v1);
        store.detach_view(&a2.key, v2);
        store.detach_view(&b1.key, v3);
        let _ = fs::remove_dir_all(&root_a);
        let _ = fs::remove_dir_all(&root_b);
    }

    #[test]
    fn handoff_v2_and_legacy_old_to_new_cursor_conversion() {
        let mut legacy_env = HandoffEnvelope::default();
        let legacy = DeckDraftSnapshot {
            window_id: 9,
            file_path: "/tmp/cjk.md".into(),
            unsaved_content: "你好世界\n# 标题".into(),
            cursor_offset: 3, // "你好世" -> 9 UTF-8 bytes
            scroll_y: 12.0,
        };
        legacy_env
            .put_section(SECTION_DECK_DRAFTS, &vec![legacy])
            .unwrap();
        let restored = extract_window_handoff(&legacy_env, 9).unwrap();
        assert_eq!(restored.cursor_byte, 9);
        assert_eq!(utf8_byte_to_char_offset("你好世界\n# 标题", 9), 3);

        let sess = handoff::make_test_session("/tmp/cjk.md", "orig", Some("你好世界\n# 标题"));
        let (leg_opt, v2_opt) = handoff::build_handoff_payloads(
            9,
            Some(&sess),
            "split",
            SourceSelection::new(3, 9),
            9,
            12.0,
            true,
            false,
            true,
            None,
            vec![4],
        );
        let leg = leg_opt.unwrap();
        let v2 = v2_opt.unwrap();
        assert_eq!(leg.cursor_offset, 3);
        let mut env = HandoffEnvelope::default();
        env.put_section(SECTION_DECK_DRAFTS, &vec![leg]).unwrap();
        env.put_section(SECTION_DOCUMENT_WORKBENCH_V2, &v2).unwrap();
        let dec = extract_window_handoff(&env, 9).unwrap();
        assert_eq!(dec.cursor_byte, 9);
        assert_eq!(dec.selection_anchor_byte, Some(3));
        assert_eq!(dec.view_mode.as_deref(), Some("split"));
        assert_eq!(dec.folded_lines, vec![4]);
    }

    #[test]
    fn lsp_broker_refuses_untrusted_workspace_and_json_lossless_pretty_apply_undo() {
        let dir = temp_dir("lsp_trust");
        let rs_file = dir.join("main.rs");
        let code = "fn helper_target() -> i32 { 42 }\nfn main() { let _ = helper_target(); }\n";
        fs::write(&rs_file, code).unwrap();

        let snap = SourceSnapshot::from_utf8(
            DocumentId::next(),
            DocumentScope::workspace("demo", dir.clone(), None, TrustScope::Untrusted),
            Revision::INITIAL,
            code,
        );

        let budget = ResourceBudget::default();
        let cancel = CancellationToken::new();
        let anal = shared_code_engine().analyze(&snap, LanguageId::Rust, budget, &cancel);
        let call_offset = code.rfind("helper_target").unwrap();

        let broker = LspBroker::new();
        let (targets, status) = broker.goto_definition(
            &snap,
            &rs_file,
            &LanguageId::Rust,
            &anal,
            call_offset,
            &cancel,
        );
        assert_eq!(status, SemanticStatus::UntrustedWorkspace);
        assert_eq!(
            broker.active_server_count(),
            0,
            "untrusted workspace MUST NOT spawn any LSP"
        );
        assert!(!targets.is_empty());
        assert_eq!(targets[0].confidence, NavigationConfidence::SyntaxCandidate);
        assert_eq!(targets[0].line, 0);

        // Also test workbench JSON lossless pretty preview + explicit apply + undo!
        let json_file = dir.join("data.json");
        let raw_json = "{\"big\":9007199254740993,\"neg\":-0,\"k\":1,\"k\":2}";
        fs::write(&json_file, raw_json).unwrap();
        let mut wb = DocumentWorkbench::new();
        assert!(wb.open_file(
            &json_file,
            Some(&dir),
            FilePreviewKind::Json,
            TrustScope::Untrusted,
            "TRUNC",
            false,
            900.0
        ));
        assert!(!wb.is_dirty());
        assert_eq!(fs::read_to_string(&json_file).unwrap(), raw_json);
        let msg = wb.apply_json_pretty_to_draft(900.0).unwrap();
        assert!(msg.contains("草稿"));
        assert!(wb.is_dirty());
        assert_eq!(fs::read_to_string(&json_file).unwrap(), raw_json);
        let formatted = wb.current_text_string();
        assert!(formatted.contains("9007199254740993"));
        assert!(formatted.contains("-0"));
        assert_eq!(formatted.matches("\"k\"").count(), 2);
        assert!(wb.undo(900.0));
        assert_eq!(wb.current_text_string(), raw_json);
        assert!(!wb.is_dirty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lsp_broker_real_clangd_handshake_when_installed() {
        if LspBroker::discover_server_binary(&LanguageId::Cpp).is_none() {
            return;
        }
        let dir = temp_dir("lsp_clangd");
        let cpp = dir.join("sample.cpp");
        let src =
            "int add_numbers(int a, int b) { return a + b; }\nint main() { return add_numbers(1, 2); }\n";
        fs::write(&cpp, src).unwrap();

        let snap = SourceSnapshot::from_utf8(
            DocumentId::next(),
            DocumentScope::workspace("demo", dir.clone(), None, TrustScope::Trusted),
            Revision::INITIAL,
            src,
        );
        let budget = ResourceBudget::default();
        let cancel = CancellationToken::new();
        let anal = shared_code_engine().analyze(&snap, LanguageId::Cpp, budget, &cancel);
        let call_offset = src.rfind("add_numbers").unwrap();

        let broker = LspBroker::new();
        let (targets, status) =
            broker.goto_definition(&snap, &cpp, &LanguageId::Cpp, &anal, call_offset, &cancel);
        assert!(!targets.is_empty());
        assert_eq!(targets[0].line, 0);
        assert!(
            matches!(
                status,
                SemanticStatus::Ready { .. } | SemanticStatus::Failed(_)
            ),
            "unexpected status: {status:?}"
        );
        broker.shutdown_all();
        assert_eq!(broker.active_server_count(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn doc_002_async_save_rev_n_while_editing_rev_n_plus_1_hardlink_symlink_alias_and_save_as() {
        let dir = temp_dir("doc002");
        let orig = dir.join("doc.json");
        let raw_json = "{\"a\":1,\"b\":2}";
        fs::write(&orig, raw_json).unwrap();

        // Hardlink + symlink MUST share the exact same physical alias lock!
        let hard = dir.join("doc_hard.json");
        fs::hard_link(&orig, &hard).unwrap();
        #[cfg(unix)]
        let sym = {
            let s = dir.join("doc_sym.json");
            std::os::unix::fs::symlink(&orig, &s).unwrap();
            s
        };

        let store = DocumentSessionStore::new(ResourceBudget::default());
        let lock_orig = store.alias_lock_for_path(&orig);
        let lock_hard = store.alias_lock_for_path(&hard);
        assert!(std::sync::Arc::ptr_eq(&lock_orig, &lock_hard));
        #[cfg(unix)]
        {
            let lock_sym = store.alias_lock_for_path(&sym);
            assert!(std::sync::Arc::ptr_eq(&lock_orig, &lock_sym));
        }

        // Open JSON in DocumentWorkbench: default tab MUST be Raw (Doc 05 §7.1), hardlink warning true!
        let mut wb = DocumentWorkbench::new();
        assert!(wb.open_file(
            &orig,
            Some(&dir),
            FilePreviewKind::Json,
            TrustScope::Untrusted,
            "TRUNC",
            false,
            900.0,
        ));
        assert!(wb.hardlink_warning);
        assert_eq!(
            wb.code_surface.as_ref().unwrap().json_tab,
            snaildock_code_gpui::JsonViewTab::Raw
        );

        // Save rev N while concurrently applying edit N+1 -> confirm rev N keeps session dirty!
        let sess_arc = wb.session.clone().unwrap();
        {
            let mut g = sess_arc.lock();
            let rev1 = g.revision();
            g.apply_transaction(EditTransaction::replace_all(
                rev1,
                raw_json.len(),
                "{\"a\":10,\"b\":2}",
                "edit_n",
            ))
            .unwrap();
            let (op_id, saving_rev, snap_n) = g.begin_save(false).unwrap();
            assert!(g.is_saving());
            // Concurrent edit N+1 while save of rev N is in flight!
            g.apply_transaction(EditTransaction::replace_all(
                saving_rev,
                snap_n.byte_len(),
                "{\"a\":10,\"b\":20}",
                "edit_n_plus_1",
            ))
            .unwrap();
            let disk_n = snaildock_document::DiskVersion {
                mtime_ns: 999,
                byte_len: snap_n.byte_len() as u64,
                digest: snaildock_document::ContentDigest::from_bytes(
                    snap_n.text.as_str().as_bytes(),
                ),
                physical_alias: None,
            };
            assert_eq!(
                g.confirm_save(op_id, disk_n),
                snaildock_document::SaveConfirmOutcome::ConfirmedStillDirty
            );
            assert!(
                g.is_dirty(),
                "saving rev N while rev N+1 exists MUST NOT clear dirty state!"
            );
            assert_eq!(g.last_confirmed_save_op(), Some(op_id));
        }

        // Save Pretty As creates sibling without modifying original file!
        let pretty_copy = wb.save_pretty_json_as().unwrap();
        assert!(pretty_copy.exists());
        assert_eq!(fs::read_to_string(&orig).unwrap(), raw_json);
        let copy_out = wb.save_as_copy("backup").unwrap();
        assert!(copy_out.exists());

        // Applying JSON Pretty when conflicted MUST fail cleanly without overwriting draft!
        {
            let mut g = sess_arc.lock();
            g.notify_external_deleted();
        }
        assert!(wb.has_conflict());
        assert!(wb.apply_json_pretty_to_draft(900.0).is_err());

        wb.detach_session();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hot_001_multi_window_handoff_v2_isolation_conflict_encoding_cameras_and_fold_keys() {
        let dir = temp_dir("hot001");
        let f1 = dir.join("win1.rs");
        let f2 = dir.join("win2.md");
        // Win1 uses UTF-8 BOM + CRLF!
        let mut raw_f1 = vec![0xEF, 0xBB, 0xBF];
        raw_f1.extend_from_slice(b"fn alpha() {\r\n    let x = 1;\r\n}\r\n");
        fs::write(&f1, &raw_f1).unwrap();
        fs::write(&f2, "# Doc Two\n\n```mermaid\nflowchart LR\n  A-->B\n```\n").unwrap();

        let mut wb1 = DocumentWorkbench::new();
        assert!(wb1.open_file(
            &f1,
            Some(&dir),
            FilePreviewKind::Code,
            TrustScope::Untrusted,
            "TRUNC",
            false,
            900.0,
        ));
        wb1.code_surface.as_mut().unwrap().fold_all();
        wb1.apply_session_edit(
            snaildock_document::SourceSpan::new(0, 0),
            "// draft\n",
            SourceSelection::caret(9),
            "edit1",
            900.0,
        )
        .unwrap();

        let mut wb2 = DocumentWorkbench::new();
        assert!(wb2.open_file(
            &f2,
            Some(&dir),
            FilePreviewKind::Markdown,
            TrustScope::Untrusted,
            "TRUNC",
            true,
            900.0,
        ));
        let diag_nid = wb2
            .markdown_view
            .as_ref()
            .unwrap()
            .doc
            .blocks
            .iter()
            .find(|b| matches!(b.kind, snaildock_markdown::BlockKind::Diagram(_)))
            .unwrap()
            .id;
        let diag_dig = snaildock_document::ContentDigest::from_bytes(b"flowchart LR\n  A-->B");
        wb2.markdown_view.as_mut().unwrap().diagram_cameras.insert(
            (diag_nid, diag_dig),
            snaildock_markdown_gpui::DiagramCamera {
                zoom: 1.6,
                show_source: true,
                fit_mode: false,
                pan_x: 40.0,
                pan_y: -20.0,
            },
        );

        let (leg1, v2_1) = wb1.export_handoff(101, crate::workspace::DeckPreviewMode::Edit, false);
        let (leg2, v2_2) =
            wb2.export_handoff(202, crate::workspace::DeckPreviewMode::Rendered, true);

        let mut combined = snaildock_domain::DocumentWorkbenchHandoffV2::default();
        for part in [v2_1.unwrap(), v2_2.unwrap()] {
            combined.sessions.extend(part.sessions);
            combined.views.extend(part.views);
        }
        let mut env = HandoffEnvelope::default();
        env.put_section(SECTION_DOCUMENT_WORKBENCH_V2, &combined)
            .unwrap();
        let legs: Vec<DeckDraftSnapshot> = [leg1, leg2].into_iter().flatten().collect();
        env.put_section(SECTION_DECK_DRAFTS, &legs).unwrap();

        // Multi-window isolation: window 999 MUST NOT steal window 101's draft!
        assert!(extract_window_handoff(&env, 999).is_none());
        let r1 = extract_window_handoff(&env, 101).unwrap();
        let r2 = extract_window_handoff(&env, 202).unwrap();
        assert_eq!(r1.path, fs::canonicalize(&f1).unwrap());
        assert!(r1.unsaved_content.as_deref().unwrap().starts_with("// draft"));
        assert!(!r1.folded_keys.is_empty());
        assert_eq!(
            r1.encoding.unwrap().encoding,
            snaildock_document::SourceEncoding::Utf8Bom
        );
        assert_eq!(
            r1.encoding.unwrap().newline,
            snaildock_document::NewlineStyle::Crlf
        );
        assert_eq!(r2.path, fs::canonicalize(&f2).unwrap());
        assert!(r2.unsaved_content.is_none());
        assert_eq!(r2.diagram_cameras.len(), 1);
        assert!((r2.diagram_cameras[0].zoom - 1.6).abs() < 0.01);

        // Per-window pending delivery: window 101 & window 202 each receive their envelope once!
        crate::remote_hooks::queue_apply_handoff_envelope(env);
        assert!(crate::remote_hooks::take_pending_handoff_for_window(101).is_some());
        assert!(crate::remote_hooks::take_pending_handoff_for_window(101).is_none());
        assert!(crate::remote_hooks::take_pending_handoff_for_window(202).is_some());

        // Simulate cold Worker v2 process: detach + evict session from store, then modify f1 on disk!
        let f1_key = wb1.session_key.clone().unwrap();
        wb1.detach_session();
        DocumentSessionStore::global().force_evict_session(&f1_key);
        fs::write(&f1, "fn changed_during_upgrade() {}\n").unwrap();
        let mut wb1_restored = DocumentWorkbench::new();
        assert!(wb1_restored.restore_handoff(
            &r1,
            FilePreviewKind::Code,
            TrustScope::Untrusted,
            "TRUNC",
            900.0,
        ));
        assert!(wb1_restored.is_dirty());
        assert!(
            wb1_restored.has_conflict(),
            "hot-upgrade restore MUST detect external disk modification against base_disk_version!"
        );
        assert_eq!(
            wb1_restored
                .code_surface
                .as_ref()
                .unwrap()
                .snapshot
                .encoding
                .encoding,
            snaildock_document::SourceEncoding::Utf8Bom
        );

        wb1_restored.detach_session();
        wb2.detach_session();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lsp_001_real_cross_file_clangd_semantic_definition_and_external_path_auth() {
        let Some((bin, _, name)) = LspBroker::discover_server_binary(&LanguageId::Cpp) else {
            eprintln!("[lsp_001] clangd NOT FOUND — skipped");
            return;
        };
        eprintln!("[lsp_001] running real {name} at {}", bin.display());
        let dir = temp_dir("lsp_clangd_xfile");
        let canon_dir = fs::canonicalize(&dir).unwrap();
        let header = canon_dir.join("math_helper.hpp");
        let main_cpp = canon_dir.join("main.cpp");
        fs::write(
            &header,
            "inline int multiply_values(int a, int b) { return a * b; }\n",
        )
        .unwrap();
        let main_src = "#include \"math_helper.hpp\"\nint main() { return multiply_values(6, 7); }\n";
        fs::write(&main_cpp, main_src).unwrap();
        let comp_db = serde_json::json!([{
            "directory": canon_dir.to_string_lossy(),
            "command": format!("clang++ -std=c++17 -c {}", main_cpp.display()),
            "file": main_cpp.to_string_lossy(),
        }]);
        fs::write(
            canon_dir.join("compile_commands.json"),
            serde_json::to_string_pretty(&comp_db).unwrap(),
        )
        .unwrap();

        let snap = SourceSnapshot::from_utf8(
            DocumentId::next(),
            DocumentScope::workspace("cpp_demo", canon_dir.clone(), None, TrustScope::Trusted),
            Revision::INITIAL,
            main_src,
        );
        let budget = ResourceBudget::default();
        let cancel = CancellationToken::new();
        let anal = shared_code_engine().analyze(&snap, LanguageId::Cpp, budget, &cancel);
        let call_offset = main_src.rfind("multiply_values").unwrap();

        let broker = LspBroker::new();
        let (targets, status) = broker.goto_definition(
            &snap,
            &main_cpp,
            &LanguageId::Cpp,
            &anal,
            call_offset,
            &cancel,
        );
        assert!(
            matches!(status, SemanticStatus::Ready { .. }),
            "expected Ready clangd status, got {status:?}"
        );
        assert!(
            !targets.is_empty(),
            "clangd must resolve cross-file definition in math_helper.hpp"
        );
        assert_eq!(targets[0].confidence, NavigationConfidence::SemanticLsp);
        assert_eq!(
            fs::canonicalize(&targets[0].path).unwrap(),
            fs::canonicalize(&header).unwrap()
        );
        assert_eq!(targets[0].line, 0);

        broker.did_save(&snap, &main_cpp, &LanguageId::Cpp);
        broker.did_close(&snap, &main_cpp, &LanguageId::Cpp);
        broker.shutdown_all();

        // External path authorization check: target outside workspace root requires explicit confirmation!
        let outside = temp_dir("lsp_outside");
        let outside_file = outside.join("ext.cpp");
        fs::write(&outside_file, "int ext() { return 1; }\n").unwrap();
        let mut wb = DocumentWorkbench::new();
        assert!(wb.open_file(
            &main_cpp,
            Some(&canon_dir),
            FilePreviewKind::Code,
            TrustScope::Trusted,
            "TRUNC",
            false,
            900.0,
        ));
        let ext_target = snaildock_code::NavigationTarget {
            path: outside_file.clone(),
            span: snaildock_document::SourceSpan::point(0),
            line: 0,
            col: 0,
            confidence: NavigationConfidence::SemanticLsp,
            label: None,
        };
        let out = wb.jump_to_navigation_target(&ext_target, false);
        assert!(matches!(
            out,
            WorkbenchJumpOutcome::ExternalPathNeedsApproval { .. }
        ));
        wb.detach_session();
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn lsp_001_real_cross_file_rust_analyzer_semantic_definition() {
        let Some((bin, _, name)) = LspBroker::discover_server_binary(&LanguageId::Rust) else {
            eprintln!("[lsp_001] rust-analyzer NOT FOUND — skipped");
            return;
        };
        eprintln!("[lsp_001] running real {name} at {}", bin.display());
        let dir = temp_dir("lsp_ra_xfile");
        let canon_dir = fs::canonicalize(&dir).unwrap();
        let src_dir = canon_dir.join("src");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(
            canon_dir.join("Cargo.toml"),
            "[package]\nname = \"ra_probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let helper_rs = src_dir.join("helper.rs");
        let lib_rs = src_dir.join("lib.rs");
        fs::write(&helper_rs, "pub fn compute_answer() -> i32 {\n    42\n}\n").unwrap();
        let lib_src = "pub mod helper;\npub fn run() -> i32 {\n    helper::compute_answer()\n}\n";
        fs::write(&lib_rs, lib_src).unwrap();

        let snap = SourceSnapshot::from_utf8(
            DocumentId::next(),
            DocumentScope::workspace("ra_probe", canon_dir.clone(), None, TrustScope::Trusted),
            Revision::INITIAL,
            lib_src,
        );
        let budget = ResourceBudget::default();
        let cancel = CancellationToken::new();
        let anal = shared_code_engine().analyze(&snap, LanguageId::Rust, budget, &cancel);
        let call_offset = lib_src.rfind("compute_answer").unwrap();

        let broker = LspBroker::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut last_targets = Vec::new();
        let mut last_status = SemanticStatus::Starting;
        while std::time::Instant::now() < deadline {
            let (targets, status) = broker.goto_definition(
                &snap,
                &lib_rs,
                &LanguageId::Rust,
                &anal,
                call_offset,
                &cancel,
            );
            last_status = status;
            if targets
                .iter()
                .any(|t| t.confidence == NavigationConfidence::SemanticLsp)
            {
                last_targets = targets;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
        broker.did_close(&snap, &lib_rs, &LanguageId::Rust);
        broker.shutdown_all();

        assert!(
            matches!(last_status, SemanticStatus::Ready { .. }),
            "expected Ready rust-analyzer status, got {last_status:?}"
        );
        assert!(
            !last_targets.is_empty(),
            "rust-analyzer must resolve cross-file definition in src/helper.rs (status={last_status:?})"
        );
        assert_eq!(last_targets[0].confidence, NavigationConfidence::SemanticLsp);
        assert_eq!(
            fs::canonicalize(&last_targets[0].path).unwrap(),
            fs::canonicalize(&helper_rs).unwrap()
        );
        assert_eq!(last_targets[0].line, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r06_two_worktrees_long_doc_draft_activity_and_external_disk_conflict_copy() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("r06-wt");
        let wt_a = dir.join("worktree-alpha");
        let wt_b = dir.join("worktree-beta");
        let conflict_dir = dir.join("document-conflicts");
        fs::create_dir_all(&wt_a).unwrap();
        fs::create_dir_all(&wt_b).unwrap();

        let mut long_md = String::new();
        for i in 0..320 {
            long_md.push_str(&format!("## Section {i}\nParagraph line {i} in alpha worktree.\n\n"));
        }
        let doc_a = wt_a.join("long_design.md");
        let doc_b = wt_b.join("service.rs");
        fs::write(&doc_a, &long_md).unwrap();
        fs::write(&doc_b, "pub fn beta_worker() -> u64 {\n    42\n}\n").unwrap();

        let mut wb1 = DocumentWorkbench::new();
        assert!(wb1.open_file(
            &doc_a,
            Some(&wt_a),
            FilePreviewKind::Markdown,
            TrustScope::Trusted,
            "TRUNC",
            true,
            960.0,
        ));
        wb1.set_editable_mode(true);
        let edit_prefix = "<!-- unsaved 中文草稿 -->\n";
        let sel_a = SourceSelection::new(5, edit_prefix.len());
        wb1.apply_session_edit(
            snaildock_document::SourceSpan::new(0, 0),
            edit_prefix,
            sel_a,
            "draft_a",
            960.0,
        )
        .unwrap();
        if let Some(ref mut cs) = wb1.code_surface {
            cs.reveal_source_byte(2400);
            cs.selection = sel_a;
        }

        let mut wb2 = DocumentWorkbench::new();
        assert!(wb2.open_file(
            &doc_b,
            Some(&wt_b),
            FilePreviewKind::Code,
            TrustScope::Trusted,
            "TRUNC",
            false,
            960.0,
        ));
        let sel_b = SourceSelection::new(0, 14);
        wb2.apply_session_edit(
            snaildock_document::SourceSpan::new(0, 0),
            "// beta draft\n",
            sel_b,
            "draft_b",
            960.0,
        )
        .unwrap();

        // Live DocumentSessionStore & remote_hooks activity reporting must reflect dirty draft, modal, IME!
        assert!(DocumentSessionStore::global().has_any_dirty_draft());
        crate::remote_hooks::report_window_ui_activity(501, true, true, true);
        let rep = crate::remote_hooks::current_worker_activity_report(100, &[501, 502]);
        assert!(rep.active_modal);
        assert!(rep.dirty_unsaved_draft);
        assert!(rep.ime_marked_text);
        assert!(rep.window_ids.contains(&501) && rep.window_ids.contains(&502));
        crate::remote_hooks::report_window_ui_activity(501, false, true, false);
        crate::remote_hooks::remove_window_handoff_mirror(501);

        let (leg1, v2_1) = wb1.export_handoff(501, crate::workspace::DeckPreviewMode::Edit, true);
        let (leg2, v2_2) = wb2.export_handoff(502, crate::workspace::DeckPreviewMode::Edit, false);
        let mut combined = snaildock_domain::DocumentWorkbenchHandoffV2::default();
        for part in [v2_1.unwrap(), v2_2.unwrap()] {
            combined.sessions.extend(part.sessions);
            combined.views.extend(part.views);
        }
        let mut env = HandoffEnvelope::default();
        env.put_section(SECTION_DOCUMENT_WORKBENCH_V2, &combined).unwrap();
        let legs: Vec<DeckDraftSnapshot> = [leg1, leg2].into_iter().flatten().collect();
        env.put_section(SECTION_DECK_DRAFTS, &legs).unwrap();

        let r1 = extract_window_handoff(&env, 501).unwrap();
        let r2 = extract_window_handoff(&env, 502).unwrap();
        assert_eq!(r1.selection_anchor_byte, Some(sel_a.anchor));
        assert_eq!(r1.cursor_byte, sel_a.focus);
        assert_eq!(r1.scope_root, Some(fs::canonicalize(&wt_a).unwrap()));
        assert_eq!(r2.scope_root, Some(fs::canonicalize(&wt_b).unwrap()));

        // Evict sessions to simulate cold restart, AND externally modify doc_a on disk while waiting!
        let k1 = wb1.session_key.clone().unwrap();
        let k2 = wb2.session_key.clone().unwrap();
        wb1.detach_session();
        wb2.detach_session();
        DocumentSessionStore::global().force_evict_session(&k1);
        DocumentSessionStore::global().force_evict_session(&k2);

        let external_disk_content = "# EXTERNALLY CHANGED WHILE WAITING FOR RESTART\nDO NOT OVERWRITE!\n";
        fs::write(&doc_a, external_disk_content).unwrap();
        let expected_disk_sha = snaildock_document::ContentDigest::from_bytes(external_disk_content.as_bytes()).hex();

        let _ = crate::remote_hooks::take_conflict_recovery_notices();
        let attached_a = DocumentSessionStore::global().open_or_attach(
            snaildock_document::ViewId::next(),
            &r1.path,
            r1.scope_root.as_deref(),
            TrustScope::Trusted,
            "TRUNC",
        );
        let copy = {
            let mut g = attached_a.session.lock();
            apply_restored_handoff_to_session_with_conflict_root(&mut g, &r1, Some(&conflict_dir))
        }
        .expect("external disk change during wait MUST write 0600 conflict copy + notice");

        // 1. Source file on disk was NEVER overwritten!
        let actual_disk_after = fs::read_to_string(&doc_a).unwrap();
        assert_eq!(actual_disk_after, external_disk_content);
        assert_eq!(
            snaildock_document::ContentDigest::from_bytes(actual_disk_after.as_bytes()).hex(),
            expected_disk_sha
        );
        // 2. Conflict copy is 0600 and contains exact unsaved draft!
        let mode = fs::metadata(&copy.conflict_copy_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "conflict copy must be user-readable-only (0600)");
        let copy_text = fs::read_to_string(&copy.conflict_copy_path).unwrap();
        assert!(copy_text.starts_with(edit_prefix));
        assert!(copy_text.contains("## Section 319"));
        // 3. Visible recovery notice was recorded!
        let notices = crate::remote_hooks::recent_conflict_recovery_notices();
        assert!(
            notices.iter().any(|n| n.conflict_copy_path == copy.conflict_copy_path.to_string_lossy()),
            "visible conflict recovery notice must reference saved conflict copy: {notices:?}"
        );
        // 4. Session keeps dirty draft + ConflictState::ExternalModified!
        {
            let g = attached_a.session.lock();
            assert!(g.is_dirty());
            assert!(g.has_conflict());
            assert!(g.current.text.as_str().starts_with(edit_prefix));
        }

        // 5. Unchanged wt_b file restores cleanly with ZERO conflict copy!
        let attached_b = DocumentSessionStore::global().open_or_attach(
            snaildock_document::ViewId::next(),
            &r2.path,
            r2.scope_root.as_deref(),
            TrustScope::Trusted,
            "TRUNC",
        );
        let copy_b = {
            let mut g = attached_b.session.lock();
            apply_restored_handoff_to_session_with_conflict_root(&mut g, &r2, Some(&conflict_dir))
        };
        assert!(copy_b.is_none());
        {
            let g = attached_b.session.lock();
            assert!(g.is_dirty());
            assert!(!g.has_conflict());
            assert!(g.current.text.as_str().starts_with("// beta draft\n"));
        }

        DocumentSessionStore::global().force_evict_session(&k1);
        DocumentSessionStore::global().force_evict_session(&k2);
        let _ = fs::remove_dir_all(&dir);
    }
}
