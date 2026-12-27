//! Tier 2 stateless UI Worker (`snaildock-ui-worker`).
//!
//! Renders GPUI via Metal directly into cross-process `IOSurface` (or `ShmFd`) swapchains owned by
//! Tier 1 `SnailDockShell`, without creating a Dock icon or owning any `NSWindow`.

mod bridge;

use std::path::PathBuf;
use std::sync::Arc;

use snaildock_domain::{HOST_SURFACE_PROTOCOL_VERSION, SHELL_ABI_VERSION};

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let version = arg_value(&args, "--version")
        .unwrap_or_else(|| snaildock_domain::effective_release_version().to_string());

    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("snaildock-ui-worker {version}");
            return;
        }
        Some("--release-info") => {
            let mut info = snaildock_domain::build_component_release_info(
                "ui_worker",
                &[
                    ("surface", (HOST_SURFACE_PROTOCOL_VERSION, HOST_SURFACE_PROTOCOL_VERSION)),
                    ("mux", (1, 1)),
                    ("cored", (snaildock_domain::CORED_PROTOCOL_VERSION, snaildock_domain::CORED_PROTOCOL_VERSION)),
                ],
                None,
                Some((
                    snaildock_domain::HANDOFF_ENVELOPE_SCHEMA_VERSION,
                    snaildock_domain::HANDOFF_ENVELOPE_SCHEMA_VERSION,
                )),
                Some(snaildock_domain::HANDOFF_ENVELOPE_SCHEMA_VERSION),
                None,
                None,
            );
            if let Some(app_bundle) = snaildock_platform::current_app_bundle_path() {
                if let Some(v) = snaildock_sys::read_app_bundle_version(&app_bundle) {
                    info.version = v;
                }
                if let Some(b) = snaildock_sys::read_app_bundle_build(&app_bundle) {
                    info.build = b;
                }
            }
            println!("{}", serde_json::to_string(&info).unwrap_or_default());
            return;
        }
        Some("--self-check") => {
            println!(
                "{{\"ok\":true,\"worker_version\":\"{version}\",\"protocol_version\":{HOST_SURFACE_PROTOCOL_VERSION},\"shell_abi_version\":{SHELL_ABI_VERSION}}}"
            );
            return;
        }
        _ => {}
    }

    let surface_sock = arg_value(&args, "--surface-socket")
        .or_else(|| std::env::var("SNAILDOCK_SURFACE_SOCK").ok())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            eprintln!("snaildock-ui-worker requires --surface-socket <path> or SNAILDOCK_SURFACE_SOCK");
            std::process::exit(2);
        });

    if std::env::var("SNAILDOCK_ISOLATED_HEADLESS_WORKER").as_deref() == Ok("1") {
        if let Err(e) = snaildock_runtime::isolated_rehearsal::run_isolated_headless_worker_from_env(
            &surface_sock,
            &version,
        ) {
            eprintln!("[snaildock-ui-worker] isolated headless loop failed: {e:#}");
            std::process::exit(1);
        }
        return;
    }

    #[cfg(target_os = "macos")]
    {
        snaildock_platform::set_remote_worker_mode(true);
        snaildock_sys::install_crash_log_panic_hook(
            snaildock_sys::app_data_dir().join("logs/crash.log"),
            "snaildock-ui-worker",
            None,
        );
        let b = match bridge::WorkerBridge::connect_and_handshake(&surface_sock, version) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("[snaildock-ui-worker] failed to connect to Tier 1 Shell: {e:#}");
                std::process::exit(1);
            }
        };
        let gpui_bridge: Arc<dyn gpui::remote_surface::RemoteSurfaceBridge> = b.clone();
        let ui_cb: Arc<dyn snaildock_ui::remote_hooks::RemoteUiHostCallbacks> = b;
        snaildock_ui::run_app_with_remote_surface(gpui_bridge, ui_cb);
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (surface_sock, version);
        eprintln!("snaildock-ui-worker GPUI remote_mac backend is macOS-only");
        std::process::exit(1);
    }
}
