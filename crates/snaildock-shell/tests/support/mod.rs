//! Shared 4-stage sequenced PTY continuity & fault-detection harness (`P1-08`, `HOT-04`, `R13`).
//!
//! ### Terminal Line-Discipline & Escape Normalization Rule (`P1-08`)
//! 1. **Kernel PTY `ONLCR` translation**: A child writing UTF-8 lines ending with `\n` (`0x0A`) to
//!    the slave PTY fd produces `\r\n` (`0x0D 0x0A`) on `muxd`'s master PTY fd.
//! 2. **VT / ScreenGrid snapshot serialization**: `ScreenGrid::snapshot_history_flat` /
//!    `PtyTerminal::export_history_ansi` serializes grid rows separated by `\r\n` and may include
//!    presentation CSI (`ESC [ ... <final>`) or OSC (`ESC ] ... BEL/ST`) sequences.
//! 3. **Canonical normalization**: [`normalize_pty_bytes_to_lines`] strips presentation CSI/OSC
//!    escapes, normalizes `\r\n` -> `\n` (and trims trailing `\r` at end-of-line), and extracts
//!    `SD_PTY_SEQ:<seq_06>:<tag>:<token16>` records **strictly in arrival order** without sorting
//!    or deduplicating.
//! 4. **Canonical digest**: Lowercase hex SHA-256 over the concatenation of `<canonical_line>\n`
//!    in exact observed order. Any dropped line, duplicated line, mutated payload token, or
//!    out-of-order swap changes BOTH the sequence check and the SHA-256 digest.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use snaildock_terminal::mux_protocol::{
    b64_decode, decode_sequenced_session_bytes, read_frame_into, write_frame_no_flush, MuxEvent,
    MuxEventEnvelope, MuxRequest, MuxRequestEnvelope, CAP_SEQUENCED_OUTPUT, FRAME_TAG_EVENT_JSON,
    FRAME_TAG_PTY_OUTPUT, FRAME_TAG_PTY_OUTPUT_SEQ, FRAME_TAG_REQUEST_JSON, MUX_PROTOCOL_VERSION,
};
use snaildock_terminal::{MuxClient, PtyTerminal};
use snaildock_update::sha256_bytes_hex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtySequencedRecord {
    pub seq: u64,
    pub tag: String,
    pub token: String,
    pub canonical_line: String,
    pub token_valid: bool,
}

#[derive(Debug, Clone)]
pub enum PtyEmissionMode {
    /// Emit exact `count` lines (`1..=count`), then keep the shell/process alive for `hold_secs`
    /// so `pty.is_exited()` remains false while upgrades finish.
    FixedCount {
        count: usize,
        interval_ms: u64,
        hold_secs: u64,
    },
    /// Emit continuously across all upgrades until `stop_file` exists AND at least `min_lines`
    /// have been emitted, then write final manifest and stay alive for `hold_secs`.
    UntilStopSentinel {
        stop_file: PathBuf,
        min_lines: usize,
        interval_ms: u64,
        hold_secs: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageVerificationReport {
    pub stage_name: String,
    pub expected_count: usize,
    pub observed_count: usize,
    pub expected_sha256: String,
    pub observed_sha256: String,
    pub digest_matches: bool,
    pub missing_seqs: Vec<u64>,
    pub duplicate_seqs: Vec<u64>,
    pub out_of_order_pairs: Vec<(u64, u64)>,
    pub corrupted_token_seqs: Vec<u64>,
    pub reconnect_count: usize,
    pub reconnect_gap_detected: bool,
    pub chunk_seq_gaps: Vec<(u64, u64)>,
}

impl StageVerificationReport {
    pub fn is_exact_zero_loss(&self) -> bool {
        self.expected_count > 0
            && self.observed_count == self.expected_count
            && self.digest_matches
            && self.missing_seqs.is_empty()
            && self.duplicate_seqs.is_empty()
            && self.out_of_order_pairs.is_empty()
            && self.corrupted_token_seqs.is_empty()
            && !self.reconnect_gap_detected
            && self.chunk_seq_gaps.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct CutoverCoveragePoint {
    pub label: String,
    pub muxd_chunk_seq: u64,
    pub muxd_exec_generation: u64,
    pub ipc_highest_line_seq: u64,
    pub worker_highest_line_seq: u64,
}

#[derive(Debug, Clone)]
pub struct FourStagePtyReport {
    pub tag: String,
    pub source_expected_count: usize,
    pub source_expected_sha256: String,
    pub source_manifest_verified: bool,
    pub muxd_last_chunk_seq: u64,
    pub muxd_last_exec_generation: u64,
    pub muxd_stage: StageVerificationReport,
    pub ipc_client_stage: StageVerificationReport,
    pub worker_consumer_stage: StageVerificationReport,
    pub cutover_points: Vec<CutoverCoveragePoint>,
}

impl FourStagePtyReport {
    pub fn to_json_value(&self) -> serde_json::Value {
        let stage_to_val = |s: &StageVerificationReport| {
            serde_json::json!({
                "stage_name": s.stage_name,
                "expected_count": s.expected_count,
                "observed_count": s.observed_count,
                "expected_sha256": s.expected_sha256,
                "observed_sha256": s.observed_sha256,
                "digest_matches": s.digest_matches,
                "missing_seqs": s.missing_seqs,
                "duplicate_seqs": s.duplicate_seqs,
                "out_of_order_pairs": s.out_of_order_pairs,
                "corrupted_token_seqs": s.corrupted_token_seqs,
                "reconnect_count": s.reconnect_count,
                "reconnect_gap_detected": s.reconnect_gap_detected,
                "chunk_seq_gaps": s.chunk_seq_gaps,
            })
        };
        let pts: Vec<serde_json::Value> = self
            .cutover_points
            .iter()
            .map(|p| {
                serde_json::json!({
                    "label": p.label,
                    "muxd_chunk_seq": p.muxd_chunk_seq,
                    "muxd_exec_generation": p.muxd_exec_generation,
                    "ipc_highest_line_seq": p.ipc_highest_line_seq,
                    "worker_highest_line_seq": p.worker_highest_line_seq,
                })
            })
            .collect();
        serde_json::json!({
            "tag": self.tag,
            "source_expected_count": self.source_expected_count,
            "source_expected_sha256": self.source_expected_sha256,
            "source_manifest_verified": self.source_manifest_verified,
            "muxd_last_chunk_seq": self.muxd_last_chunk_seq,
            "muxd_last_exec_generation": self.muxd_last_exec_generation,
            "muxd_stage": stage_to_val(&self.muxd_stage),
            "ipc_client_stage": stage_to_val(&self.ipc_client_stage),
            "worker_consumer_stage": stage_to_val(&self.worker_consumer_stage),
            "cutover_points": pts,
        })
    }

    pub fn from_json_value(v: &serde_json::Value) -> Self {
        let val_to_u64_vec = |a: Option<&Vec<serde_json::Value>>| -> Vec<u64> {
            a.map(|arr| arr.iter().filter_map(|x| x.as_u64()).collect())
                .unwrap_or_default()
        };
        let val_to_pairs = |a: Option<&Vec<serde_json::Value>>| -> Vec<(u64, u64)> {
            a.map(|arr| {
                arr.iter()
                    .filter_map(|p| {
                        let xs = p.as_array()?;
                        Some((xs.first()?.as_u64()?, xs.get(1)?.as_u64()?))
                    })
                    .collect()
            })
            .unwrap_or_default()
        };
        let parse_stage = |sv: &serde_json::Value| StageVerificationReport {
            stage_name: sv["stage_name"].as_str().unwrap_or_default().to_string(),
            expected_count: sv["expected_count"].as_u64().unwrap_or(0) as usize,
            observed_count: sv["observed_count"].as_u64().unwrap_or(0) as usize,
            expected_sha256: sv["expected_sha256"].as_str().unwrap_or_default().to_string(),
            observed_sha256: sv["observed_sha256"].as_str().unwrap_or_default().to_string(),
            digest_matches: sv["digest_matches"].as_bool().unwrap_or(false),
            missing_seqs: val_to_u64_vec(sv["missing_seqs"].as_array()),
            duplicate_seqs: val_to_u64_vec(sv["duplicate_seqs"].as_array()),
            out_of_order_pairs: val_to_pairs(sv["out_of_order_pairs"].as_array()),
            corrupted_token_seqs: val_to_u64_vec(sv["corrupted_token_seqs"].as_array()),
            reconnect_count: sv["reconnect_count"].as_u64().unwrap_or(0) as usize,
            reconnect_gap_detected: sv["reconnect_gap_detected"].as_bool().unwrap_or(false),
            chunk_seq_gaps: val_to_pairs(sv["chunk_seq_gaps"].as_array()),
        };
        let cutover_points = v["cutover_points"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .map(|p| CutoverCoveragePoint {
                        label: p["label"].as_str().unwrap_or_default().to_string(),
                        muxd_chunk_seq: p["muxd_chunk_seq"].as_u64().unwrap_or(0),
                        muxd_exec_generation: p["muxd_exec_generation"].as_u64().unwrap_or(0),
                        ipc_highest_line_seq: p["ipc_highest_line_seq"].as_u64().unwrap_or(0),
                        worker_highest_line_seq: p["worker_highest_line_seq"].as_u64().unwrap_or(0),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            tag: v["tag"].as_str().unwrap_or_default().to_string(),
            source_expected_count: v["source_expected_count"].as_u64().unwrap_or(0) as usize,
            source_expected_sha256: v["source_expected_sha256"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            source_manifest_verified: v["source_manifest_verified"].as_bool().unwrap_or(false),
            muxd_last_chunk_seq: v["muxd_last_chunk_seq"].as_u64().unwrap_or(0),
            muxd_last_exec_generation: v["muxd_last_exec_generation"].as_u64().unwrap_or(0),
            muxd_stage: parse_stage(&v["muxd_stage"]),
            ipc_client_stage: parse_stage(&v["ipc_client_stage"]),
            worker_consumer_stage: parse_stage(&v["worker_consumer_stage"]),
            cutover_points,
        }
    }

    pub fn assert_all_stages_exact_zero_loss(&self) {
        assert!(
            self.source_manifest_verified,
            "[P1-08] source manifest did not match deterministic expected digest for tag={}",
            self.tag
        );
        for stage in [
            &self.muxd_stage,
            &self.ipc_client_stage,
            &self.worker_consumer_stage,
        ] {
            assert!(
                stage.is_exact_zero_loss(),
                "[P1-08] PTY stage '{}' failed exact zero-loss check: expected_count={} observed_count={} \
                 digest_matches={} (exp={}, got={}) missing={:?} duplicates={:?} out_of_order={:?} \
                 corrupted={:?} reconnect_gap={} chunk_gaps={:?}",
                stage.stage_name,
                stage.expected_count,
                stage.observed_count,
                stage.digest_matches,
                stage.expected_sha256,
                stage.observed_sha256,
                stage.missing_seqs,
                stage.duplicate_seqs,
                stage.out_of_order_pairs,
                stage.corrupted_token_seqs,
                stage.reconnect_gap_detected,
                stage.chunk_seq_gaps,
            );
        }
        assert_eq!(
            self.muxd_stage.observed_sha256, self.source_expected_sha256,
            "[P1-08] muxd stage SHA-256 mismatch"
        );
        assert_eq!(
            self.ipc_client_stage.observed_sha256, self.source_expected_sha256,
            "[P1-08] IPC client stage SHA-256 mismatch"
        );
        assert_eq!(
            self.worker_consumer_stage.observed_sha256, self.source_expected_sha256,
            "[P1-08] Worker consumer stage SHA-256 mismatch"
        );
    }
}

pub fn expected_token_for(tag: &str, seq: u64) -> String {
    let full = sha256_bytes_hex(format!("{tag}:{seq}").as_bytes());
    full[..16].to_string()
}

pub fn expected_canonical_line(tag: &str, seq: u64) -> String {
    format!("SD_PTY_SEQ:{seq:06}:{tag}:{}", expected_token_for(tag, seq))
}

pub fn expected_stream_digest(tag: &str, count: usize) -> String {
    let mut buf = Vec::with_capacity(count * 48);
    for seq in 1..=(count as u64) {
        buf.extend_from_slice(expected_canonical_line(tag, seq).as_bytes());
        buf.push(b'\n');
    }
    sha256_bytes_hex(&buf)
}

/// Strip ANSI CSI/OSC presentation escape sequences without altering ASCII payload text.
pub fn strip_ansi_escapes(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == 0x1b {
            if i + 1 < raw.len() && raw[i + 1] == b'[' {
                // CSI: ESC [ params intermediates final (0x40..=0x7E)
                i += 2;
                while i < raw.len() && !(0x40..=0x7e).contains(&raw[i]) {
                    i += 1;
                }
                if i < raw.len() {
                    i += 1;
                }
                continue;
            } else if i + 1 < raw.len() && raw[i + 1] == b']' {
                // OSC: ESC ] ... (BEL 0x07 or ST ESC \)
                i += 2;
                while i < raw.len() {
                    if raw[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if raw[i] == 0x1b && i + 1 < raw.len() && raw[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                continue;
            } else if i + 1 < raw.len() {
                i += 2;
                continue;
            }
        }
        out.push(raw[i]);
        i += 1;
    }
    out
}

/// Apply the documented PTY `ONLCR` (`\r\n` -> `\n`) normalization rule to raw terminal bytes.
/// Returns `(completed_normalized_lines, trailing_incomplete_bytes_if_any)`.
pub fn normalize_pty_bytes_to_lines(raw: &[u8], flush_partial: bool) -> (Vec<String>, Vec<u8>) {
    let mut lines = Vec::new();
    let mut start = 0usize;
    for idx in 0..raw.len() {
        if raw[idx] == b'\n' {
            let slice = &raw[start..idx];
            let cleaned = strip_ansi_escapes(slice);
            let mut s = String::from_utf8_lossy(&cleaned).into_owned();
            while s.ends_with('\r') {
                s.pop();
            }
            lines.push(s);
            start = idx + 1;
        }
    }
    let rem = &raw[start..];
    if flush_partial && !rem.is_empty() {
        let cleaned = strip_ansi_escapes(rem);
        let mut s = String::from_utf8_lossy(&cleaned).into_owned();
        while s.ends_with('\r') {
            s.pop();
        }
        if !s.is_empty() {
            lines.push(s);
        }
        (lines, Vec::new())
    } else {
        (lines, rem.to_vec())
    }
}

/// Parse a single normalized line for `tag` if it carries an `SD_PTY_SEQ:` record.
/// Preserves exact arrival order (never deduplicates or sorts!).
pub fn parse_sequenced_line(line: &str, expected_tag: &str) -> Option<PtySequencedRecord> {
    let trimmed = line.trim_end_matches(' ');
    let pos = trimmed.find("SD_PTY_SEQ:")?;
    let rec = &trimmed[pos..];
    let mut parts = rec.splitn(4, ':');
    let prefix = parts.next()?;
    if prefix != "SD_PTY_SEQ" {
        return None;
    }
    let seq_str = parts.next()?;
    let tag = parts.next()?;
    if tag != expected_tag {
        return None;
    }
    let token_raw = parts.next()?;
    let token: String = token_raw
        .chars()
        .take_while(|c| c.is_ascii_hexdigit())
        .collect();
    let seq: u64 = seq_str.parse().ok()?;
    let exp_tok = expected_token_for(expected_tag, seq);
    let token_valid = token == exp_tok && seq_str.len() >= 6;
    let canonical_line = format!("SD_PTY_SEQ:{seq:06}:{tag}:{token}");
    Some(PtySequencedRecord {
        seq,
        tag: tag.to_string(),
        token,
        canonical_line,
        token_valid,
    })
}

/// Evaluate an ordered list of observed `PtySequencedRecord`s against `1..=expected_count`
/// WITHOUT sorting or deduplicating, so drops, duplicates, token corruption, and out-of-order
/// swaps are all caught deterministically!
pub fn evaluate_sequenced_records(
    stage_name: &str,
    tag: &str,
    expected_count: usize,
    records: &[PtySequencedRecord],
    reconnect_count: usize,
    reconnect_gap_detected: bool,
    chunk_seq_gaps: Vec<(u64, u64)>,
) -> StageVerificationReport {
    let mut digest_buf = Vec::with_capacity(records.len() * 48);
    let mut counts: BTreeMap<u64, usize> = BTreeMap::new();
    let mut out_of_order_pairs = Vec::new();
    let mut corrupted_token_seqs = Vec::new();
    let mut prev_seq: Option<u64> = None;

    for (idx, r) in records.iter().enumerate() {
        digest_buf.extend_from_slice(r.canonical_line.as_bytes());
        digest_buf.push(b'\n');
        *counts.entry(r.seq).or_insert(0) += 1;
        if !r.token_valid {
            corrupted_token_seqs.push(r.seq);
        }
        if let Some(p) = prev_seq {
            if r.seq < p {
                out_of_order_pairs.push((p, r.seq));
            }
        }
        let expected_pos_seq = (idx as u64) + 1;
        if prev_seq.is_none() && r.seq != 1 && expected_count > 0 {
            // Leading gap is captured in `missing_seqs` below.
        } else if out_of_order_pairs.is_empty()
            && counts.values().all(|&c| c <= 1)
            && r.seq != expected_pos_seq
        {
            // Non-contiguous jump (either missing or forward jump before delayed arrival).
        }
        prev_seq = Some(r.seq);
    }

    let mut missing_seqs = Vec::new();
    for exp in 1..=(expected_count as u64) {
        if !counts.contains_key(&exp) {
            missing_seqs.push(exp);
        }
    }
    let duplicate_seqs: Vec<u64> = counts
        .into_iter()
        .filter_map(|(seq, c)| (c > 1).then_some(seq))
        .collect();

    let expected_sha256 = expected_stream_digest(tag, expected_count);
    let observed_sha256 = sha256_bytes_hex(&digest_buf);
    let digest_matches = observed_sha256 == expected_sha256;

    StageVerificationReport {
        stage_name: stage_name.to_string(),
        expected_count,
        observed_count: records.len(),
        expected_sha256,
        observed_sha256,
        digest_matches,
        missing_seqs,
        duplicate_seqs,
        out_of_order_pairs,
        corrupted_token_seqs,
        reconnect_count,
        reconnect_gap_detected,
        chunk_seq_gaps,
    }
}

/// Append strictly post-anchor records from an ordered snapshot (`replay_b64` or `export_history_ansi`)
/// into `accumulated`. If `accumulated` already has records and its last record is no longer present
/// in `snapshot_records` (evicted before catch-up), returns `Err(())` signaling a reconnect/poll gap!
pub fn catch_up_from_ordered_snapshot(
    accumulated: &mut Vec<PtySequencedRecord>,
    snapshot_records: &[PtySequencedRecord],
) -> Result<usize, ()> {
    if snapshot_records.is_empty() {
        return Ok(0);
    }
    let Some(last) = accumulated.last() else {
        accumulated.extend_from_slice(snapshot_records);
        return Ok(snapshot_records.len());
    };
    let Some(anchor_pos) = snapshot_records
        .iter()
        .rposition(|r| r.seq == last.seq && r.token == last.token)
    else {
        // Only a gap if snapshot has advanced past `last.seq` without retaining `last.seq`!
        if snapshot_records.first().is_some_and(|first| first.seq > last.seq) {
            accumulated.extend_from_slice(snapshot_records);
            return Err(());
        }
        return Ok(0);
    };
    let new_slice = &snapshot_records[anchor_pos + 1..];
    accumulated.extend_from_slice(new_slice);
    Ok(new_slice.len())
}

fn send_raw_mux_req(stream: &mut UnixStream, req_id: u64, req: MuxRequest) -> std::io::Result<()> {
    let raw = serde_json::to_vec(&MuxRequestEnvelope { req_id, req })
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    write_frame_no_flush(stream, FRAME_TAG_REQUEST_JSON, &raw)?;
    stream.flush()
}

/// Query `(muxd_session_chunk_seq, muxd_exec_generation, replay_snapshot_bytes)` directly from `muxd`.
pub fn query_muxd_session_snapshot(
    mux_sock: &Path,
    session_id: &str,
) -> Option<(u64, u64, Vec<u8>)> {
    let mut stream = UnixStream::connect(mux_sock).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    send_raw_mux_req(
        &mut stream,
        1,
        MuxRequest::Hello {
            protocol_version: MUX_PROTOCOL_VERSION,
            client_version: "0.1.6".into(),
            client_pid: std::process::id(),
            capabilities: vec![CAP_SEQUENCED_OUTPUT.into()],
            standby_readonly: false,
        },
    )
    .ok()?;
    let mut rdr = BufReader::new(stream.try_clone().ok()?);
    let mut pay = Vec::new();
    let exec_gen: u64;
    loop {
        let tag = read_frame_into(&mut rdr, &mut pay).ok()??;
        if tag == FRAME_TAG_EVENT_JSON {
            if let Ok(env) = serde_json::from_slice::<MuxEventEnvelope>(&pay) {
                if let MuxEvent::Welcome {
                    exec_generation, ..
                } = env.event
                {
                    exec_gen = exec_generation;
                    break;
                }
            }
        }
    }
    send_raw_mux_req(
        &mut stream,
        2,
        MuxRequest::Attach {
            session_id: session_id.to_string(),
            claim_input: false,
            prefer_checkpoint: false,
            strict_readonly: false,
        },
    )
    .ok()?;
    loop {
        let tag = read_frame_into(&mut rdr, &mut pay).ok()??;
        if tag == FRAME_TAG_EVENT_JSON {
            if let Ok(env) = serde_json::from_slice::<MuxEventEnvelope>(&pay) {
                match env.event {
                    MuxEvent::Attached {
                        seq, replay_b64, ..
                    } => {
                        return Some((seq, exec_gen, b64_decode(&replay_b64)));
                    }
                    MuxEvent::Error { .. } => return None,
                    _ => {}
                }
            }
        }
    }
}

struct IpcWireState {
    records: Vec<PtySequencedRecord>,
    highest_line_seq: AtomicU64,
    last_chunk_seq: u64,
    reconnect_count: usize,
    reconnect_gap_detected: bool,
    chunk_seq_gaps: Vec<(u64, u64)>,
    end_marker_count: Option<usize>,
}

struct WorkerStageState {
    records: Vec<PtySequencedRecord>,
    highest_line_seq: AtomicU64,
    reattach_count: usize,
    gap_detected: bool,
}

struct MuxdStageState {
    records: Vec<PtySequencedRecord>,
    last_chunk_seq: u64,
    last_exec_generation: u64,
    gap_detected: bool,
}

/// Live 4-stage sequenced PTY harness running concurrently alongside upgrades (`P1-08`, `P1-07`).
pub struct SequencedPtyStreamHarness {
    tag: String,
    session_id: String,
    mux_sock: PathBuf,
    mode: PtyEmissionMode,
    manifest_path: PathBuf,
    pty_owner: Arc<PtyTerminal>,
    stop_threads: Arc<AtomicBool>,
    reattach_worker_signal: Arc<AtomicBool>,
    ipc_state: Arc<Mutex<IpcWireState>>,
    ipc_highest: Arc<AtomicU64>,
    worker_state: Arc<Mutex<WorkerStageState>>,
    worker_highest: Arc<AtomicU64>,
    muxd_state: Arc<Mutex<MuxdStageState>>,
    cutover_points: Mutex<Vec<CutoverCoveragePoint>>,
    ipc_thread: Option<JoinHandle<()>>,
    worker_thread: Option<JoinHandle<()>>,
    muxd_thread: Option<JoinHandle<()>>,
}

impl SequencedPtyStreamHarness {
    pub fn spawn(
        dir: &Path,
        mux_sock: &Path,
        mux_client: Arc<MuxClient>,
        session_id: &str,
        tag: &str,
        mode: PtyEmissionMode,
    ) -> Self {
        let manifest_path = dir.join(format!("pty_source_manifest_{tag}.json"));
        let _ = fs::remove_file(&manifest_path);

        let (mode_kind, target_count, stop_path_str, interval_ms, hold_secs) = match &mode {
            PtyEmissionMode::FixedCount {
                count,
                interval_ms,
                hold_secs,
            } => ("fixed", *count, "-".to_string(), *interval_ms, *hold_secs),
            PtyEmissionMode::UntilStopSentinel {
                stop_file,
                min_lines,
                interval_ms,
                hold_secs,
            } => (
                "sentinel",
                *min_lines,
                stop_file.to_string_lossy().into_owned(),
                *interval_ms,
                *hold_secs,
            ),
        };

        let py_script = r#"
import hashlib, json, os, sys, time
tag, mode, count_s, stop_file, interval_ms_s, hold_s, manifest_path = sys.argv[1:8]
target_count = int(count_s)
interval_s = max(0.001, int(interval_ms_s) / 1000.0)
hold_secs = int(hold_s)
stream_hasher = hashlib.sha256()
start_t = time.monotonic()
seq = 0
while True:
    seq += 1
    tok = hashlib.sha256(f"{tag}:{seq}".encode("utf-8")).hexdigest()[:16]
    line = f"SD_PTY_SEQ:{seq:06d}:{tag}:{tok}"
    stream_hasher.update((line + "\n").encode("utf-8"))
    sys.stdout.write(line + "\n")
    sys.stdout.flush()
    if mode == "fixed":
        if seq >= target_count:
            break
    else:
        if seq >= target_count and stop_file and stop_file != "-" and os.path.exists(stop_file):
            break
    rem = (start_t + seq * interval_s) - time.monotonic()
    if rem > 0:
        time.sleep(rem)

tmp_m = manifest_path + ".tmp"
with open(tmp_m, "w", encoding="utf-8") as f:
    json.dump({
        "tag": tag,
        "emitted_count": seq,
        "canonical_sha256": stream_hasher.hexdigest(),
    }, f)
os.replace(tmp_m, manifest_path)
sys.stdout.write(f"SD_PTY_END:{tag}:{seq}\n")
sys.stdout.flush()
if hold_secs > 0:
    time.sleep(hold_secs)
"#;

        let args = vec![
            "-u".to_string(),
            "-c".to_string(),
            py_script.to_string(),
            tag.to_string(),
            mode_kind.to_string(),
            target_count.to_string(),
            stop_path_str,
            interval_ms.to_string(),
            hold_secs.to_string(),
            manifest_path.to_string_lossy().into_owned(),
        ];

        // Use 160 columns so 48-char canonical lines never soft-wrap across terminal columns!
        let pty_owner = PtyTerminal::spawn_via_mux(
            mux_client,
            session_id,
            "python3",
            &args,
            dir,
            &[],
            32,
            160,
            None,
            None,
            None,
            false,
        )
        .expect("spawn sequenced PTY emitter via muxd");

        let stop_threads = Arc::new(AtomicBool::new(false));
        let reattach_worker_signal = Arc::new(AtomicBool::new(false));
        let ipc_highest = Arc::new(AtomicU64::new(0));
        let worker_highest = Arc::new(AtomicU64::new(0));

        let ipc_state = Arc::new(Mutex::new(IpcWireState {
            records: Vec::new(),
            highest_line_seq: AtomicU64::new(0),
            last_chunk_seq: 0,
            reconnect_count: 0,
            reconnect_gap_detected: false,
            chunk_seq_gaps: Vec::new(),
            end_marker_count: None,
        }));
        let worker_state = Arc::new(Mutex::new(WorkerStageState {
            records: Vec::new(),
            highest_line_seq: AtomicU64::new(0),
            reattach_count: 0,
            gap_detected: false,
        }));
        let muxd_state = Arc::new(Mutex::new(MuxdStageState {
            records: Vec::new(),
            last_chunk_seq: 0,
            last_exec_generation: 0,
            gap_detected: false,
        }));

        // --- Stage 3 Thread: Raw sequenced IPC wire subscriber (`CAP_SEQUENCED_OUTPUT`) ---
        let ipc_sock = mux_sock.to_path_buf();
        let ipc_sid = session_id.to_string();
        let ipc_tag = tag.to_string();
        let ipc_stop = Arc::clone(&stop_threads);
        let ipc_st = Arc::clone(&ipc_state);
        let ipc_hi = Arc::clone(&ipc_highest);
        let ipc_thread = thread::Builder::new()
            .name(format!("p108-ipc-{tag}"))
            .spawn(move || {
                let mut partial_buf: Vec<u8> = Vec::new();
                let mut ever_connected = false;
                while !ipc_stop.load(Ordering::Acquire) {
                    let Ok(mut stream) = UnixStream::connect(&ipc_sock) else {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    if send_raw_mux_req(
                        &mut stream,
                        1,
                        MuxRequest::Hello {
                            protocol_version: MUX_PROTOCOL_VERSION,
                            client_version: "0.1.6".into(),
                            client_pid: std::process::id(),
                            capabilities: vec![CAP_SEQUENCED_OUTPUT.into()],
                            standby_readonly: false,
                        },
                    )
                    .is_err()
                    {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    if send_raw_mux_req(
                        &mut stream,
                        2,
                        MuxRequest::Attach {
                            session_id: ipc_sid.clone(),
                            claim_input: false,
                            prefer_checkpoint: false,
                            strict_readonly: false,
                        },
                    )
                    .is_err()
                    {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }

                    if ever_connected {
                        ipc_st.lock().reconnect_count += 1;
                    }
                    ever_connected = true;

                    let Ok(rd_clone) = stream.try_clone() else {
                        break;
                    };
                    let mut rdr = BufReader::with_capacity(64 * 1024, rd_clone);
                    let mut pay = Vec::with_capacity(8192);

                    while !ipc_stop.load(Ordering::Acquire) {
                        match read_frame_into(&mut rdr, &mut pay) {
                            Ok(Some(FRAME_TAG_EVENT_JSON)) => {
                                let Ok(env) = serde_json::from_slice::<MuxEventEnvelope>(&pay)
                                else {
                                    continue;
                                };
                                match env.event {
                                    MuxEvent::Attached {
                                        seq: attach_seq,
                                        replay_b64,
                                        ..
                                    } => {
                                        let mut st = ipc_st.lock();
                                        if attach_seq > st.last_chunk_seq {
                                            partial_buf.clear();
                                            let replay_raw = b64_decode(&replay_b64);
                                            let (lines, _) =
                                                normalize_pty_bytes_to_lines(&replay_raw, true);
                                            let snap_recs: Vec<PtySequencedRecord> = lines
                                                .iter()
                                                .filter_map(|l| {
                                                    if let Some(rest) = l.strip_prefix(&format!(
                                                        "SD_PTY_END:{ipc_tag}:"
                                                    )) {
                                                        if let Ok(n) = rest.trim().parse::<usize>()
                                                        {
                                                            st.end_marker_count = Some(n);
                                                        }
                                                    }
                                                    parse_sequenced_line(l, &ipc_tag)
                                                })
                                                .collect();
                                            if catch_up_from_ordered_snapshot(
                                                &mut st.records,
                                                &snap_recs,
                                            )
                                            .is_err()
                                            {
                                                st.reconnect_gap_detected = true;
                                            }
                                            if let Some(last) = st.records.last() {
                                                st.highest_line_seq
                                                    .store(last.seq, Ordering::Release);
                                                ipc_hi.store(last.seq, Ordering::Release);
                                            }
                                            st.last_chunk_seq = attach_seq;
                                        }
                                    }
                                    MuxEvent::ResyncRequired { current_seq, .. } => {
                                        ipc_st.lock().reconnect_gap_detected = true;
                                        let _ = current_seq;
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                            Ok(Some(FRAME_TAG_PTY_OUTPUT_SEQ)) => {
                                let Some((sid, chunk_seq, bytes)) =
                                    decode_sequenced_session_bytes(&pay)
                                else {
                                    continue;
                                };
                                if sid != ipc_sid {
                                    continue;
                                }
                                let mut st = ipc_st.lock();
                                if chunk_seq <= st.last_chunk_seq {
                                    continue;
                                }
                                let prev_chunk = st.last_chunk_seq;
                                if prev_chunk > 0 && chunk_seq != prev_chunk + 1 {
                                    st.chunk_seq_gaps.push((prev_chunk, chunk_seq));
                                }
                                st.last_chunk_seq = chunk_seq;
                                partial_buf.extend_from_slice(bytes);
                                let (lines, rem) =
                                    normalize_pty_bytes_to_lines(&partial_buf, false);
                                partial_buf = rem;
                                for line in &lines {
                                    if let Some(rest) =
                                        line.strip_prefix(&format!("SD_PTY_END:{ipc_tag}:"))
                                    {
                                        if let Ok(n) = rest.trim().parse::<usize>() {
                                            st.end_marker_count = Some(n);
                                        }
                                    }
                                    if let Some(rec) = parse_sequenced_line(line, &ipc_tag) {
                                        let s = rec.seq;
                                        st.records.push(rec);
                                        st.highest_line_seq.store(s, Ordering::Release);
                                        ipc_hi.store(s, Ordering::Release);
                                    }
                                }
                            }
                            Ok(Some(FRAME_TAG_PTY_OUTPUT)) => {}
                            Ok(Some(_)) => {}
                            Ok(None) => {
                                // Socket closed (e.g. `muxd` `HotExecUpgrade` `execv`); reconnect!
                                thread::sleep(Duration::from_millis(8));
                                break;
                            }
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) =>
                            {
                                continue;
                            }
                            Err(_) => {
                                thread::sleep(Duration::from_millis(8));
                                break;
                            }
                        }
                    }
                }
            })
            .expect("spawn p108 ipc subscriber thread");

        // --- Stage 4 Thread: Worker `PtyTerminal` consumer (reattaches across Worker swaps & muxd execv) ---
        let wk_sock = mux_sock.to_path_buf();
        let wk_sid = session_id.to_string();
        let wk_tag = tag.to_string();
        let wk_stop = Arc::clone(&stop_threads);
        let wk_reattach = Arc::clone(&reattach_worker_signal);
        let wk_st = Arc::clone(&worker_state);
        let wk_hi = Arc::clone(&worker_highest);
        let worker_thread = thread::Builder::new()
            .name(format!("p108-worker-{tag}"))
            .spawn(move || {
                let mut cur_client_pty: Option<(Arc<MuxClient>, Arc<PtyTerminal>)> = None;
                while !wk_stop.load(Ordering::Acquire) {
                    let force_reattach = wk_reattach.swap(false, Ordering::AcqRel);
                    let disconnected = cur_client_pty
                        .as_ref()
                        .is_none_or(|(c, p)| !c.is_connected() || p.needs_resync());
                    if force_reattach || disconnected {
                        if let Ok(c) = MuxClient::connect(&wk_sock, "0.1.6") {
                            if let Ok(p) = PtyTerminal::attach_via_mux_with_options(
                                Arc::clone(&c),
                                &wk_sid,
                                false,
                                true,
                                None,
                            ) {
                                if cur_client_pty.is_some() {
                                    wk_st.lock().reattach_count += 1;
                                }
                                cur_client_pty = Some((c, p));
                            }
                        }
                    }
                    if let Some((_, ref pty)) = cur_client_pty {
                        let snap_ansi = pty.export_history_ansi(5000);
                        let (lines, _) = normalize_pty_bytes_to_lines(&snap_ansi, true);
                        let snap_recs: Vec<PtySequencedRecord> = lines
                            .iter()
                            .filter_map(|l| parse_sequenced_line(l, &wk_tag))
                            .collect();
                        let mut st = wk_st.lock();
                        if catch_up_from_ordered_snapshot(&mut st.records, &snap_recs).is_err() {
                            st.gap_detected = true;
                        }
                        if let Some(last) = st.records.last() {
                            st.highest_line_seq.store(last.seq, Ordering::Release);
                            wk_hi.store(last.seq, Ordering::Release);
                        }
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            })
            .expect("spawn p108 worker consumer thread");

        // --- Stage 2 Thread: Direct `muxd` daemon session seq + history sampler ---
        let mx_sock = mux_sock.to_path_buf();
        let mx_sid = session_id.to_string();
        let mx_tag = tag.to_string();
        let mx_stop = Arc::clone(&stop_threads);
        let mx_st = Arc::clone(&muxd_state);
        let muxd_thread = thread::Builder::new()
            .name(format!("p108-muxd-{tag}"))
            .spawn(move || {
                while !mx_stop.load(Ordering::Acquire) {
                    if let Some((cseq, egen, raw)) = query_muxd_session_snapshot(&mx_sock, &mx_sid)
                    {
                        let (lines, _) = normalize_pty_bytes_to_lines(&raw, true);
                        let snap_recs: Vec<PtySequencedRecord> = lines
                            .iter()
                            .filter_map(|l| parse_sequenced_line(l, &mx_tag))
                            .collect();
                        let mut st = mx_st.lock();
                        st.last_chunk_seq = st.last_chunk_seq.max(cseq);
                        st.last_exec_generation = egen;
                        if catch_up_from_ordered_snapshot(&mut st.records, &snap_recs).is_err() {
                            st.gap_detected = true;
                        }
                    }
                    thread::sleep(Duration::from_millis(35));
                }
            })
            .expect("spawn p108 muxd sampler thread");

        Self {
            tag: tag.to_string(),
            session_id: session_id.to_string(),
            mux_sock: mux_sock.to_path_buf(),
            mode,
            manifest_path,
            pty_owner,
            stop_threads,
            reattach_worker_signal,
            ipc_state,
            ipc_highest,
            worker_state,
            worker_highest,
            muxd_state,
            cutover_points: Mutex::new(Vec::new()),
            ipc_thread: Some(ipc_thread),
            worker_thread: Some(worker_thread),
            muxd_thread: Some(muxd_thread),
        }
    }

    pub fn child_pid(&self) -> i32 {
        self.pty_owner.child_pid()
    }

    pub fn ipc_highest_seq(&self) -> u64 {
        self.ipc_highest.load(Ordering::Acquire)
    }

    pub fn worker_highest_seq(&self) -> u64 {
        self.worker_highest.load(Ordering::Acquire)
    }

    /// Wait until both IPC subscriber and Worker consumer have received at least `min_seq`
    /// (ensures live PTY streaming is active BEFORE starting upgrade #1!).
    pub fn wait_for_live_seq(&self, min_seq: u64, timeout: Duration) -> bool {
        let dl = Instant::now() + timeout;
        while Instant::now() < dl {
            if self.ipc_highest_seq() >= min_seq && self.worker_highest_seq() >= min_seq {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// Notify the Stage 4 Worker consumer that Tier 2 Worker swapped to a new generation,
    /// triggering an authentic `PtyTerminal::attach_via_mux_with_options` reattach, and record
    /// a cutover coverage checkpoint proving live stream activity across this cutover.
    pub fn notify_cutover_and_record(&self, label: impl Into<String>, wait_advance: bool) {
        let before_ipc = self.ipc_highest_seq();
        self.reattach_worker_signal.store(true, Ordering::Release);
        if wait_advance {
            let dl = Instant::now() + Duration::from_millis(400);
            while Instant::now() < dl && self.ipc_highest_seq() <= before_ipc {
                thread::sleep(Duration::from_millis(6));
            }
        }
        let (muxd_chunk_seq, muxd_exec_generation) = {
            let st = self.muxd_state.lock();
            (st.last_chunk_seq, st.last_exec_generation)
        };
        self.cutover_points.lock().push(CutoverCoveragePoint {
            label: label.into(),
            muxd_chunk_seq,
            muxd_exec_generation,
            ipc_highest_line_seq: self.ipc_highest_seq(),
            worker_highest_line_seq: self.worker_highest_seq(),
        });
    }

    /// Signal the emitter to finish (if in `UntilStopSentinel` mode), wait for all 4 stages to
    /// drain the final emitted sequence, stop background samplers, and produce the full 4-stage report.
    pub fn finish_and_verify(&mut self, drain_timeout: Duration) -> FourStagePtyReport {
        if let PtyEmissionMode::UntilStopSentinel { ref stop_file, .. } = self.mode {
            let _ = fs::write(stop_file, b"stop\n");
        }

        // 1. Wait for source manifest (`pty_source_manifest_<tag>.json`) to appear from emitter.
        let manifest_wait = drain_timeout.max(Duration::from_secs(30));
        let dl = Instant::now() + manifest_wait;
        let mut manifest_val: Option<serde_json::Value> = None;
        while Instant::now() < dl {
            if let Ok(raw) = fs::read(&self.manifest_path) {
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&raw) {
                    manifest_val = Some(v);
                    break;
                }
            }
            thread::sleep(Duration::from_millis(15));
        }

        let (expected_count, source_manifest_verified) = if let Some(ref v) = manifest_val {
            let cnt = v
                .get("emitted_count")
                .and_then(|x| x.as_u64())
                .unwrap_or(0) as usize;
            let sha = v
                .get("canonical_sha256")
                .and_then(|x| x.as_str())
                .unwrap_or("");
            let exp_sha = expected_stream_digest(&self.tag, cnt);
            (cnt, cnt > 0 && sha == exp_sha)
        } else {
            let fallback = match self.mode {
                PtyEmissionMode::FixedCount { count, .. } => count,
                PtyEmissionMode::UntilStopSentinel { min_lines, .. } => min_lines,
            };
            (fallback, false)
        };

        // 2. Wait for Stage 2 (`muxd`), Stage 3 (`ipc_client`), and Stage 4 (`worker_consumer`)
        //    to catch up to `expected_count` (or until stage catch-up deadline expires).
        let catchup_dl = Instant::now() + drain_timeout.max(Duration::from_secs(15));
        while Instant::now() < catchup_dl {
            let ipc_done = self.ipc_state.lock().records.len() >= expected_count;
            let wk_done = self.worker_state.lock().records.len() >= expected_count;
            let mx_done = self.muxd_state.lock().records.len() >= expected_count;
            if ipc_done && wk_done && mx_done {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }

        // Perform one final authoritative `muxd` snapshot sweep before stopping threads.
        if let Some((cseq, egen, raw)) =
            query_muxd_session_snapshot(&self.mux_sock, &self.session_id)
        {
            let (lines, _) = normalize_pty_bytes_to_lines(&raw, true);
            let snap_recs: Vec<PtySequencedRecord> = lines
                .iter()
                .filter_map(|l| parse_sequenced_line(l, &self.tag))
                .collect();
            let mut st = self.muxd_state.lock();
            st.last_chunk_seq = st.last_chunk_seq.max(cseq);
            st.last_exec_generation = egen;
            if catch_up_from_ordered_snapshot(&mut st.records, &snap_recs).is_err() {
                st.gap_detected = true;
            }
        }

        self.stop_threads.store(true, Ordering::Release);
        if let Some(h) = self.ipc_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.worker_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.muxd_thread.take() {
            let _ = h.join();
        }

        let source_expected_sha256 = expected_stream_digest(&self.tag, expected_count);

        let (muxd_last_chunk_seq, muxd_last_exec_generation, muxd_stage) = {
            let st = self.muxd_state.lock();
            let rep = evaluate_sequenced_records(
                "muxd_daemon",
                &self.tag,
                expected_count,
                &st.records,
                0,
                st.gap_detected,
                Vec::new(),
            );
            (st.last_chunk_seq, st.last_exec_generation, rep)
        };

        let ipc_client_stage = {
            let st = self.ipc_state.lock();
            evaluate_sequenced_records(
                "ipc_client",
                &self.tag,
                expected_count,
                &st.records,
                st.reconnect_count,
                st.reconnect_gap_detected,
                st.chunk_seq_gaps.clone(),
            )
        };

        let worker_consumer_stage = {
            let st = self.worker_state.lock();
            evaluate_sequenced_records(
                "worker_consumer",
                &self.tag,
                expected_count,
                &st.records,
                st.reattach_count,
                st.gap_detected,
                Vec::new(),
            )
        };

        let _ = BTreeSet::<u64>::new();
        FourStagePtyReport {
            tag: self.tag.clone(),
            source_expected_count: expected_count,
            source_expected_sha256,
            source_manifest_verified,
            muxd_last_chunk_seq,
            muxd_last_exec_generation,
            muxd_stage,
            ipc_client_stage,
            worker_consumer_stage,
            cutover_points: self.cutover_points.lock().clone(),
        }
    }
}

impl Drop for SequencedPtyStreamHarness {
    fn drop(&mut self) {
        self.stop_threads.store(true, Ordering::Release);
        if let Some(h) = self.ipc_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.worker_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.muxd_thread.take() {
            let _ = h.join();
        }
    }
}

// ============================================================================
// P1-07: Stage-Separated Upgrade Accounting, Per-Round Evidence & Read-Only Ledger Audit
// ============================================================================

#[derive(Debug, Clone)]
pub struct RoundUpgradeEvidence {
    pub round: usize,
    pub install_tx_id: String,
    pub restart_tx_id: Option<String>,
    pub from_release_id: Option<String>,
    pub to_release_id: String,
    pub from_build: u64,
    pub to_build: u64,
    pub shell_restart_required: bool,
    pub tx_identity_bound: bool,
    pub target_frame_ready: bool,
    pub runtime_committed: bool,
    pub disk_synced: bool,
    pub awaiting_shell_restart: bool,
    pub boot_ready_confirmed: bool,
    pub backup_converged: bool,
    pub final_completed: bool,
    pub tracked_backups_peak: usize,
    pub tracked_backups_after: usize,
    pub active_leases_during: usize,
    pub active_leases_after: usize,
    pub release_store_bytes: u64,
    pub target_parent_bytes: u64,
    pub recovery_and_handoff_verified: bool,
    pub failure_reason: Option<String>,
}

/// Authoritative stage-separated upgrade accounting (`09` `P1-07`, `07` §13.2).
///
/// Key invariants:
/// 1. `planned_rounds` is the immutable experiment denominator (e.g. `100`). Same-version UI
///    reloads, safe-point deferrals, and injected fault/rollback drills are tracked in separate
///    fields and NEVER inflate `planned_rounds` or `final_completed`.
/// 2. When `shell_restart_required` is true (`UpdatePhase::AwaitingShellRestart`), `final_completed`
///    MUST NOT increment unless a matching `BootReceiptRow` is durably confirmed for the
///    transaction AND controlled install backups/pending intents have converged (`0` tracked backups).
#[derive(Debug, Clone)]
pub struct UpgradeStageAccounting {
    pub planned_rounds: usize,
    pub target_frame_ready: usize,
    pub runtime_committed: usize,
    pub disk_synced: usize,
    pub awaiting_shell_restart: usize,
    pub boot_ready_confirmed: usize,
    pub backup_converged: usize,
    pub final_completed: usize,
    pub retries: usize,
    pub failures: usize,
    pub separate_reloads: usize,
    pub separate_safepoint_deferrals: usize,
    pub separate_fault_injections: usize,
    pub rounds: Vec<RoundUpgradeEvidence>,
}

impl UpgradeStageAccounting {
    pub fn new(planned_rounds: usize) -> Self {
        Self {
            planned_rounds,
            target_frame_ready: 0,
            runtime_committed: 0,
            disk_synced: 0,
            awaiting_shell_restart: 0,
            boot_ready_confirmed: 0,
            backup_converged: 0,
            final_completed: 0,
            retries: 0,
            failures: 0,
            separate_reloads: 0,
            separate_safepoint_deferrals: 0,
            separate_fault_injections: 0,
            rounds: Vec::with_capacity(planned_rounds),
        }
    }

    /// Evaluate and record a single upgrade round strictly according to `09` `P1-07`:
    /// `final_completed` is true ONLY IF `tx_identity_bound`, `target_frame_ready`,
    /// `runtime_committed`, and `disk_synced` all succeeded, AND either `!shell_restart_required`
    /// OR (`boot_ready_confirmed && backup_converged && recovery_and_handoff_verified`).
    pub fn record_round(&mut self, mut ev: RoundUpgradeEvidence) -> bool {
        let complete = ev.failure_reason.is_none()
            && ev.tx_identity_bound
            && ev.target_frame_ready
            && ev.runtime_committed
            && ev.disk_synced
            && (!ev.shell_restart_required
                || (ev.boot_ready_confirmed
                    && ev.backup_converged
                    && ev.recovery_and_handoff_verified));
        ev.final_completed = complete;

        if ev.target_frame_ready {
            self.target_frame_ready += 1;
        }
        if ev.runtime_committed {
            self.runtime_committed += 1;
        }
        if ev.disk_synced {
            self.disk_synced += 1;
        }
        if ev.awaiting_shell_restart {
            self.awaiting_shell_restart += 1;
        }
        if ev.boot_ready_confirmed {
            self.boot_ready_confirmed += 1;
        }
        if ev.backup_converged {
            self.backup_converged += 1;
        }
        if complete {
            self.final_completed += 1;
        }
        if ev.failure_reason.is_some() {
            self.failures += 1;
        }
        self.rounds.push(ev);
        complete
    }

    pub fn format_rate(count: usize, denom: usize) -> String {
        if denom == 0 {
            return "0/0 (0.0%)".to_string();
        }
        format!("{count}/{denom} ({:.1}%)", (count as f64) * 100.0 / (denom as f64))
    }

    pub fn summary_line(&self) -> String {
        let d = self.planned_rounds;
        format!(
            "denom={d} target_frame={} hot_runtime_committed={} disk_synced={} awaiting_restart={} \
             boot_ready={} backup_converged={} final_complete={} retries={} failures={} | \
             separate(reloads={},deferrals={},fault_injections={})",
            Self::format_rate(self.target_frame_ready, d),
            Self::format_rate(self.runtime_committed, d),
            Self::format_rate(self.disk_synced, d),
            Self::format_rate(self.awaiting_shell_restart, d),
            Self::format_rate(self.boot_ready_confirmed, d),
            Self::format_rate(self.backup_converged, d),
            Self::format_rate(self.final_completed, d),
            self.retries,
            self.failures,
            self.separate_reloads,
            self.separate_safepoint_deferrals,
            self.separate_fault_injections,
        )
    }
}

#[derive(Debug, Clone)]
pub struct ReadOnlyLedgerSnapshot {
    pub attempts_by_phase_status: BTreeMap<(String, String), usize>,
    pub open_awaiting_restart_attempts: usize,
    pub total_attempts: usize,
    pub boot_receipt_count: usize,
    pub pending_install_present: bool,
    pub active_lease_count: usize,
    pub tracked_backup_dirs: Vec<String>,
    pub orphan_backup_dirs: Vec<String>,
    pub staging_dirs: Vec<String>,
    pub release_store_bytes: u64,
    pub target_parent_bytes: u64,
}

pub fn dir_total_bytes_readonly(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() || meta.is_file() {
        return meta.len();
    }
    let mut sum = 0u64;
    if let Ok(rd) = fs::read_dir(path) {
        for ent in rd.flatten() {
            sum = sum.saturating_add(dir_total_bytes_readonly(&ent.path()));
        }
    }
    sum
}

/// Read-only pre-cleanup inspection of `update/state.db` and `target_app.parent()` (`09` §4, `P1-07`).
/// Never mutates SQLite tables, leases, or backup directories.
pub fn inspect_pre_cleanup_ledger_readonly(
    engine: &snaildock_update::UpdateEngine,
    target_app: &Path,
) -> ReadOnlyLedgerSnapshot {
    let journal = engine.journal();
    let attempts = journal.list_all_attempts().unwrap_or_default();
    let mut by_ps: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut open_awaiting = 0usize;
    for att in &attempts {
        let p = format!("{:?}", att.phase);
        let s = format!("{:?}", att.status);
        *by_ps.entry((p, s)).or_insert(0) += 1;
        if att.phase == snaildock_domain::UpdatePhase::AwaitingShellRestart
            && !att.status.is_terminal()
        {
            open_awaiting += 1;
        }
    }
    let boot_receipt_count = journal.count_boot_receipts().unwrap_or(0);
    let dep = journal.load_deployment().expect("read deployment row");
    let leases = journal.list_leases().unwrap_or_default();
    let mut tracked_backup_dirs = Vec::new();
    let mut orphan_backup_dirs = Vec::new();
    let mut staging_dirs = Vec::new();
    if let Ok(art) = snaildock_update::inspect_target_install_artifacts(target_app, journal) {
        for d in &art.tracked_artifacts {
            if d.kind == "backup" {
                tracked_backup_dirs.push(d.file_name.clone());
            } else {
                staging_dirs.push(d.file_name.clone());
            }
        }
        for d in &art.orphan_artifacts {
            if d.kind == "backup" {
                orphan_backup_dirs.push(d.file_name.clone());
            } else {
                staging_dirs.push(d.file_name.clone());
            }
        }
    }
    tracked_backup_dirs.sort();
    orphan_backup_dirs.sort();
    staging_dirs.sort();
    staging_dirs.dedup();

    let release_store_bytes = dir_total_bytes_readonly(engine.store().root_dir());
    let target_parent_bytes = target_app
        .parent()
        .map(dir_total_bytes_readonly)
        .unwrap_or(0);

    ReadOnlyLedgerSnapshot {
        attempts_by_phase_status: by_ps,
        open_awaiting_restart_attempts: open_awaiting,
        total_attempts: attempts.len(),
        boot_receipt_count,
        pending_install_present: dep.pending_install_json.is_some(),
        active_lease_count: leases.len(),
        tracked_backup_dirs,
        orphan_backup_dirs,
        staging_dirs,
        release_store_bytes,
        target_parent_bytes,
    }
}

pub fn percentile_sorted_u64(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Out-of-process 4-stage `SequencedPtyStreamHarness` runner so Tier 1 Shell RSS soak measurements
/// are not polluted by Tier 2 `PtyTerminal` (`ScreenGrid` 5,000-line scrollback) allocations!
pub struct SubprocessSequencedPtyObserver {
    cmd_sock_path: PathBuf,
    initial_child_pid: Option<u32>,
    child: Option<std::process::Child>,
}

impl SubprocessSequencedPtyObserver {
    pub fn spawn(
        test_entrypoint_name: &str,
        dir: &Path,
        mux_sock: &Path,
        session_id: &str,
        tag: &str,
        stop_sentinel: &Path,
        min_lines: usize,
        interval_ms: u64,
    ) -> Self {
        let cmd_sock_path = dir.join("pty_obs_ctl.sock");
        let ready_file = dir.join("pty_obs_ready.json");
        let _ = fs::remove_file(&cmd_sock_path);
        let _ = fs::remove_file(&ready_file);
        let exe = std::env::current_exe().expect("current_exe");
        let child = std::process::Command::new(exe)
            .args(["--exact", test_entrypoint_name, "--ignored", "--nocapture", "--quiet"])
            .env("SD_PTY_OBS_DIR", dir)
            .env("SD_PTY_OBS_MUX_SOCK", mux_sock)
            .env("SD_PTY_OBS_CTL_SOCK", &cmd_sock_path)
            .env("SD_PTY_OBS_READY_FILE", &ready_file)
            .env("SD_PTY_OBS_SESSION_ID", session_id)
            .env("SD_PTY_OBS_TAG", tag)
            .env("SD_PTY_OBS_STOP_FILE", stop_sentinel)
            .env("SD_PTY_OBS_MIN_LINES", min_lines.to_string())
            .env("SD_PTY_OBS_INTERVAL_MS", interval_ms.to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .expect("spawn SubprocessSequencedPtyObserver");
        let dl = Instant::now() + Duration::from_secs(6);
        let mut initial_child_pid = None;
        while Instant::now() < dl {
            if ready_file.is_file() && UnixStream::connect(&cmd_sock_path).is_ok() {
                if let Ok(raw) = fs::read(&ready_file) {
                    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&raw) {
                        initial_child_pid = v["child_pid"].as_u64().map(|n| n as u32);
                        break;
                    }
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            UnixStream::connect(&cmd_sock_path).is_ok(),
            "SubprocessSequencedPtyObserver failed to become ready"
        );
        Self {
            cmd_sock_path,
            initial_child_pid,
            child: Some(child),
        }
    }

    pub fn initial_child_pid(&self) -> Option<u32> {
        self.initial_child_pid
    }

    fn send_cmd(&self, req: &serde_json::Value) -> serde_json::Value {
        use std::io::BufRead;
        let mut s = UnixStream::connect(&self.cmd_sock_path).expect("connect pty observer sock");
        let _ = s.set_read_timeout(Some(Duration::from_secs(20)));
        let mut line = serde_json::to_vec(req).unwrap();
        line.push(b'\n');
        s.write_all(&line).unwrap();
        s.flush().unwrap();
        let mut out = String::new();
        BufReader::new(s).read_line(&mut out).unwrap();
        serde_json::from_str(out.trim()).expect("parse pty observer response")
    }

    pub fn notify_cutover_and_record(&self, label: impl Into<String>, reattach_worker: bool) {
        let resp = self.send_cmd(&serde_json::json!({
            "op": "cutover",
            "label": label.into(),
            "reattach_worker": reattach_worker,
        }));
        assert_eq!(resp["ok"].as_bool(), Some(true));
    }

    pub fn finish_and_verify(&mut self, timeout: Duration) -> (FourStagePtyReport, Option<u32>) {
        let resp = self.send_cmd(&serde_json::json!({
            "op": "finish",
            "timeout_ms": timeout.as_millis() as u64,
        }));
        if let Some(mut c) = self.child.take() {
            let _ = c.wait();
        }
        let child_pid_after = resp["child_pid"].as_u64().map(|n| n as u32);
        let rep = FourStagePtyReport::from_json_value(&resp["report"]);
        (rep, child_pid_after)
    }
}

impl Drop for SubprocessSequencedPtyObserver {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

pub fn run_subprocess_sequenced_pty_observer_from_env() {
    use std::io::BufRead;
    use std::os::unix::net::UnixListener;

    let dir = PathBuf::from(std::env::var("SD_PTY_OBS_DIR").unwrap());
    let mux_sock = PathBuf::from(std::env::var("SD_PTY_OBS_MUX_SOCK").unwrap());
    let ctl_sock = PathBuf::from(std::env::var("SD_PTY_OBS_CTL_SOCK").unwrap());
    let ready_file = PathBuf::from(std::env::var("SD_PTY_OBS_READY_FILE").unwrap());
    let session_id = std::env::var("SD_PTY_OBS_SESSION_ID").unwrap();
    let tag = std::env::var("SD_PTY_OBS_TAG").unwrap();
    let stop_file = PathBuf::from(std::env::var("SD_PTY_OBS_STOP_FILE").unwrap());
    let min_lines: usize = std::env::var("SD_PTY_OBS_MIN_LINES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(200);
    let interval_ms: u64 = std::env::var("SD_PTY_OBS_INTERVAL_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(25);

    let mux_c = MuxClient::connect(&mux_sock, "0.1.6").unwrap();
    let mut harness = SequencedPtyStreamHarness::spawn(
        &dir,
        &mux_sock,
        mux_c,
        &session_id,
        &tag,
        PtyEmissionMode::UntilStopSentinel {
            stop_file,
            min_lines,
            interval_ms,
            hold_secs: 20,
        },
    );
    assert!(
        harness.wait_for_live_seq(3, Duration::from_secs(4)),
        "subprocess sequenced PTY stream must be live before upgrades start"
    );
    let listener = UnixListener::bind(&ctl_sock).expect("bind pty observer socket");
    fs::write(
        &ready_file,
        serde_json::to_vec(&serde_json::json!({
            "ok": true,
            "child_pid": harness.child_pid(),
        }))
        .unwrap(),
    )
    .unwrap();

    for incoming in listener.incoming() {
        let Ok(stream) = incoming else {
            continue;
        };
        let Ok(mut writer) = stream.try_clone() else {
            continue;
        };
        let mut line = String::new();
        if BufReader::new(stream).read_line(&mut line).unwrap_or(0) == 0 {
            continue;
        }
        let Ok(req) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        match req["op"].as_str().unwrap_or("") {
            "cutover" => {
                let label = req["label"].as_str().unwrap_or("cutover").to_string();
                let reattach = req["reattach_worker"].as_bool().unwrap_or(false);
                harness.notify_cutover_and_record(label, reattach);
                let mut out = serde_json::to_vec(&serde_json::json!({ "ok": true })).unwrap();
                out.push(b'\n');
                let _ = writer.write_all(&out);
            }
            "finish" => {
                let tms = req["timeout_ms"].as_u64().unwrap_or(10_000);
                let child_after = harness.child_pid();
                let rep = harness.finish_and_verify(Duration::from_millis(tms));
                let mut out = serde_json::to_vec(&serde_json::json!({
                    "ok": true,
                    "child_pid": child_after,
                    "report": rep.to_json_value(),
                }))
                .unwrap();
                out.push(b'\n');
                let _ = writer.write_all(&out);
                let _ = writer.flush();
                break;
            }
            _ => {}
        }
    }
}
