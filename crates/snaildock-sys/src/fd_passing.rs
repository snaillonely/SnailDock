use std::io::{self, Read, Write};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;

use anyhow::{bail, Context, Result};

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

/// Atomically replace an installed macOS `.app` bundle (`target_app`) with a verified staged
/// `.app` bundle (`staging_app`), cleaning up the swapped-out previous bundle afterwards.
///
/// Uses APFS `renamex_np(..., RENAME_SWAP)` directly when on the same volume, falling back to
/// a sibling `/usr/bin/ditto` staging copy + swap when cross-volume (`EXDEV` / `ENOTSUP`).
/// Returns `Ok(shell_binary_changed)` indicating whether `Contents/MacOS/snaildock` changed.
pub fn sync_staged_app_bundle_atomic(staging_app: &Path, target_app: &Path) -> Result<bool> {
    let staging_exe = staging_app.join("Contents/MacOS/snaildock");
    let target_exe = target_app.join("Contents/MacOS/snaildock");
    if !staging_exe.is_file() {
        bail!(
            "staged app {} missing Contents/MacOS/snaildock",
            staging_app.display()
        );
    }
    if !target_app.is_dir() {
        bail!("target app bundle {} does not exist", target_app.display());
    }
    let shell_binary_changed = match (
        crate::sha256_file_hex(&staging_exe).ok(),
        target_exe
            .is_file()
            .then(|| crate::sha256_file_hex(&target_exe).ok())
            .flatten(),
    ) {
        (Some(a), Some(b)) => !a.eq_ignore_ascii_case(&b),
        _ => true,
    };

    if atomic_swap_paths_apfs(staging_app, target_app)? {
        // `staging_app` now holds the replaced old `.app` bundle; delete it to avoid disk bloat.
        let _ = std::fs::remove_dir_all(staging_app);
        return Ok(shell_binary_changed);
    }

    // Cross-volume or non-APFS fallback: stage a sibling copy in `target_app.parent()`, then swap.
    let parent = target_app
        .parent()
        .ok_or_else(|| anyhow::anyhow!("target app {} has no parent directory", target_app.display()))?;
    let name = target_app
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("SnailDock.app");
    let sibling = parent.join(format!(".{name}.swap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&sibling);

    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("/usr/bin/ditto")
            .arg(staging_app)
            .arg(&sibling)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .with_context(|| format!("ditto {} -> {}", staging_app.display(), sibling.display()))?;
        if !status.success() {
            let _ = std::fs::remove_dir_all(&sibling);
            bail!(
                "ditto failed copying {} -> {} ({status})",
                staging_app.display(),
                sibling.display()
            );
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        bail!("cross-volume .app bundle sync is only supported on macOS");
    }

    let swap_res: Result<()> = (|| {
        if atomic_swap_paths_apfs(&sibling, target_app)? {
            let _ = std::fs::remove_dir_all(&sibling);
            return Ok(());
        }
        let backup = parent.join(format!(".{name}.old-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&backup);
        std::fs::rename(target_app, &backup).with_context(|| {
            format!(
                "move existing {} -> backup {}",
                target_app.display(),
                backup.display()
            )
        })?;
        if let Err(err) = std::fs::rename(&sibling, target_app) {
            if let Err(rb_err) = std::fs::rename(&backup, target_app) {
                bail!(
                    "rename staged bundle into {} failed ({err}) AND rollback from {} failed ({rb_err})",
                    target_app.display(),
                    backup.display()
                );
            }
            return Err(err).with_context(|| {
                format!(
                    "rename staged bundle into {} failed (restored previous bundle from backup)",
                    target_app.display()
                )
            });
        }
        let _ = std::fs::remove_dir_all(&backup);
        Ok(())
    })();
    if let Err(err) = swap_res {
        let _ = std::fs::remove_dir_all(&sibling);
        return Err(err);
    }
    let _ = std::fs::remove_dir_all(staging_app);
    Ok(shell_binary_changed)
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
    fn sync_staged_app_bundle_swaps_and_detects_shell_binary_changes() {
        let dir = std::env::temp_dir().join(format!("snaildock-sync-app-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let staging = dir.join("slot/SnailDock.app");
        let target = dir.join("Applications/SnailDock.app");
        fs::create_dir_all(staging.join("Contents/MacOS")).unwrap();
        fs::create_dir_all(target.join("Contents/MacOS")).unwrap();
        fs::write(staging.join("Contents/MacOS/snaildock"), b"shell-v2-binary").unwrap();
        fs::write(target.join("Contents/MacOS/snaildock"), b"shell-v1-binary").unwrap();

        let changed = sync_staged_app_bundle_atomic(&staging, &target).unwrap();
        assert!(changed, "different shell binary must report changed=true");
        assert_eq!(
            fs::read(target.join("Contents/MacOS/snaildock")).unwrap(),
            b"shell-v2-binary"
        );
        assert!(
            !staging.exists(),
            "old swapped-out staging bundle must be cleaned up"
        );

        // Second sync with identical Tier 1 shell binary must still swap bundle and report changed=false.
        let staging2 = dir.join("slot2/SnailDock.app");
        fs::create_dir_all(staging2.join("Contents/MacOS")).unwrap();
        fs::write(staging2.join("Contents/MacOS/snaildock"), b"shell-v2-binary").unwrap();
        fs::write(staging2.join("Contents/Info.plist"), b"v2.1").unwrap();
        let changed2 = sync_staged_app_bundle_atomic(&staging2, &target).unwrap();
        assert!(!changed2, "identical shell binary must report changed=false");
        assert_eq!(
            fs::read_to_string(target.join("Contents/Info.plist")).unwrap(),
            "v2.1"
        );
        assert!(!staging2.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
