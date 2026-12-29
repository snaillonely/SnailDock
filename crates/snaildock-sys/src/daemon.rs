//! Shared POSIX daemon primitives used by `snaildock-muxd`:
//! non-blocking wake pipes, `FD_CLOEXEC` helper, and double-`fork()` + `setsid()` daemonization.

use std::os::unix::io::RawFd;

use anyhow::{bail, ensure, Result};

/// Mark `fd` close-on-exec (`FD_CLOEXEC`).
pub fn set_fd_cloexec(fd: RawFd) {
    if fd >= 0 {
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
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
