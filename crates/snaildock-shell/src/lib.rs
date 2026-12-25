pub mod host_macos;
pub mod orchestrator;
pub mod surface_pool;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(not(target_os = "macos"))]
use anyhow::bail;
use anyhow::{Context, Result};
use snaildock_domain::{ShellControlRequest, ShellControlResponse};
use snaildock_sys::{
    cored_socket_path, is_pid_alive, mux_socket_path, shell_control_socket_path,
    sync_staged_app_bundle_atomic, with_advisory_lock, ReleaseSlotStore,
};

pub use orchestrator::{
    DeferredShellUpgrade, HotSwapOutcome, OrchestratorConfig, ShellOrchestrator, ShellPresenter,
};
pub use surface_pool::{WindowSwapchain, WorkerSurfacePool};

/// Resolve helper binary inside `.app/Contents/Helpers/` (including embedded `LSBackgroundOnly`
/// helper `.app` bundles) or sibling `target/{debug,release}/` directory when running via `cargo run`.
pub fn resolve_bundled_helper_binary(bin_name: &str, helper_app: Option<&str>) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe_dir = exe.parent()?;
    // 1. Inside macOS .app bundle: Contents/Helpers/<Helper>.app/Contents/MacOS/<bin> or Contents/Helpers/<bin>
    if let Some(contents) = exe_dir.parent() {
        if let Some(app_name) = helper_app {
            let nested = contents
                .join("Helpers")
                .join(app_name)
                .join("Contents/MacOS")
                .join(bin_name);
            if nested.is_file() {
                return Some(nested);
            }
        }
        let helper_bin = contents.join("Helpers").join(bin_name);
        if helper_bin.is_file() {
            return Some(helper_bin);
        }
    }
    // 2. Sibling binary in target/{debug,release}/ when running outside a .app bundle
    let sibling = exe_dir.join(bin_name);
    if sibling.is_file() {
        return Some(sibling);
    }
    None
}

/// Ensure Tier 3a (`snaildock-muxd`) and Tier 3b (`snaildock-cored`) are running before booting Tier 2.
pub fn ensure_tier3_daemons_running(data_dir: &Path, store: &ReleaseSlotStore) -> (PathBuf, PathBuf) {
    let shell_ver = env!("CARGO_PKG_VERSION");
    let mux_sock = mux_socket_path();
    if UnixStream::connect(&mux_sock).is_err() {
        if let Some(fb) = resolve_bundled_helper_binary("snaildock-muxd", Some("SnailDockMuxd.app"))
        {
            let (bin, _) = store.resolve_binary_for_shell("snaildock-muxd", &fb, Some(shell_ver));
            let _ = Command::new(bin)
                .args(["--daemonize", "--socket"])
                .arg(&mux_sock)
                .env("SNAILDOCK_DATA_DIR", data_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            let dl = Instant::now() + Duration::from_secs(3);
            while Instant::now() < dl && UnixStream::connect(&mux_sock).is_err() {
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    let cored_sock = cored_socket_path();
    if UnixStream::connect(&cored_sock).is_err() {
        if let Some(fb) =
            resolve_bundled_helper_binary("snaildock-cored", Some("SnailDockCored.app"))
        {
            let (bin, _) = store.resolve_binary_for_shell("snaildock-cored", &fb, Some(shell_ver));
            let _ = Command::new(bin)
                .args(["--daemonize", "--data-dir"])
                .arg(data_dir)
                .args(["--socket"])
                .arg(&cored_sock)
                .env("SNAILDOCK_DATA_DIR", data_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            let dl = Instant::now() + Duration::from_secs(3);
            while Instant::now() < dl && UnixStream::connect(&cored_sock).is_err() {
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    (mux_sock, cored_sock)
}

/// Send a single NDJSON control request to a running Tier 1 Shell (`shell-ctl.sock`).
pub fn send_shell_control_request(
    socket_path: &Path,
    req: &ShellControlRequest,
    timeout: Duration,
) -> Result<ShellControlResponse> {
    let mut stream = UnixStream::connect(socket_path).with_context(|| {
        format!(
            "connect Tier 1 Shell control socket at {}",
            socket_path.display()
        )
    })?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let payload = serde_json::to_vec(req)?;
    stream.write_all(&payload)?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    anyhow::ensure!(
        n > 0,
        "Tier 1 Shell closed control socket without returning a response"
    );
    serde_json::from_str(line.trim()).context("parse ShellControlResponse JSON")
}

pub fn format_shell_control_response_json(resp: &ShellControlResponse) -> String {
    serde_json::to_string_pretty(resp).unwrap_or_else(|_| format!("{resp:?}"))
}

/// Explicit offline bundle installer used by `--direct` mode and `--offline-install` scripts.
///
/// Waits for `wait_pid` (if non-zero) to exit, verifies bundle signature/architecture/version,
/// atomically swaps `staging_app` into `target_app`, verifies installed target version, cleans up
/// optional `cleanup_dir`, and optionally relaunches the installed `.app` cleanly (NO dual-GUI overlap).
pub fn run_offline_bundle_install(
    wait_pid: u32,
    staging_app: &Path,
    target_app: &Path,
    expected_version: Option<&str>,
    cleanup_dir: Option<&Path>,
    relaunch: bool,
) -> Result<String> {
    if wait_pid > 0 {
        let dl = Instant::now() + Duration::from_secs(15);
        while is_pid_alive(wait_pid) && Instant::now() < dl {
            thread::sleep(Duration::from_millis(50));
        }
        anyhow::ensure!(
            !is_pid_alive(wait_pid),
            "timed out waiting for process {wait_pid} to exit before offline bundle install"
        );
    }

    let (_, staged_ver, _) = snaildock_platform::verify_macos_app_bundle_signature_and_arch(
        staging_app,
        expected_version,
        cfg!(target_os = "macos") && !cfg!(debug_assertions),
    )?;

    let lock_path = snaildock_sys::app_data_dir().join("releases/shell-bundle-sync.lock");
    with_advisory_lock(&lock_path, || {
        let _ = sync_staged_app_bundle_atomic(staging_app, target_app)?;
        Ok(())
    })?;

    let installed_ver = snaildock_runtime::read_app_bundle_version(target_app)
        .ok_or_else(|| anyhow::anyhow!("installed bundle {} missing version", target_app.display()))?;
    if let Some(exp) = expected_version {
        anyhow::ensure!(
            installed_ver == exp,
            "installed version mismatch: expected {exp}, got {installed_ver}"
        );
    }

    if let Some(dir) = cleanup_dir {
        let _ = std::fs::remove_dir_all(dir);
    }

    if relaunch {
        snaildock_platform::spawn_detached_app_relaunch_after_pid(target_app, 0)?;
    }
    Ok(staged_ver)
}

#[cfg(target_os = "macos")]
fn load_saved_window_geometry_hint(data_dir: &Path) -> Option<snaildock_domain::WindowGeometry> {
    let raw = std::fs::read(data_dir.join("settings.json")).ok()?;
    let settings: snaildock_domain::Settings = serde_json::from_slice(&raw).ok()?;
    Some(settings.window_geometry)
}

/// Launch the Tier 1 Immortal Window Shell on macOS, boot Tier 3a/3b daemons, and run Tier 2 UI Worker.
#[cfg(target_os = "macos")]
pub fn run_immortal_shell() -> Result<()> {
    use host_macos::imp::MacOsShellPresenter;
    use objc2::MainThreadMarker;

    let mtm = MainThreadMarker::new()
        .ok_or_else(|| anyhow::anyhow!("Tier 1 Immortal Shell must start on the macOS main thread"))?;
    let data_dir = snaildock_sys::app_data_dir();
    snaildock_sys::install_crash_log_panic_hook(
        data_dir.join("logs/crash.log"),
        "snaildock-shell",
        None,
    );
    let store = ReleaseSlotStore::new(&data_dir);
    let (mux_sock, cored_sock) = ensure_tier3_daemons_running(&data_dir, &store);

    let bundled_worker = resolve_bundled_helper_binary("snaildock-ui-worker", None)
        .ok_or_else(|| anyhow::anyhow!("missing bundled snaildock-ui-worker helper binary"))?;
    let (active_worker_bin, active_ver) = store.resolve_binary_for_shell(
        "snaildock-ui-worker",
        &bundled_worker,
        Some(env!("CARGO_PKG_VERSION")),
    );

    let relaunch_state = store.take_fresh_shell_relaunch_state(60);
    let saved_geom = load_saved_window_geometry_hint(&data_dir);
    let silent_relaunch = relaunch_state.as_ref().is_some_and(|s| s.silent)
        || snaildock_platform::is_silent_relaunch_env();
    let saved_frame = relaunch_state.as_ref().and_then(|s| s.frame);
    let target_display_uuid = relaunch_state
        .as_ref()
        .and_then(|s| s.display_uuid.clone())
        .or_else(|| saved_geom.as_ref().and_then(|g| g.display_uuid.clone()));
    let was_fullscreen = relaunch_state
        .as_ref()
        .map(|s| s.was_fullscreen)
        .unwrap_or_else(|| saved_geom.as_ref().is_some_and(|g| g.fullscreen));
    let was_borderless = relaunch_state
        .as_ref()
        .is_some_and(|s| s.was_borderless_fullscreen);
    let (init_w, init_h) = saved_frame
        .map(|f| (f[2] as f32, f[3] as f32))
        .or_else(|| {
            saved_geom
                .as_ref()
                .filter(|g| g.has_saved_bounds && g.width >= 480.0 && g.height >= 360.0)
                .map(|g| (g.width, g.height))
        })
        .unwrap_or((1360.0, 860.0));

    let _desc = MacOsShellPresenter::bootstrap_primary_window(
        mtm,
        "SnailDock",
        init_w,
        init_h,
        !silent_relaunch && was_fullscreen && !was_borderless,
        was_borderless,
        saved_frame,
        target_display_uuid.as_deref(),
        silent_relaunch,
        silent_relaunch && was_fullscreen && !was_borderless,
    )?;

    let cfg = OrchestratorConfig {
        data_dir,
        shell_version: env!("CARGO_PKG_VERSION").to_string(),
        cored_socket: Some(cored_sock),
        muxd_socket: Some(mux_sock),
        prefer_iosurface: true,
        bundled_worker_fallback: Some(bundled_worker),
        shell_control_socket: Some(shell_control_socket_path()),
        silent_relaunch,
        ..Default::default()
    };
    let presenter = Arc::new(MacOsShellPresenter);
    let orch = ShellOrchestrator::new(cfg, presenter);
    MacOsShellPresenter::attach_orchestrator(orch.clone());
    if let Err(e) = orch.start_control_server() {
        eprintln!("[snaildock-shell] warning: failed to bind shell control socket: {e}");
    }
    if let Err(e) = orch.recover_pending_shell_bundle_swap() {
        eprintln!("[snaildock-shell] warning: pending shell bundle swap recovery failed: {e}");
    }
    if let Err(e) = orch.start_initial_worker(&active_worker_bin, &active_ver) {
        orch.shutdown_all();
        return Err(e);
    }

    MacOsShellPresenter::run_event_loop(mtm, silent_relaunch);
    orch.shutdown_all();
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn run_immortal_shell() -> Result<()> {
    bail!("Tier 1 Immortal Window Shell is only implemented for macOS")
}
