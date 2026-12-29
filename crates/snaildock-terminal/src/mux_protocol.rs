use std::io::{self, Read, Write};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::types::{PromptMark, TermCell, TerminalColorPalette};

pub const MUX_PROTOCOL_VERSION: u32 = 1;
pub const CAP_GRID_CHECKPOINT: &str = "grid_checkpoint_v4";
pub const CAP_BINARY_CHECKPOINT: &str = "binary_checkpoint_v4";
pub const CAP_SEQUENCED_OUTPUT: &str = "sequenced_output";
pub const CAP_INPUT_OWNERSHIP: &str = "input_ownership";
pub const CAP_CLAIM_INPUT: &str = "claim_input";
pub const CAP_HOT_EXEC_UPGRADE: &str = "hot_exec_upgrade_v1";
pub const CAP_IDEMPOTENT_WRITE_OP: &str = "idempotent_write_op_v1";
pub const CAP_STRICT_READONLY_ATTACH: &str = "strict_readonly_attach_v1";
pub const CAP_TRANSFER_OWNERS: &str = "transfer_owners_v1";

pub const FRAME_TAG_REQUEST_JSON: u8 = 0x01;
pub const FRAME_TAG_EVENT_JSON: u8 = 0x02;
pub const FRAME_TAG_WRITE_INPUT: u8 = 0x03;
pub const FRAME_TAG_PTY_OUTPUT: u8 = 0x04;
pub const FRAME_TAG_PTY_OUTPUT_SEQ: u8 = 0x05;
pub const FRAME_TAG_ATTACHED_BIN: u8 = 0x06;

pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;
const BINARY_CHECKPOINT_MAGIC: &[u8; 4] = b"SDC4";
const MAX_DECOMPRESSED_CHECKPOINT_BYTES: usize = 64 * 1024 * 1024;

fwd! { fn
    fn default_true() -> bool => true;
    fn default_generation() -> u64 => 1;
    fn inv_data(msg: impl ToString) -> io::Error => io::Error::new(io::ErrorKind::InvalidData, msg.to_string());
    pub fn encode_session_bytes(session_id: &str, data: &[u8]) -> Vec<u8> => encode_sid_frame(session_id, &[], data);
    pub fn encode_sequenced_session_bytes(session_id: &str, seq: u64, data: &[u8]) -> Vec<u8> => encode_sid_frame(session_id, &seq.to_be_bytes(), data);
    pub fn decode_session_bytes(p: &[u8]) -> Option<(&str, &[u8])> => { let n = u16::from_be_bytes(p.get(..2)?.try_into().ok()?) as usize; Some((std::str::from_utf8(p.get(2..2 + n)?).ok()?, &p[2 + n..])) };
    pub fn decode_sequenced_session_bytes(p: &[u8]) -> Option<(&str, u64, &[u8])> => { let (s, r) = decode_session_bytes(p)?; Some((s, u64::from_be_bytes(r.get(..8)?.try_into().ok()?), &r[8..])) };
    pub fn b64_encode(input: &[u8]) -> String => base64::engine::general_purpose::STANDARD.encode(input);
    pub fn b64_decode(input: &str) -> Vec<u8> => decode_base64_bytes(input.as_bytes(), false).unwrap_or_default();
    fn encode_sid_frame(session_id: &str, mid: &[u8], data: &[u8]) -> Vec<u8> => {
        let sid = &session_id.as_bytes()[..session_id.len().min(u16::MAX as usize)];
        let mut out = Vec::with_capacity(2 + sid.len() + mid.len() + data.len());
        out.extend_from_slice(&(sid.len() as u16).to_be_bytes());
        out.extend_from_slice(sid);
        out.extend_from_slice(mid);
        out.extend_from_slice(data);
        out
    };
    pub fn encode_binary_attached_payload(req_id: Option<u64>, body: &BinaryAttachedPayload) -> io::Result<Vec<u8>> => {
        let comp = lz4_flex::compress_prepend_size(&postcard::to_allocvec(body).map_err(inv_data)?);
        let mut out = Vec::with_capacity(13 + comp.len());
        out.push(u8::from(req_id.is_some()));
        out.extend_from_slice(&req_id.unwrap_or(0).to_be_bytes());
        out.extend_from_slice(BINARY_CHECKPOINT_MAGIC);
        out.extend_from_slice(&comp);
        Ok(out)
    };
    pub fn decode_binary_attached_frame(p: &[u8]) -> io::Result<(Option<u64>, BinaryAttachedPayload)> => {
        ret!(p.len() < 17 => Err(inv_data("binary attached frame too short")));
        ret!(&p[9..13] != BINARY_CHECKPOINT_MAGIC => Err(inv_data("unsupported binary attached magic")));
        let uncomp = u32::from_le_bytes(p[13..17].try_into().unwrap()) as usize;
        ret!(uncomp > MAX_DECOMPRESSED_CHECKPOINT_BYTES => Err(inv_data("decompressed checkpoint exceeds limit")));
        let req_id = (p[0] != 0).then(|| u64::from_be_bytes(p[1..9].try_into().unwrap()));
        let raw = lz4_flex::decompress_size_prepended(&p[13..]).map_err(inv_data)?;
        Ok((req_id, postcard::from_bytes(&raw).map_err(inv_data)?))
    };
    pub(crate) fn decode_base64_bytes(input: &[u8], strict: bool) -> Option<Vec<u8>> => {
        let map = |b| match b { b'-' => b'+', b'_' => b'/', _ => b };
        let cleaned: Vec<u8> = input.iter().copied().filter(|b| !b.is_ascii_whitespace()).map(map).collect();
        ret!(cleaned.is_empty() => (!strict).then(Vec::new));
        let cfg = base64::engine::general_purpose::PAD.with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent);
        let eng = base64::engine::GeneralPurpose::new(&base64::alphabet::STANDARD, cfg);
        let out = eng.decode(&cleaned).ok().or_else(|| {
            ret!(strict => None);
            let ok = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=');
            eng.decode(cleaned.into_iter().filter(ok).collect::<Vec<_>>()).ok()
        })?;
        (!strict || !out.is_empty()).then_some(out)
    };
}

pub_struct! {
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct MuxRequestEnvelope { req_id: u64, req: MuxRequest }
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct MuxSessionSummary {
        session_id: String, child_pid: i32, rows: u16, cols: u16, cwd: String, title: String,
        exited: bool, exit_code: i32, created_at_ms: i64,
        #[serde(default = "default_generation")] generation: u64,
        #[serde(default)] seq: u64,
        #[serde(default)] owner_client_id: Option<u64>,
    }
    #[derive(Debug, Clone, Serialize, Deserialize, Default)]
    pub struct GridRow { cells: Vec<TermCell>, wrapped: bool }
    #[derive(Debug, Clone, Serialize, Deserialize, Default)]
    #[serde(default)]
    pub struct GridCheckpoint {
        meta: GridMeta, cells: Vec<GridRow>, scrollback: Vec<GridRow>, scrollback_truncated: bool,
        alt_cells: Option<Vec<GridRow>>, hyperlinks: Vec<(u16, String)>,
        prompt_marks: Vec<PromptMark>, osc_raw: Vec<u8>,
    }
    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    pub struct MuxTerminalModes {
        in_alt_screen: bool, app_cursor_keys: bool, bracketed_paste: bool, mouse_tracking: u16,
        sgr_mouse: bool, alt_scroll: bool, cursor_visible: bool, cursor_row: usize, cursor_col: usize,
    }
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct MuxEventEnvelope { #[serde(default)] req_id: Option<u64>, event: MuxEvent }
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct BinaryAttachedPayload {
        session_id: String, child_pid: i32, exited: bool, exit_code: i32, generation: u64,
        seq: u64, owner_claimed: bool, checkpoint: GridCheckpoint,
    }
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct MuxOwnerTransferItem {
        session_id: String, expected_generation: u64,
    }
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct MuxTransferredSession {
        session_id: String, generation: u64, seq: u64, #[serde(default)] exited: bool,
    }
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct MuxSessionOwnerStatus {
        session_id: String, #[serde(default)] owner_client_id: Option<u64>,
        #[serde(default = "default_generation")] generation: u64, #[serde(default)] seq: u64,
        #[serde(default)] exited: bool,
    }
}

default_struct! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(default)]
    pub struct SavedCursorSnapshot {
        row: usize, col: usize, attr: TermCell, pending_wrap: bool, origin_mode: bool, auto_wrap: bool = true,
    }
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(default)]
    pub struct GridMeta {
        rows: usize = 24, cols: usize = 80, evicted_lines: usize, saved_main_cursor: SavedCursorSnapshot,
        in_alt_screen: bool, cursor_row: usize, cursor_col: usize, pending_wrap: bool, auto_wrap: bool = true,
        app_cursor_keys: bool, origin_mode: bool, mouse_tracking: u16, sgr_mouse: bool, alt_scroll: bool = true,
        saved_cursor: SavedCursorSnapshot, scroll_top: usize, scroll_bottom: usize = 23,
        cursor_visible: bool = true, last_visible_cursor: (usize, usize), bracketed_paste: bool,
        cur_attr: TermCell, last_graphic_char: Option<char>, title: String, cwd: String,
        palette: TerminalColorPalette, next_hyperlink_id: u16 = 1, command_running: bool,
        last_command_exit_code: Option<i32>, state: ParseStateSnapshot, csi_buf: String, csi_overflow: bool,
        dcs_buf: String, dcs_is_dcs: bool, utf8_buf: Vec<u8> = Vec::with_capacity(4), utf8_expected: usize,
    }
}

pub_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub enum ParseStateSnapshot {
        #[default] Ground, Escape, EscapeIntermediate { byte: u8 }, Csi, Osc, OscEsc, DcsOrApc, DcsOrApcEsc,
    }
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum MuxRequest {
        Hello {
            protocol_version: u32, client_version: String, client_pid: u32,
            #[serde(default)] capabilities: Vec<String>,
            #[serde(default)] standby_readonly: bool,
        },
        Ping, ListSessions,
        Spawn {
            session_id: String, program: String, args: Vec<String>, cwd: String, envs: Vec<(String, String)>,
            rows: u16, cols: u16, #[serde(default)] initial_history_b64: Option<String>,
            #[serde(default)] divider_label: Option<String>, #[serde(default)] seed_to_scrollback_only: bool,
        },
        Attach {
            session_id: String, #[serde(default = "default_true")] claim_input: bool,
            #[serde(default)] prefer_checkpoint: bool,
            #[serde(default)] strict_readonly: bool,
        },
        ClaimInput { session_id: String },
        TransferOwners {
            tx_id: String,
            target_client_id: u64,
            sessions: Vec<MuxOwnerTransferItem>,
            #[serde(default)]
            allow_recovery_reclaim: bool,
        },
        QueryTransfer {
            tx_id: String,
            #[serde(default)]
            session_ids: Vec<String>,
        },
        DetachSession { session_id: String },
        WriteInputOp {
            session_id: String,
            op_id: String,
            data_b64: String,
            #[serde(default)]
            expected_generation: Option<u64>,
        },
        QueryWriteOp {
            session_id: String,
            op_id: String,
        },
        Resize { session_id: String, rows: u16, cols: u16 },
        SetPalette { session_id: String, fg: (u8, u8, u8), bg: (u8, u8, u8), cursor: (u8, u8, u8) },
        Kill { session_id: String }, ClientDetach { reason: String, grace_secs: u64 }, ShutdownIfIdle,
        HotExecUpgrade {
            binary_path: String,
            #[serde(default)]
            expected_version: Option<String>,
            #[serde(default)]
            tx_id: Option<String>,
            #[serde(default)]
            expected_exec_generation: Option<u64>,
        },
    }
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum MuxEvent {
        Welcome {
            protocol_version: u32, daemon_version: String, daemon_pid: u32, sessions: Vec<MuxSessionSummary>,
            #[serde(default)] daemon_generation: String, #[serde(default)] daemon_build_id: String,
            #[serde(default)] capabilities: Vec<String>,
            #[serde(default)] exec_generation: u64,
            #[serde(default)] last_tx_id: Option<String>,
            #[serde(default)] client_id: u64,
        },
        Pong {
            protocol_version: u32, daemon_version: String, daemon_pid: u32, live_sessions: usize,
            total_sessions: usize, #[serde(default)] daemon_generation: String, #[serde(default)] daemon_build_id: String,
            #[serde(default)] exec_generation: u64,
            #[serde(default)] last_tx_id: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")] daemon_exe_sha256: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")] daemon_build: Option<u64>,
        },
        SessionList { sessions: Vec<MuxSessionSummary> },
        Spawned { session_id: String, child_pid: i32, rows: u16, cols: u16 },
        Attached {
            session_id: String, child_pid: i32, rows: u16, cols: u16, cwd: String, title: String,
            exited: bool, exit_code: i32,
            #[serde(default)] seed_history_b64: Option<String>,
            #[serde(default)] seed_divider: Option<String>,
            #[serde(default)] seed_scrollback_only: bool,
            #[serde(default)] replay_b64: String,
            #[serde(default)] used_raw_only: bool,
            #[serde(default)] modes: Option<MuxTerminalModes>,
            #[serde(default = "default_generation")] generation: u64,
            #[serde(default)] seq: u64, #[serde(default)] owner_claimed: bool,
            #[serde(default)] checkpoint: Option<Box<GridCheckpoint>>, #[serde(default)] used_binary_checkpoint: bool,
        },
        InputClaimed {
            session_id: String, owner_claimed: bool, #[serde(default = "default_generation")] generation: u64,
            seq: u64, #[serde(default = "default_true")] was_subscribed: bool, rows: u16, cols: u16,
        },
        OwnersTransferred {
            tx_id: String,
            target_client_id: u64,
            sessions: Vec<MuxTransferredSession>,
        },
        TransferStatus {
            tx_id: String,
            committed: bool,
            #[serde(default)]
            target_client_id: Option<u64>,
            sessions: Vec<MuxSessionOwnerStatus>,
        },
        WriteInputAck {
            session_id: String,
            op_id: String,
            accepted: bool,
            #[serde(default)]
            deduplicated: bool,
            #[serde(default)]
            bytes_written: usize,
            #[serde(default = "default_generation")]
            generation: u64,
        },
        WriteOpStatus {
            session_id: String,
            op_id: String,
            committed: bool,
            #[serde(default)]
            bytes_written: usize,
        },
        ResyncRequired { session_id: String, reason: String, current_seq: u64 },
        Exited { session_id: String, exit_code: i32 },
        HotExecScheduled { pid: u32, target_binary: String, session_count: usize },
        Ack { request: String }, Error { request: String, message: String },
    }
}

impl GridRow {
    fwd! { fn pub fn blank(cols: usize) -> Self => Self { cells: vec![TermCell::default(); cols], wrapped: false }; }
    fwd! { pub fn trimmed(&self) -> Self => { let d = TermCell::default(); let e = self.cells.iter().rposition(|c| *c != d).map_or(0, |i| i + 1); Self { cells: self.cells[..e].to_vec(), wrapped: self.wrapped } }; }
}

pub fn write_frame_no_flush<W: Write>(writer: &mut W, tag: u8, payload: &[u8]) -> io::Result<()> {
    let n = payload.len();
    ret!(n > MAX_FRAME_LEN => Err(io::Error::new(io::ErrorKind::InvalidInput, format!("mux frame too large: {n} bytes"))));
    let mut hdr = [tag, 0, 0, 0, 0];
    hdr[1..5].copy_from_slice(&(n as u32).to_be_bytes());
    writer.write_all(&hdr)?;
    when!(n > 0 => writer.write_all(payload)?);
    Ok(())
}

pub fn read_frame_into<R: Read>(reader: &mut R, payload: &mut Vec<u8>) -> io::Result<Option<u8>> {
    let (mut hdr, mut filled) = ([0u8; 5], 0);
    while filled < 5 {
        match reader.read(&mut hdr[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated header",
                ))
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    ret!(len > MAX_FRAME_LEN => Err(inv_data(format!("mux frame exceeds cap: {len} bytes"))));
    payload.clear();
    when!(payload.capacity() > 512 * 1024 && len <= 64 * 1024 => payload.shrink_to(64 * 1024));
    if len > 0 {
        payload.resize(len, 0);
        reader.read_exact(payload)?;
    }
    Ok(Some(hdr[0]))
}
