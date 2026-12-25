use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
pub use snaildock_sys::{
    connect_unix_with_retry, monotonic_ms, parse_codesign_identity, read_app_bundle_identifier,
    write_atomic_durable, EXPECTED_BUNDLE_IDENTIFIER, REQUIRED_MACOS_BUNDLE_BINARIES,
};

use crate::lock_cell;

pub struct SingleInstanceLockGuard {
    file: File,
}

impl Drop for SingleInstanceLockGuard {
    fn drop(&mut self) {
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

static GLOBAL_INSTANCE_LOCK: OnceLock<Mutex<Option<SingleInstanceLockGuard>>> = OnceLock::new();

pub fn try_acquire_instance_lock_at(
    dir: &Path,
) -> std::result::Result<SingleInstanceLockGuard, Option<u32>> {
    let _ = fs::create_dir_all(dir);
    let mut o = OpenOptions::new();
    o.create(true)
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .mode(0o600);
    let mut f = o.open(dir.join(".instance.lock")).map_err(|_| None)?;
    if !snaildock_sys::try_flock_exclusive(&f).unwrap_or(false) {
        let mut raw = String::new();
        let _ = (f.seek(SeekFrom::Start(0)), f.read_to_string(&mut raw));
        let pid = serde_json::from_str::<serde_json::Value>(&raw)
            .ok()
            .and_then(|v| v["pid"].as_u64())
            .map(|p| p as u32);
        return Err(pid);
    }
    let meta = serde_json::json!({
        "pid": std::process::id(), "version": env!("CARGO_PKG_VERSION"),
        "started_at": chrono::Utc::now().to_rfc3339(), "mono_ms": monotonic_ms(),
    });
    if let Ok(b) = serde_json::to_vec_pretty(&meta) {
        let _ = (
            f.set_len(0),
            f.seek(SeekFrom::Start(0)),
            f.write_all(&b),
            f.sync_all(),
        );
    }
    Ok(SingleInstanceLockGuard { file: f })
}

pub fn acquire_global_instance_lock(wait_ms: u64) -> std::result::Result<(), Option<u32>> {
    let mut g = lock_cell(&GLOBAL_INSTANCE_LOCK);
    if g.is_some() {
        return Ok(());
    }
    let (dir, dl) = (
        crate::app_data_dir(),
        Instant::now() + Duration::from_millis(wait_ms),
    );
    loop {
        match try_acquire_instance_lock_at(&dir) {
            Ok(lk) => {
                *g = Some(lk);
                return Ok(());
            }
            Err(o) if Instant::now() >= dl => return Err(o),
            Err(_) => std::thread::sleep(Duration::from_millis(25)),
        }
    }
}

pub fn release_global_instance_lock() {
    if let Some(s) = GLOBAL_INSTANCE_LOCK.get() {
        *s.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

pub fn expected_publisher_team_identifier() -> Option<String> {
    snaildock_sys::resolve_expected_team_identifier(crate::current_app_bundle_path().as_deref())
}

pub fn verify_macos_app_bundle_signature_and_arch(
    app_bundle: &Path,
    expected_version: Option<&str>,
    enforce_codesign: bool,
) -> Result<(String, String, Option<String>)> {
    let t = expected_publisher_team_identifier();
    snaildock_sys::verify_macos_app_bundle_signature_and_arch_with_team(
        app_bundle,
        expected_version,
        t.as_deref(),
        enforce_codesign,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn test_instance_flock_and_socket_retry() {
        let dir = crate::test_tmp_dir("flock");
        let lock = try_acquire_instance_lock_at;
        let g1 = lock(&dir).expect("first lock");
        assert_eq!(lock(&dir).err().unwrap(), Some(std::process::id()));
        drop(g1);
        drop(lock(&dir).expect("lock after drop"));

        let (sock, t0, wait) = (dir.join("ctl.sock"), Instant::now(), Duration::from_secs(2));
        assert!(connect_unix_with_retry(&sock, wait).is_err());
        assert!(t0.elapsed() < Duration::from_millis(150));

        if let Ok(stale) = std::os::unix::net::UnixListener::bind(&sock) {
            drop(stale);
            let sb = sock.clone();
            let th = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(80));
                let _ = fs::remove_file(&sb);
                if let Ok(l) = std::os::unix::net::UnixListener::bind(&sb) {
                    let _ = l.accept();
                }
            });
            match connect_unix_with_retry(&sock, wait) {
                Ok(_) => drop(th.join()),
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => drop(th),
                Err(e) => panic!("expected retry connect, got {e:?}"),
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_codesign_identity_and_bundle_verification() {
        for (raw, eid, et) in [
            ("Executable=/Applications/SnailDock.app/Contents/MacOS/snaildock\nIdentifier=com.isnailbook.snaildock\nTeamIdentifier=ABC123XYZ9\n", Some("com.isnailbook.snaildock"), Some("ABC123XYZ9")),
            ("Identifier=com.isnailbook.snaildock\nSignature=adhoc\nTeamIdentifier=not set\n", Some("com.isnailbook.snaildock"), None),
        ] {
            let (id, t) = parse_codesign_identity(raw);
            assert_eq!((id.as_deref(), t.as_deref()), (eid, et));
        }
        let base = crate::test_tmp_dir("bundle");
        let (st, canary) = (
            base.join("staging/SnailDock.app"),
            base.join("must-not-execute.flag"),
        );
        fs::create_dir_all(st.join("Contents")).unwrap();
        let wp = |bid: &str| {
            let xml = format!("<plist><dict><key>CFBundleIdentifier</key><string>{bid}</string><key>CFBundleShortVersionString</key><string>0.1.0</string></dict></plist>");
            fs::write(st.join("Contents/Info.plist"), xml).unwrap();
        };
        wp(EXPECTED_BUNDLE_IDENTIFIER);
        for (_, rel) in REQUIRED_MACOS_BUNDLE_BINARIES {
            let p = st.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, format!("#!/bin/sh\ntouch \"{}\"\n", canary.display())).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let v = verify_macos_app_bundle_signature_and_arch;
        let (bid, ver, _) = v(&st, Some("0.1.0"), false).unwrap();
        assert_eq!(
            (bid.as_str(), ver.as_str()),
            (EXPECTED_BUNDLE_IDENTIFIER, "0.1.0")
        );
        assert!(v(&st, Some("0.1.1"), false).is_err());
        #[cfg(target_os = "macos")]
        {
            assert!(v(&st, None, true).is_err());
            assert!(
                !canary.exists(),
                "untrusted candidate binary must never execute"
            );
        }
        wp("com.evil.spoof");
        assert!(v(&st, None, false).is_err());
        let _ = fs::remove_dir_all(&base);
    }
}
