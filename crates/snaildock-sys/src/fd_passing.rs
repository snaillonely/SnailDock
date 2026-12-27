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
}
