use std::io::{self, Read, Write};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// Maximum number of file descriptors transferred in a single `SCM_RIGHTS` control message.
pub const MAX_SCM_RIGHTS_FDS: usize = 32;

/// Send an arbitrary byte payload together with `fds` over a `UnixStream` using `SCM_RIGHTS`.
///
/// Wire format:
/// 1. One `sendmsg` packet carrying a 12-byte header `[magic="SFD1", payload_len: u32 BE, fd_count: u32 BE]`
///    plus the `SCM_RIGHTS` ancillary data containing `fds`.
/// 2. The raw `payload` bytes written sequentially to the stream.
pub fn send_fds_with_payload(stream: &UnixStream, payload: &[u8], fds: &[RawFd]) -> io::Result<()> {
    if fds.len() > MAX_SCM_RIGHTS_FDS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("too many fds for SCM_RIGHTS: {} > {MAX_SCM_RIGHTS_FDS}", fds.len()),
        ));
    }
    let mut hdr = [0u8; 12];
    hdr[..4].copy_from_slice(b"SFD1");
    hdr[4..8].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    hdr[8..12].copy_from_slice(&(fds.len() as u32).to_be_bytes());

    let mut iov = libc::iovec {
        iov_base: hdr.as_mut_ptr().cast(),
        iov_len: hdr.len(),
    };

    let fds_bytes = std::mem::size_of_val(fds);
    let cmsg_space = if fds.is_empty() {
        0
    } else {
        unsafe { libc::CMSG_SPACE(fds_bytes as u32) as usize }
    };
    let mut cmsg_buf = vec![0u8; cmsg_space];

    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if !fds.is_empty() {
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_space as _;
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            if cmsg.is_null() {
                return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
            }
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(fds_bytes as u32) as _;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                fds_bytes,
            );
        }
    }

    loop {
        let n = unsafe { libc::sendmsg(stream.as_raw_fd(), &msg, 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if (n as usize) != hdr.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!("short sendmsg header write: {n} != {}", hdr.len()),
            ));
        }
        break;
    }

    if !payload.is_empty() {
        let mut s = stream;
        s.write_all(payload)?;
        s.flush()?;
    }
    Ok(())
}

/// Receive a payload and attached file descriptors sent by [`send_fds_with_payload`].
pub fn recv_fds_with_payload(
    stream: &UnixStream,
    max_payload_bytes: usize,
) -> io::Result<(Vec<u8>, Vec<RawFd>)> {
    let mut hdr = [0u8; 12];
    let mut iov = libc::iovec {
        iov_base: hdr.as_mut_ptr().cast(),
        iov_len: hdr.len(),
    };
    let cmsg_space = unsafe {
        libc::CMSG_SPACE((MAX_SCM_RIGHTS_FDS * std::mem::size_of::<RawFd>()) as u32) as usize
    };
    let mut cmsg_buf = vec![0u8; cmsg_space];

    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_space as _;

    let n = loop {
        let rc = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msg, 0) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        break rc as usize;
    };
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "peer closed before sending SCM_RIGHTS header",
        ));
    }

    let mut fds = Vec::new();
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data_ptr = libc::CMSG_DATA(cmsg);
                let hdr_len = data_ptr as usize - cmsg as usize;
                let total_len = (*cmsg).cmsg_len as usize;
                if total_len >= hdr_len {
                    let count = (total_len - hdr_len) / std::mem::size_of::<RawFd>();
                    for i in 0..count {
                        let mut fd: RawFd = -1;
                        std::ptr::copy_nonoverlapping(
                            data_ptr.add(i * std::mem::size_of::<RawFd>()),
                            (&mut fd as *mut RawFd).cast::<u8>(),
                            std::mem::size_of::<RawFd>(),
                        );
                        if fd >= 0 {
                            let _ = libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                            fds.push(fd);
                        }
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }

    let close_all = |fds: &[RawFd]| {
        for &fd in fds {
            if fd >= 0 {
                unsafe { libc::close(fd) };
            }
        }
    };

    if n < hdr.len() {
        let mut s = stream;
        if let Err(e) = s.read_exact(&mut hdr[n..]) {
            close_all(&fds);
            return Err(e);
        }
    }
    if &hdr[..4] != b"SFD1" {
        close_all(&fds);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid SCM_RIGHTS frame magic",
        ));
    }
    let payload_len = u32::from_be_bytes(hdr[4..8].try_into().unwrap()) as usize;
    let expected_fds = u32::from_be_bytes(hdr[8..12].try_into().unwrap()) as usize;
    if payload_len > max_payload_bytes {
        close_all(&fds);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("SCM_RIGHTS payload {payload_len} exceeds limit {max_payload_bytes}"),
        ));
    }
    if fds.len() != expected_fds {
        close_all(&fds);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("SCM_RIGHTS fd count mismatch: expected {expected_fds}, got {}", fds.len()),
        ));
    }

    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        let mut s = stream;
        if let Err(e) = s.read_exact(&mut payload) {
            close_all(&fds);
            return Err(e);
        }
    }
    Ok((payload, fds))
}

/// Atomically swap two filesystem paths (e.g. `.app` bundles) in a single APFS kernel syscall
/// via `renamex_np(..., RENAME_SWAP)` on macOS.
///
/// Returns `Ok(true)` if the atomic swap succeeded, or `Ok(false)` if the filesystem does not
/// support `RENAME_SWAP` (`ENOTSUP` / `EXDEV`) so callers can fall back to durable two-step rename.
pub fn atomic_swap_paths_apfs(staging: &Path, target: &Path) -> Result<bool> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let a = CString::new(staging.as_os_str().as_bytes())
            .with_context(|| format!("invalid staging path {}", staging.display()))?;
        let b = CString::new(target.as_os_str().as_bytes())
            .with_context(|| format!("invalid target path {}", target.display()))?;
        let rc = unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) };
        if rc == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if matches!(
            err.raw_os_error(),
            Some(libc::ENOTSUP | libc::EXDEV | libc::ENOSYS)
        ) {
            return Ok(false);
        }
        bail!(
            "renamex_np(RENAME_SWAP) failed swapping {} <-> {}: {err}",
            staging.display(),
            target.display()
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (staging, target);
        Ok(false)
    }
}

/// Frame helper for writing a length-prefixed binary `HostSurfaceProtocol v1` message (`HSP1`).
pub fn write_surface_frame<W: Write, T: Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    let payload = postcard::to_allocvec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let mut hdr = [0u8; 8];
    hdr[..4].copy_from_slice(b"HSP1");
    hdr[4..8].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    w.write_all(&hdr)?;
    w.write_all(&payload)?;
    w.flush()
}

/// Frame helper for reading a length-prefixed binary `HostSurfaceProtocol v1` message (`HSP1`).
pub fn read_surface_frame<R: Read, T: for<'de> Deserialize<'de>>(
    r: &mut R,
    max_bytes: usize,
) -> io::Result<Option<T>> {
    let mut hdr = [0u8; 8];
    let mut got = 0usize;
    while got < hdr.len() {
        match r.read(&mut hdr[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated HSP1 header",
                ));
            }
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    if &hdr[..4] != b"HSP1" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid HSP1 frame magic",
        ));
    }
    let len = u32::from_be_bytes(hdr[4..8].try_into().unwrap()) as usize;
    if len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("HSP1 frame {len} exceeds cap {max_bytes}"),
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    let msg = postcard::from_bytes(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(Some(msg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::io::FromRawFd;

    #[test]
    fn scm_rights_passes_multiple_fds_and_payload_intact() {
        let (tx, rx) = UnixStream::pair().expect("UnixStream::pair");
        let dir = std::env::temp_dir().join(format!("snaildock-sfd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let f1_path = dir.join("f1.txt");
        let f2_path = dir.join("f2.txt");
        fs::write(&f1_path, b"alpha-fd-payload").unwrap();
        fs::write(&f2_path, b"beta-fd-payload").unwrap();
        let f1 = fs::File::open(&f1_path).unwrap();
        let f2 = fs::File::open(&f2_path).unwrap();

        let payload = vec![0xABu8; 8192];
        let payload_tx = payload.clone();
        let fd1 = f1.as_raw_fd();
        let fd2 = f2.as_raw_fd();
        let sender = std::thread::spawn(move || {
            send_fds_with_payload(&tx, &payload_tx, &[fd1, fd2]).unwrap();
        });
        let (got_payload, got_fds) = recv_fds_with_payload(&rx, 1 << 20).unwrap();
        sender.join().unwrap();
        drop(f1);
        drop(f2);
        assert_eq!(got_payload, payload);
        assert_eq!(got_fds.len(), 2);

        let mut rf1 = unsafe { fs::File::from_raw_fd(got_fds[0]) };
        let mut rf2 = unsafe { fs::File::from_raw_fd(got_fds[1]) };
        let (mut s1, mut s2) = (String::new(), String::new());
        rf1.read_to_string(&mut s1).unwrap();
        rf2.read_to_string(&mut s2).unwrap();
        assert_eq!(s1, "alpha-fd-payload");
        assert_eq!(s2, "beta-fd-payload");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apfs_atomic_swap_swaps_directories_in_one_call() {
        let dir = std::env::temp_dir().join(format!("snaildock-apfs-swap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let a = dir.join("A.app");
        let b = dir.join("B.app");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("ver"), b"v2").unwrap();
        fs::write(b.join("ver"), b"v1").unwrap();

        let swapped = atomic_swap_paths_apfs(&a, &b).unwrap();
        if cfg!(target_os = "macos") {
            assert!(swapped);
            assert_eq!(fs::read_to_string(b.join("ver")).unwrap(), "v2");
            assert_eq!(fs::read_to_string(a.join("ver")).unwrap(), "v1");
            // Instant rollback by swapping again!
            assert!(atomic_swap_paths_apfs(&a, &b).unwrap());
            assert_eq!(fs::read_to_string(b.join("ver")).unwrap(), "v1");
            assert_eq!(fs::read_to_string(a.join("ver")).unwrap(), "v2");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hsp1_surface_frame_roundtrips_all_update_actions_and_core_messages() {
        use std::collections::BTreeMap;
        use snaildock_domain::{
            ComponentRuntimeDto, DeferredComponentDto, HandoffEnvelope, OpAckRecord,
            OpCommitStatus, ReadyToPresentToken, ReleaseSummaryDto, RemoteCursorStyle,
            RemoteDisplayInfo, RemoteImeEvent, RemoteInputEvent, RemoteMenu, RemoteMenuItem,
            RemoteModifiers, RemoteMouseButton, RemoteWindowAction, RemoteWindowDescriptor,
            SequencedInputEvent, ShellToWorker, SurfaceBackingKind, SurfaceSlotMeta,
            UnknownSideEffectNotice, UpdateErrorDto, UpdateOperation, UpdatePhase,
            UpdatePolicyDto, UpdateSnapshotDto, WorkerActivityReport, WorkerRole, WorkerToShell,
            WorkerUpdateAction,
        };

        let mut buf = Vec::new();
        let worker_msgs: Vec<WorkerToShell> = vec![
            WorkerToShell::Hello {
                worker_version: "0.1.7".into(),
                build_id: "b9".into(),
                protocol_version: 1,
                worker_pid: 42,
            },
            WorkerToShell::FrameReady {
                window_id: 1,
                slot_index: 0,
                frame_seq: 12,
                resize_token: 3,
                logical_width: 1280.0,
                logical_height: 800.0,
                is_first_frame: true,
            },
            WorkerToShell::ReadyToPresent(ReadyToPresentToken {
                tx_id: "tx-1".into(),
                handoff_revision: 2,
                window_id: 1,
                topology_epoch: 1,
                resize_token: 3,
                surface_generation: 1,
                frame_seq: 12,
                slot_index: 0,
                handoff_consumed: true,
            }),
            WorkerToShell::UpdateImeAnchor {
                window_id: 1,
                focused: true,
                caret_x: 10.0,
                caret_y: 20.0,
                caret_w: 2.0,
                caret_h: 16.0,
                has_marked_text: false,
            },
            WorkerToShell::SetCursor {
                style: RemoteCursorStyle::IBeam,
            },
            WorkerToShell::SetWindowTitle {
                window_id: 1,
                title: "SnailDock".into(),
            },
            WorkerToShell::OpenWindow {
                request_id: 1,
                kind: "secondary".into(),
                title: "Files".into(),
                width: 800.0,
                height: 600.0,
                fullscreen: false,
                borderless_fullscreen: false,
            },
            WorkerToShell::CloseWindow { window_id: 2 },
            WorkerToShell::WindowAction {
                window_id: 1,
                action: RemoteWindowAction::Activate,
            },
            WorkerToShell::SyncWebView {
                window_id: 1,
                visible: true,
                x: 0.0,
                y: 0.0,
                w: 400.0,
                h: 300.0,
                url: Some("https://example.com".into()),
                dark: true,
            },
            WorkerToShell::ClipboardWrite {
                text: "hello".into(),
            },
            WorkerToShell::HapticFeedback,
            WorkerToShell::OpenExternalUrl {
                url: "https://example.com".into(),
            },
            WorkerToShell::RevealInFinder {
                path: "/tmp".into(),
            },
            WorkerToShell::HandoffExported {
                tx_id: "tx-1".into(),
                handoff_revision: 1,
                last_input_seq: 5,
                applied_seq_by_window: BTreeMap::from([(1, 5)]),
                last_received_input_seq: 5,
                coherent: true,
                incoherence_reason: None,
                op_acks: vec![OpAckRecord {
                    op_id: "op-1".into(),
                    input_seq: 5,
                    window_id: 1,
                    status: OpCommitStatus::Committed,
                    detail: None,
                }],
                envelope: HandoffEnvelope::default(),
            },
            WorkerToShell::Heartbeat {
                mono_ms: 1234,
                frame_count: 10,
                generation_id: 2,
            },
            WorkerToShell::RequestQuit,
            WorkerToShell::SetMenus {
                menus: vec![RemoteMenu {
                    name: "File".into(),
                    items: vec![
                        RemoteMenuItem::Action {
                            name: "New".into(),
                            action_id: 1,
                            key_equivalent: Some("n".into()),
                            modifiers: RemoteModifiers {
                                platform: true,
                                ..Default::default()
                            },
                        },
                        RemoteMenuItem::Separator,
                    ],
                }],
            },
            // Every WorkerUpdateAction variant must survive postcard (non-self-describing) framing.
            WorkerToShell::UpdateAction(WorkerUpdateAction::Check),
            WorkerToShell::UpdateAction(WorkerUpdateAction::Prepare),
            WorkerToShell::UpdateAction(WorkerUpdateAction::Apply),
            WorkerToShell::UpdateAction(WorkerUpdateAction::Cancel { tx_id: None }),
            WorkerToShell::UpdateAction(WorkerUpdateAction::Cancel {
                tx_id: Some("tx-c".into()),
            }),
            WorkerToShell::UpdateAction(WorkerUpdateAction::Retry { tx_id: None }),
            WorkerToShell::UpdateAction(WorkerUpdateAction::Retry {
                tx_id: Some("tx-r".into()),
            }),
            WorkerToShell::UpdateAction(WorkerUpdateAction::ReloadUi),
            WorkerToShell::UpdateAction(WorkerUpdateAction::RestartShell { silent: false }),
            WorkerToShell::UpdateAction(WorkerUpdateAction::RestartShell { silent: true }),
            WorkerToShell::UpdateAction(WorkerUpdateAction::SyncPolicy(UpdatePolicyDto {
                auto_check: true,
                auto_install: false,
                allow_background_shell_restart: true,
                check_interval_secs: 600,
                proxy_mode: "system".into(),
                proxy_custom_url: String::new(),
            })),
            WorkerToShell::InputApplied {
                last_applied_seq: 5,
                window_id: Some(1),
                applied_seq: Some(5),
                applied_window_seq: Some(5),
                op_acks: vec!["op-1".into()],
                op_outcomes: vec![],
            },
            WorkerToShell::MainThreadPong {
                probe_id: 9,
                frame_count: 12,
                last_applied_input_seq: 5,
                applied_seq_by_window: BTreeMap::from([(1, 5)]),
            },
            WorkerToShell::AuthorityAck {
                tx_id: "tx-1".into(),
                generation_id: 2,
                ok: true,
                detail: None,
            },
            WorkerToShell::ActivityState {
                request_id: Some(7),
                report: WorkerActivityReport {
                    active_modal: false,
                    dirty_unsaved_draft: true,
                    in_flight_document_save: false,
                    ime_marked_text: false,
                    window_ids: vec![1],
                    report_revision: 3,
                    captured_at_mono_ms: 999,
                },
            },
            WorkerToShell::PromptForPaths {
                request_id: 11,
                files: false,
                directories: true,
                multiple: false,
                prompt: Some("选择已有项目文件夹".into()),
            },
            WorkerToShell::PromptForNewPath {
                request_id: 12,
                directory: "/tmp".into(),
                suggested_name: Some("out.txt".into()),
            },
        ];

        for msg in &worker_msgs {
            write_surface_frame(&mut buf, msg).expect("encode WorkerToShell");
        }
        let mut cur = io::Cursor::new(&buf);
        for expected in &worker_msgs {
            let decoded: WorkerToShell = read_surface_frame(&mut cur, 1 << 20)
                .expect("decode WorkerToShell")
                .expect("frame present");
            assert_eq!(&decoded, expected);
        }
        assert!(read_surface_frame::<_, WorkerToShell>(&mut cur, 1 << 20)
            .unwrap()
            .is_none());

        let mut sbuf = Vec::new();
        let shell_msgs: Vec<ShellToWorker> = vec![
            ShellToWorker::HelloAck {
                protocol_version: 1,
                shell_version: "0.1.7".into(),
                shell_abi_version: 1,
                worker_role: WorkerRole::Active,
                generation_id: 1,
                backing_kind: SurfaceBackingKind::IoSurfaceMachPort,
                displays: vec![RemoteDisplayInfo {
                    display_id: 1,
                    uuid: "00000000-0000-0000-0000-000000000000".into(),
                    x: 0.0,
                    y: 0.0,
                    width: 1440.0,
                    height: 900.0,
                    scale_factor: 2.0,
                    is_primary: true,
                }],
                windows: vec![RemoteWindowDescriptor {
                    window_id: 1,
                    kind: "main".into(),
                    title: "SnailDock".into(),
                    x: 0.0,
                    y: 0.0,
                    logical_width: 1200.0,
                    logical_height: 800.0,
                    scale_factor: 2.0,
                    is_fullscreen: false,
                    is_borderless_fullscreen: false,
                    is_active: true,
                    is_minimized: false,
                    is_dark_mode: true,
                    display_id: 1,
                }],
            },
            ShellToWorker::SurfaceAllocated {
                window_id: 1,
                logical_width: 1200.0,
                logical_height: 800.0,
                scale_factor: 2.0,
                resize_token: 1,
                surface_generation: 1,
                slots: vec![SurfaceSlotMeta {
                    slot_index: 0,
                    mach_tag: 1,
                    bucket_width: 2432,
                    bucket_height: 1664,
                }],
            },
            ShellToWorker::Input(SequencedInputEvent {
                input_seq: 1,
                window_id: 1,
                event: RemoteInputEvent::MouseDown {
                    button: RemoteMouseButton::Left,
                    x: 10.0,
                    y: 20.0,
                    click_count: 1,
                    modifiers: RemoteModifiers::default(),
                },
                event_id: "ev-1".into(),
                epoch: 1,
            }),
            ShellToWorker::Input(SequencedInputEvent {
                input_seq: 2,
                window_id: 1,
                event: RemoteInputEvent::Ime(RemoteImeEvent::InsertText {
                    text: "你好".into(),
                }),
                event_id: "ev-2".into(),
                epoch: 1,
            }),
            ShellToWorker::UpdateSnapshot(UpdateSnapshotDto {
                schema_version: 1,
                seq: 4,
                live_probed: true,
                tx_id: Some("tx-1".into()),
                operation: Some(UpdateOperation::Check),
                phase: UpdatePhase::PartialCompatible,
                result: "partial_compatible".into(),
                retry_after_epoch: Some(100),
                downloaded_bytes: 10,
                expected_bytes: 20,
                available_release: Some(ReleaseSummaryDto {
                    release_id: "rel-1".into(),
                    channel: "stable".into(),
                    version: "0.1.7".into(),
                    build: 9,
                    release_tag: "v0.1.7".into(),
                    published_at: None,
                    archive_size: Some(100),
                }),
                staged_release: None,
                installed_release: None,
                desired_release: None,
                runtime_components: vec![ComponentRuntimeDto {
                    role: "shell".into(),
                    version: "0.1.7".into(),
                    build: 9,
                    build_id: "b9".into(),
                    component_hash: "abc".into(),
                    pid: Some(123),
                    exec_generation: 0,
                    health: "healthy".into(),
                    protocol_summary: "{}".into(),
                    release_id: Some("rel-1".into()),
                    bootstrap_id: None,
                    pid_start_identity: Some("123:456".into()),
                    writer_epoch: 1,
                }],
                shell_restart_required: false,
                bundle_sync_pending: false,
                deferred_reason: None,
                can_cancel: false,
                error: Some(UpdateErrorDto {
                    code: "none".into(),
                    stage: "check".into(),
                    retryable: true,
                    display_message: "ok".into(),
                }),
                unknown_side_effects: vec![UnknownSideEffectNotice {
                    window_id: 1,
                    input_seq: 1,
                    event_id: "ev-1".into(),
                    summary: "test".into(),
                }],
                deferred_components: vec![DeferredComponentDto {
                    role: "muxd".into(),
                    reason: "active".into(),
                }],
                partial_compatible: true,
                next_action: "none".into(),
                code_compatible_release: None,
            }),
            ShellToWorker::PromptForPathsResult {
                request_id: 11,
                paths: Some(vec!["/Users/demo/projects/repo".into()]),
            },
            ShellToWorker::PromptForPathsResult {
                request_id: 12,
                paths: None,
            },
            ShellToWorker::PromptForNewPathResult {
                request_id: 13,
                path: Some("/tmp/out.txt".into()),
            },
            ShellToWorker::Shutdown,
        ];

        for msg in &shell_msgs {
            write_surface_frame(&mut sbuf, msg).expect("encode ShellToWorker");
        }
        let mut scur = io::Cursor::new(&sbuf);
        for expected in &shell_msgs {
            let decoded: ShellToWorker = read_surface_frame(&mut scur, 1 << 20)
                .expect("decode ShellToWorker")
                .expect("frame present");
            assert_eq!(&decoded, expected);
        }
        assert!(read_surface_frame::<_, ShellToWorker>(&mut scur, 1 << 20)
            .unwrap()
            .is_none());
    }
}
