//! Shared POSIX daemon primitives used across Tier 3 daemons (`snaildock-muxd`, `snaildock-cored`):
//! non-blocking wake pipes, `FD_CLOEXEC` helpers, double-`fork()` + `setsid()` daemonization,
//! `--self-check` candidate binary preflight, and versioned LZ4 handoff framing.

use std::os::unix::io::RawFd;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Serialize};

/// Mark `fd` close-on-exec (`FD_CLOEXEC`).
pub fn set_fd_cloexec(fd: RawFd) {
    if fd >= 0 {
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
}

/// Clear `FD_CLOEXEC` on `fd` so it survives an intentional `execv` handoff.
pub fn clear_fd_cloexec(fd: RawFd) {
    if fd >= 0 {
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, 0);
        }
    }
}

/// Create a non-blocking, close-on-exec self-pipe `(read_fd, write_fd)` for waking `poll()` loops.
/// Returns `(-1, -1)` if pipe creation fails.
pub fn make_wake_pipe() -> (RawFd, RawFd) {
    let mut fds = [-1i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
        for fd in fds {
            set_fd_cloexec(fd);
            unsafe {
                let fl = libc::fcntl(fd, libc::F_GETFL, 0);
                if fl >= 0 {
                    libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                }
            }
        }
        (fds[0], fds[1])
    } else {
        (-1, -1)
    }
}

/// Wake a `poll()` loop waiting on the read end of a wake pipe.
pub fn signal_wake_pipe(wr: RawFd) {
    if wr >= 0 {
        let b = [1u8; 1];
        let _ = unsafe { libc::write(wr, b.as_ptr().cast(), 1) };
    }
}

/// Drain all pending wakeup bytes from the read end of a non-blocking wake pipe.
pub fn drain_wake_pipe(rd: RawFd) {
    if rd >= 0 {
        let mut buf = [0u8; 64];
        while unsafe { libc::read(rd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
    }
}

/// Detach the current process into an independent background daemon via POSIX double-`fork()` +
/// `setsid()`, `chdir("/")`, and `/dev/null` redirection on file descriptors `0`, `1`, and `2`.
pub fn daemonize_double_fork(label: &str) -> Result<()> {
    for first in [true, false] {
        let p = unsafe { libc::fork() };
        ensure!(p >= 0, "{label} daemonize fork failed");
        if p > 0 {
            std::process::exit(0);
        }
        if first && unsafe { libc::setsid() } < 0 {
            bail!("{label} setsid failed");
        }
    }
    let _ = std::env::set_current_dir("/");
    unsafe {
        let dn = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if dn >= 0 {
            for fd in [0, 1, 2] {
                libc::dup2(dn, fd);
            }
            if dn > 2 {
                libc::close(dn);
            }
        }
    }
    Ok(())
}

/// Execute `<binary> --self-check` and verify `ok == true`, `protocol_version`, `<schema_field>`,
/// and optional `version` before committing to an in-place `execv` or Blue-Green daemon upgrade.
pub fn preflight_daemon_self_check(
    label: &str,
    binary: &Path,
    expected_protocol_version: u32,
    schema_field: &str,
    expected_schema_version: u32,
    expected_version: Option<&str>,
) -> Result<()> {
    ensure!(
        binary.is_file(),
        "{label} target binary does not exist: {}",
        binary.display()
    );
    let out = Command::new(binary)
        .arg("--self-check")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed to run --self-check on {}", binary.display()))?;
    ensure!(
        out.status.success(),
        "{label} --self-check failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).with_context(|| format!("invalid {label} --self-check JSON"))?;
    ensure!(v["ok"] == true, "{label} --self-check did not report ok=true");
    ensure!(
        v["protocol_version"].as_u64() == Some(expected_protocol_version as u64),
        "{label} protocol_version mismatch in target binary"
    );
    ensure!(
        v[schema_field].as_u64() == Some(expected_schema_version as u64),
        "{label} {schema_field} mismatch in target binary"
    );
    if let Some(exp) = expected_version.filter(|s| !s.trim().is_empty()) {
        let got = v["version"].as_str().unwrap_or("");
        ensure!(
            got == exp,
            "{label} version mismatch: expected '{exp}', got '{got}'"
        );
    }
    Ok(())
}

/// Wrap raw serialized handoff bytes in `[4-byte magic][4-byte BE schema_version][LZ4 payload]`.
pub fn encode_lz4_handoff_frame(
    magic: &[u8; 4],
    schema_version: u32,
    raw_payload: &[u8],
) -> Vec<u8> {
    let comp = lz4_flex::compress_prepend_size(raw_payload);
    let mut out = Vec::with_capacity(8 + comp.len());
    out.extend_from_slice(magic);
    out.extend_from_slice(&schema_version.to_be_bytes());
    out.extend_from_slice(&comp);
    out
}

/// Verify `[4-byte magic][4-byte BE schema_version]` and decompress the LZ4 handoff payload.
pub fn decode_lz4_handoff_frame(
    label: &str,
    magic: &[u8; 4],
    expected_schema_version: u32,
    bytes: &[u8],
) -> Result<Vec<u8>> {
    ensure!(bytes.len() >= 12, "{label} handoff payload too short");
    ensure!(&bytes[..4] == magic, "invalid {label} handoff magic");
    let ver = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
    ensure!(
        ver == expected_schema_version,
        "unsupported {label} handoff schema version {ver}"
    );
    lz4_flex::decompress_size_prepended(&bytes[8..])
        .with_context(|| format!("decompress {label} handoff state"))
}

pub fn encode_lz4_handoff_json<T: Serialize>(
    magic: &[u8; 4],
    schema_version: u32,
    state: &T,
) -> Result<Vec<u8>> {
    let raw = serde_json::to_vec(state).context("serialize JSON handoff state")?;
    Ok(encode_lz4_handoff_frame(magic, schema_version, &raw))
}

pub fn decode_lz4_handoff_json<T: DeserializeOwned>(
    label: &str,
    magic: &[u8; 4],
    expected_schema_version: u32,
    bytes: &[u8],
) -> Result<T> {
    let raw = decode_lz4_handoff_frame(label, magic, expected_schema_version, bytes)?;
    serde_json::from_slice(&raw).with_context(|| format!("deserialize {label} JSON handoff state"))
}

pub fn encode_lz4_handoff_postcard<T: Serialize>(
    magic: &[u8; 4],
    schema_version: u32,
    state: &T,
) -> Result<Vec<u8>> {
    let raw = postcard::to_allocvec(state).context("serialize postcard handoff state")?;
    Ok(encode_lz4_handoff_frame(magic, schema_version, &raw))
}

pub fn decode_lz4_handoff_postcard<T: DeserializeOwned>(
    label: &str,
    magic: &[u8; 4],
    expected_schema_version: u32,
    bytes: &[u8],
) -> Result<T> {
    let raw = decode_lz4_handoff_frame(label, magic, expected_schema_version, bytes)?;
    postcard::from_bytes(&raw)
        .with_context(|| format!("deserialize {label} postcard handoff state"))
}
