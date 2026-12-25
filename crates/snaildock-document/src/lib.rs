//! Shared headless document core for SnailDock (no GPUI, no file/process I/O).
//!
//! Owns document identity, scope, immutable snapshots, UTF-8/UTF-16/UTF-32/grapheme/disk
//! coordinate mapping, orthogonal session state transitions, bounded search, navigation history,
//! job identity, and unified resource budgets.

pub mod host;
pub mod navigation;
pub mod search;
pub mod session;
pub mod source;
pub mod tasks;

pub use host::{
    ClipboardPayload, Diagnostic, DiagnosticSeverity, DocumentEvent, HostIntent, LinkTarget,
    OpenDocumentRequest, ResourceRef, SaveResult, ViewMode,
};
pub use navigation::{
    Affinity, CodeLocation, NavigationEntry, NavigationHistory, ScrollAnchor, SourceSelection,
};
pub use search::{search_text, SearchError, SearchMatch, SearchOptions, SearchResult};
pub use session::{
    AccessMode, AuthorizedRoot, Capabilities, ConflictState, DiskVersion, DocumentId,
    DocumentScope, DocumentSession, DocumentSource, EditHistory, EditTransaction, FileIdentity,
    LoadState, OperationId, PhysicalAliasKey, ProjectId, ReadOnlyCapabilities, RequestId, Revision,
    SaveConfirmOutcome, SaveState, SessionError, SnippetId, TextEdit, TrustScope, ViewId,
    WorkerGeneration, WorktreeId, DEFAULT_MAX_EDIT_BUFFER_BYTES,
};
pub use source::{
    detect_newline_style, utf8_floor_char_boundary, ContentDigest, EditDelta, EditMap,
    EncodingError, EncodingMetadata, ImmutableText, LineCol, LineIndex, NewlineStyle,
    PositionEncoding, SourceEncoding, SourcePosition, SourceSnapshot, SourceSpan,
};
pub use tasks::{
    CacheBudgetTracker, CancellationToken, JobKey, RequestContext, RequestOrigin, ResourceBudget,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn test_scope() -> DocumentScope {
        DocumentScope::workspace(
            "demo",
            "/tmp/demo".into(),
            Some("wt-main".into()),
            TrustScope::Trusted,
        )
    }

    #[test]
    fn line_index_utf8_utf16_utf32_grapheme_and_crlf_bom_roundtrip() {
        // BOM + CRLF + CJK + combining accent + ZWJ emoji + Tab
        let mut raw = vec![0xEF, 0xBB, 0xBF];
        raw.extend_from_slice("a\t中文\r\n👨‍👩‍👧‍👦e\u{0301}!\r\n".as_bytes());
        let snap = SourceSnapshot::from_bytes(
            DocumentId::next(),
            test_scope(),
            Revision::INITIAL,
            &raw,
            false,
        );
        assert_eq!(snap.encoding.encoding, SourceEncoding::Utf8Bom);
        assert_eq!(snap.encoding.newline, NewlineStyle::Crlf);
        assert!(snap.encoding.has_trailing_newline);
        assert!(snap.encoding.is_losslessly_editable());

        // Lossless disk re-encoding must match original bytes byte-for-byte!
        let reencoded = snap.encode_for_disk().unwrap();
        assert_eq!(reencoded, raw);

        // Line 0: "a\t中文" (bytes: 'a'=1, '\t'=1, '中'=3, '文'=3 => len 8)
        let line0 = snap.line_content(0);
        assert_eq!(line0, "a\t中文");
        let after_zhong = 1 + 1 + 3;
        assert_eq!(
            snap.lines
                .byte_to_line_col(after_zhong, &snap.text, PositionEncoding::Utf8),
            LineCol::new(0, 5)
        );
        assert_eq!(
            snap.lines
                .byte_to_line_col(after_zhong, &snap.text, PositionEncoding::Utf16),
            LineCol::new(0, 3)
        );
        assert_eq!(
            snap.lines
                .byte_to_line_col(after_zhong, &snap.text, PositionEncoding::Utf32),
            LineCol::new(0, 3)
        );
        for enc in [
            PositionEncoding::Utf8,
            PositionEncoding::Utf16,
            PositionEncoding::Utf32,
        ] {
            let lc = snap.lines.byte_to_line_col(after_zhong, &snap.text, enc);
            assert_eq!(
                snap.lines.line_col_to_byte(lc, &snap.text, enc),
                after_zhong
            );
        }

        // Line 1 starts after "a\t中文\n" (9 bytes). First grapheme is family ZWJ emoji (25 bytes, 11 UTF-16 code units).
        let line1_start = snap.lines.line_start_byte(1);
        assert_eq!(line1_start, 9);
        let emoji_len = "👨‍👩‍👧‍👦".len();
        let after_emoji = line1_start + emoji_len;
        let utf16_after_emoji =
            snap.lines
                .byte_to_line_col(after_emoji, &snap.text, PositionEncoding::Utf16);
        assert_eq!(
            utf16_after_emoji,
            LineCol::new(1, "👨‍👩‍👧‍👦".encode_utf16().count())
        );
        assert_eq!(
            snap.lines
                .line_col_to_byte(utf16_after_emoji, &snap.text, PositionEncoding::Utf16),
            after_emoji
        );

        // Grapheme snapping must never split inside ZWJ emoji or combining e + acute.
        let mid_emoji = line1_start + 4;
        assert_eq!(
            snap.lines
                .snap_to_grapheme_boundary(mid_emoji, &snap.text, Affinity::Upstream),
            line1_start
        );
        assert_eq!(
            snap.lines
                .snap_to_grapheme_boundary(mid_emoji, &snap.text, Affinity::Downstream),
            after_emoji
        );

        // Logical <-> Disk offset round-trip across BOM + CRLF
        let disk_line1 = snap.lines.logical_to_disk_byte(line1_start, &snap.encoding);
        // 3 (BOM) + 8 ("a\t中文") + 2 ("\r\n") = 13
        assert_eq!(disk_line1, 13);
        assert_eq!(
            snap.lines.disk_to_logical_byte(disk_line1, &snap.encoding),
            line1_start
        );
    }

    #[test]
    fn truncated_or_invalid_utf8_refuses_disk_overwrite() {
        let bad = vec![0xFF, 0x80, b'a', b'b'];
        let snap_bad = SourceSnapshot::from_bytes(
            DocumentId::next(),
            test_scope(),
            Revision::INITIAL,
            &bad,
            false,
        );
        assert_eq!(snap_bad.encoding.encoding, SourceEncoding::InvalidUtf8);
        assert!(!snap_bad.encoding.is_losslessly_editable());
        assert!(snap_bad.encode_for_disk().is_err());

        let snap_trunc = SourceSnapshot::from_bytes(
            DocumentId::next(),
            test_scope(),
            Revision::INITIAL,
            b"hello world",
            true,
        );
        assert!(!snap_trunc.encoding.is_losslessly_editable());
        assert_eq!(
            snap_trunc.encode_for_disk(),
            Err(EncodingError::TruncatedSource)
        );
    }

    #[test]
    fn session_orthogonal_state_saving_rev10_while_editing_rev11_and_conflict() {
        let doc_id = DocumentId::next();
        let snap = SourceSnapshot::from_utf8(doc_id, test_scope(), Revision(10), "hello\nworld\n");
        let base_disk = DiskVersion {
            mtime_ns: 100,
            byte_len: 12,
            digest: snap.digest,
            physical_alias: None,
        };
        let mut session = DocumentSession::new(
            DocumentSource::InMemory {
                id: SnippetId::next(),
                label: "demo.rs".into(),
            },
            snap,
            Some(base_disk),
            Capabilities::editable(true),
        );
        assert!(!session.is_dirty());

        // Edit rev 10 -> rev 11 (insert "!" at end of line 0)
        let (rev11, map1) = session
            .apply_transaction(EditTransaction::single(
                Revision(10),
                SourceSpan::point(5),
                "!",
            ))
            .unwrap();
        assert_eq!(rev11, Revision(11));
        assert!(session.is_dirty());
        assert_eq!(map1.map_offset(6, Affinity::Downstream), 7);

        // Start saving rev 11
        let (op_id, saving_rev, saving_snap) = session.begin_save(false).unwrap();
        assert_eq!(saving_rev, Revision(11));
        assert!(session.is_saving());

        // While rev 11 is saving, user continues editing -> rev 12!
        let (rev12, _) = session
            .apply_transaction(EditTransaction::single(
                Revision(11),
                SourceSpan::point(6),
                "?",
            ))
            .unwrap();
        assert_eq!(rev12, Revision(12));
        assert!(session.is_saving());

        // Save confirmation for rev 11 arrives: must confirm 11, leave rev 12 dirty!
        let new_disk = DiskVersion {
            mtime_ns: 200,
            byte_len: saving_snap.byte_len() as u64,
            digest: saving_snap.digest,
            physical_alias: None,
        };
        assert_eq!(
            session.confirm_save(op_id, new_disk),
            SaveConfirmOutcome::ConfirmedStillDirty
        );
        assert_eq!(session.saved_revision, Revision(11));
        assert!(session.is_dirty());
        assert!(!session.is_saving());

        // Duplicate confirmation must be ignored cleanly.
        assert_eq!(
            session.confirm_save(op_id, new_disk),
            SaveConfirmOutcome::DuplicateIgnored
        );

        // Undo rev 12 -> rev 13: content now equals rev 11 saved_digest, so session is CLEAN!
        let (rev13, _) = session.undo().unwrap().unwrap();
        assert_eq!(rev13, Revision(13));
        assert!(!session.is_dirty());

        // External modification during save preserves conflict even when save ack arrives.
        let (rev14, _) = session
            .apply_transaction(EditTransaction::single(
                Revision(13),
                SourceSpan::point(0),
                "// ",
            ))
            .unwrap();
        assert_eq!(rev14, Revision(14));
        let (op2, _, _) = session.begin_save(false).unwrap();
        session.notify_external_modified(DiskVersion {
            mtime_ns: 999,
            byte_len: 50,
            digest: ContentDigest::from_bytes(b"external"),
            physical_alias: None,
        });
        assert_eq!(
            session.confirm_save(op2, new_disk),
            SaveConfirmOutcome::ConflictPreserved
        );
        assert!(session.has_conflict());
        assert!(session.is_dirty());
    }

    #[test]
    fn search_plain_case_whole_word_and_bounded_regex() {
        let snap = SourceSnapshot::from_utf8(
            DocumentId::next(),
            test_scope(),
            Revision::INITIAL,
            "foo Foo foobar\nfoo_bar (foo)\n",
        );
        let res_plain = search_text(
            snap.id,
            snap.revision,
            &snap.text,
            &snap.lines,
            "foo",
            &SearchOptions::default(),
        )
        .unwrap();
        assert_eq!(res_plain.matches.len(), 5);

        let res_word = search_text(
            snap.id,
            snap.revision,
            &snap.text,
            &snap.lines,
            "foo",
            &SearchOptions {
                case_sensitive: true,
                whole_word: true,
                regex: false,
                max_matches: 100,
            },
        )
        .unwrap();
        assert_eq!(res_word.matches.len(), 2);
        assert_eq!(res_word.matches[0].line, 0);
        assert_eq!(res_word.matches[1].line, 1);

        let bad_re = search_text(
            snap.id,
            snap.revision,
            &snap.text,
            &snap.lines,
            "[unclosed",
            &SearchOptions {
                regex: true,
                ..Default::default()
            },
        );
        assert!(bad_re.is_err());
    }

    #[test]
    fn job_key_rejects_stale_revision_and_generation() {
        let doc_a = DocumentId::next();
        let doc_b = DocumentId::next();
        let key = JobKey {
            doc: doc_a,
            revision: Revision(3),
            view: Some(ViewId::next()),
            generation: WorkerGeneration(2),
            config_epoch: 5,
            request_id: RequestId::next(),
        };
        assert!(key.matches_live(doc_a, Revision(3), WorkerGeneration(2), 5));
        assert!(!key.matches_live(doc_b, Revision(3), WorkerGeneration(2), 5));
        assert!(!key.matches_live(doc_a, Revision(4), WorkerGeneration(2), 5));
        assert!(!key.matches_live(doc_a, Revision(3), WorkerGeneration(3), 5));
        assert!(!key.matches_live(doc_a, Revision(3), WorkerGeneration(2), 6));
    }

    #[test]
    fn undo_redo_peek_preserves_history_and_navigation_budget_tracker() {
        let snap = SourceSnapshot::from_utf8(
            DocumentId::next(),
            test_scope(),
            Revision::INITIAL,
            "alpha\nbeta\n",
        );
        let mut session = DocumentSession::new(
            DocumentSource::InMemory {
                id: SnippetId(1),
                label: "mem".into(),
            },
            snap,
            None,
            Capabilities::editable(false),
        );
        let r1 = session.revision();
        let (r2, em1) = session
            .apply_transaction(EditTransaction::single(
                r1,
                SourceSpan::new(0, 5),
                "ALPHA_LONG",
            ))
            .unwrap();
        assert_eq!(em1.map_offset(6, Affinity::Downstream), 11);
        assert_eq!(session.current.text.as_str(), "ALPHA_LONG\nbeta\n");

        // Tightening max_buffer_bytes causes undo/redo failure without dropping history entries.
        session.max_buffer_bytes = 4;
        assert!(session.undo().is_err());
        assert_eq!(session.history.undo_len(), 1);
        session.max_buffer_bytes = DEFAULT_MAX_EDIT_BUFFER_BYTES;
        let (r3, _) = session.undo().unwrap().unwrap();
        assert!(r3 > r2);
        assert_eq!(session.current.text.as_str(), "alpha\nbeta\n");
        assert!(!session.is_dirty());
        let (r4, _) = session.redo().unwrap().unwrap();
        assert!(r4 > r3);
        assert_eq!(session.current.text.as_str(), "ALPHA_LONG\nbeta\n");
        assert!(session.is_dirty());

        // NavigationHistory back/forward & CacheBudgetTracker accounting.
        let mut nav = NavigationHistory::new(4);
        let loc_a = CodeLocation {
            scope: test_scope(),
            source: DocumentSource::InMemory {
                id: SnippetId(1),
                label: "a".into(),
            },
            span: SourceSpan::point(0),
            revision_hint: None,
        };
        let loc_b = CodeLocation {
            scope: test_scope(),
            source: DocumentSource::InMemory {
                id: SnippetId(2),
                label: "b".into(),
            },
            span: SourceSpan::point(12),
            revision_hint: None,
        };
        nav.push(NavigationEntry {
            location: loc_a,
            anchor: ScrollAnchor::at_byte(0),
            label: Some("a".into()),
        });
        nav.push(NavigationEntry {
            location: loc_b,
            anchor: ScrollAnchor::at_byte(12),
            label: Some("b".into()),
        });
        assert!(nav.can_go_back());
        assert_eq!(nav.go_back().unwrap().label.as_deref(), Some("a"));
        assert!(nav.can_go_forward());
        assert_eq!(nav.go_forward().unwrap().label.as_deref(), Some("b"));

        let tracker = CacheBudgetTracker::new(ResourceBudget::default());
        tracker.record_alloc(1024, true);
        assert_eq!(tracker.total_bytes(), 1024);
        assert_eq!(tracker.markdown_bytes(), 1024);
        tracker.record_free(512, true);
        assert_eq!(tracker.total_bytes(), 512);
        assert_eq!(tracker.markdown_bytes(), 512);

        // External deleted / replaced conflict transitions.
        session.notify_external_deleted();
        assert_eq!(session.conflict, ConflictState::Deleted);
        session.notify_external_replaced();
        assert_eq!(session.conflict, ConflictState::Replaced);
    }
}
