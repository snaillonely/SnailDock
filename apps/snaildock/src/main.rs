use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use snaildock_domain::{
    ShellControlRequest, ShellControlResponse, HOST_SURFACE_PROTOCOL_VERSION, SHELL_ABI_VERSION,
};
use snaildock_sys::{
    generate_ed25519_keypair_pkcs8_b64_and_hex, shell_control_socket_path, sign_bytes_ed25519_dev,
    sign_bytes_ed25519_pkcs8_b64, verify_manifest_with_trusted_keys,
};

fn flag_val(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
        .filter(|s| !s.trim().is_empty())
}

fn control_socket_from_args(args: &[String]) -> PathBuf {
    flag_val(args, "--shell-ctl-socket")
        .map(PathBuf::from)
        .unwrap_or_else(shell_control_socket_path)
}

fn run_control_command(
    args: &[String],
    req: ShellControlRequest,
    timeout_secs: u64,
    require_committed: bool,
) -> ! {
    let sock = control_socket_from_args(args);
    match snaildock_shell::send_shell_control_request(&sock, &req, Duration::from_secs(timeout_secs))
    {
        Ok(resp) => {
            println!(
                "{}",
                snaildock_shell::format_shell_control_response_json(&resp)
            );
            let ok = match &resp {
                ShellControlResponse::Status { .. } => true,
                ShellControlResponse::TransactionResult { tx } => {
                    if require_committed {
                        tx.state.is_success()
                    } else {
                        true
                    }
                }
                ShellControlResponse::Error { .. } => false,
            };
            std::process::exit(if ok { 0 } else { 1 });
        }
        Err(e) => {
            eprintln!("shell control request failed ({}): {e:#}", sock.display());
            std::process::exit(1);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => return println!("SnailDock {}", env!("CARGO_PKG_VERSION")),
        Some("--help" | "-h") => {
            return println!(
                "SnailDock {} — Dock Every AI. Own Your Shell.\n\
                 Flags:\n\
                 \x20 --direct                                Run local single-process GPUI fallback mode\n\
                 \x20 --shell-self-check                      Print Tier 1 Shell ABI and version info\n\
                 \x20 --shell-status                          Query running Tier 1 Shell status\n\
                 \x20 --submit-upgrade <slot_dir>             Submit verified immutable slot to Tier 1 Shell\n\
                 \x20     [--force-fullscreen] [--wait-timeout-secs <N>] [--shell-ctl-socket <PATH>]\n\
                 \x20 --reload-ui                             Same-version Tier 2 UI Worker hot-reload\n\
                 \x20     [--wait-timeout-secs <N>] [--shell-ctl-socket <PATH>]\n\
                 \x20 --restart-shell [--target-app <APP>]    Explicitly restart Tier 1 Shell keeping PTYs\n\
                 \x20 --install-bundle-offline                Offline exit-and-replace .app installer\n\
                 \x20     --wait-pid <PID> --staging-app <APP> --target-app <APP> [--expected-version <V>] [--relaunch]\n\
                 \x20 --sign-manifest <manifest> <out.sig>    Sign ReleaseManifestV2 with Ed25519\n\
                 \x20 --verify-manifest <manifest> <sig>      Verify ReleaseManifestV2 Ed25519 signature\n\
                 \x20 --keygen-ed25519                        Generate Ed25519 PKCS#8 v2 release keypair (JSON)",
                env!("CARGO_PKG_VERSION")
            )
        }
        Some("--shell-self-check") => {
            return println!(
                "{{\"ok\":true,\"shell_version\":\"{}\",\"shell_abi_version\":{},\"protocol_version\":{}}}",
                env!("CARGO_PKG_VERSION"),
                SHELL_ABI_VERSION,
                HOST_SURFACE_PROTOCOL_VERSION
            );
        }
        Some("--shell-status") => {
            run_control_command(&args, ShellControlRequest::Status, 10, false);
        }
        Some("--submit-upgrade") => {
            let Some(slot_dir) = args.get(1).filter(|s| !s.starts_with("--")).cloned() else {
                eprintln!(
                    "usage: snaildock --submit-upgrade <slot_dir> [--force-fullscreen] [--wait-timeout-secs <N>] [--shell-ctl-socket <PATH>]"
                );
                std::process::exit(2);
            };
            let force_fullscreen = args.iter().any(|a| a == "--force-fullscreen");
            let timeout = flag_val(&args, "--wait-timeout-secs")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(60);
            run_control_command(
                &args,
                ShellControlRequest::SubmitUpgrade {
                    tx_id: flag_val(&args, "--tx-id"),
                    slot_dir,
                    force_fullscreen,
                },
                timeout,
                true,
            );
        }
        Some("--reload-ui") => {
            let timeout = flag_val(&args, "--wait-timeout-secs")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(30);
            run_control_command(
                &args,
                ShellControlRequest::ReloadUi {
                    tx_id: flag_val(&args, "--tx-id"),
                },
                timeout,
                true,
            );
        }
        Some("--restart-shell") => {
            let timeout = flag_val(&args, "--wait-timeout-secs")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(15);
            run_control_command(
                &args,
                ShellControlRequest::RestartShell {
                    tx_id: flag_val(&args, "--tx-id"),
                    target_app: flag_val(&args, "--target-app"),
                },
                timeout,
                true,
            );
        }
        Some("--install-bundle-offline") => {
            let wait_pid = flag_val(&args, "--wait-pid")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            let Some(staging_app) = flag_val(&args, "--staging-app").map(PathBuf::from) else {
                eprintln!("--install-bundle-offline requires --staging-app <APP>");
                std::process::exit(2);
            };
            let Some(target_app) = flag_val(&args, "--target-app").map(PathBuf::from) else {
                eprintln!("--install-bundle-offline requires --target-app <APP>");
                std::process::exit(2);
            };
            let expected_version = flag_val(&args, "--expected-version");
            let cleanup_dir = flag_val(&args, "--cleanup-dir").map(PathBuf::from);
            let relaunch = args.iter().any(|a| a == "--relaunch");
            match snaildock_shell::run_offline_bundle_install(
                wait_pid,
                &staging_app,
                &target_app,
                expected_version.as_deref(),
                cleanup_dir.as_deref(),
                relaunch,
            ) {
                Ok(ver) => {
                    println!(
                        "{{\"ok\":true,\"installed_version\":\"{ver}\",\"target_app\":\"{}\"}}",
                        target_app.display()
                    );
                    return;
                }
                Err(e) => {
                    eprintln!("offline bundle install failed: {e:#}");
                    std::process::exit(1);
                }
            }
        }
        Some("--sign-manifest") => {
            if args.len() < 3 {
                eprintln!("usage: snaildock --sign-manifest <manifest.json> <out.sig> [--dev-key]");
                std::process::exit(2);
            }
            let manifest_path = Path::new(&args[1]);
            let sig_path = Path::new(&args[2]);
            let use_dev = args.iter().any(|a| a == "--dev-key");
            let bytes = fs::read(manifest_path).unwrap_or_else(|e| {
                eprintln!("failed to read {}: {e}", manifest_path.display());
                std::process::exit(1);
            });
            let sig_b64 = if !use_dev {
                if let Some(pkcs8_b64) = std::env::var("SNAILDOCK_ED25519_PRIVATE_KEY_B64")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                {
                    sign_bytes_ed25519_pkcs8_b64(&pkcs8_b64, &bytes).unwrap_or_else(|e| {
                        eprintln!("Ed25519 signing failed: {e}");
                        std::process::exit(1);
                    })
                } else if cfg!(debug_assertions) || snaildock_sys::is_dev_update_override_enabled()
                {
                    sign_bytes_ed25519_dev(&bytes)
                } else {
                    eprintln!(
                        "SNAILDOCK_ED25519_PRIVATE_KEY_B64 is not set; refusing silent dev-key signing in release build (pass --dev-key explicitly for local dev builds)"
                    );
                    std::process::exit(1);
                }
            } else {
                sign_bytes_ed25519_dev(&bytes)
            };
            fs::write(sig_path, format!("{sig_b64}\n")).unwrap_or_else(|e| {
                eprintln!("failed to write {}: {e}", sig_path.display());
                std::process::exit(1);
            });
            println!("signed {} -> {}", manifest_path.display(), sig_path.display());
            return;
        }
        Some("--keygen-ed25519") => {
            match generate_ed25519_keypair_pkcs8_b64_and_hex() {
                Ok((private_key_pkcs8_b64, public_key_hex)) => {
                    println!(
                        "{{\"private_key_pkcs8_b64\":\"{private_key_pkcs8_b64}\",\"public_key_hex\":\"{public_key_hex}\"}}"
                    );
                    return;
                }
                Err(e) => {
                    eprintln!("Ed25519 key generation failed: {e:#}");
                    std::process::exit(1);
                }
            }
        }
        Some("--verify-manifest") => {
            if args.len() < 3 {
                eprintln!("usage: snaildock --verify-manifest <manifest.json> <manifest.json.sig>");
                std::process::exit(2);
            }
            let manifest_path = Path::new(&args[1]);
            let sig_path = Path::new(&args[2]);
            let bytes = fs::read(manifest_path).unwrap_or_else(|e| {
                eprintln!("failed to read {}: {e}", manifest_path.display());
                std::process::exit(1);
            });
            let sig = fs::read_to_string(sig_path).unwrap_or_else(|e| {
                eprintln!("failed to read {}: {e}", sig_path.display());
                std::process::exit(1);
            });
            if let Err(e) = verify_manifest_with_trusted_keys(&bytes, &sig) {
                eprintln!("Ed25519 verification failed: {e}");
                std::process::exit(1);
            }
            println!("verified {} (Ed25519 OK)", manifest_path.display());
            return;
        }
        _ => {}
    }

    if let Some(sock) = args
        .windows(2)
        .find(|w| w[0] == "--mux-socket")
        .map(|w| w[1].as_str())
        .filter(|s| !s.trim().is_empty())
    {
        unsafe {
            std::env::set_var("SNAILDOCK_MUX_SOCK", sock);
        }
    }

    let force_direct = args.iter().any(|a| a == "--direct")
        || std::env::var("SNAILDOCK_DIRECT_GPUI")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    if !force_direct
        && cfg!(target_os = "macos")
        && snaildock_shell::resolve_bundled_helper_binary("snaildock-ui-worker", None).is_some()
    {
        if let Err(e) = snaildock_shell::run_immortal_shell() {
            eprintln!("[snaildock] immortal shell failed ({e}); re-execing in --direct GPUI mode");
            // IMPORTANT: `run_immortal_shell()` already initialized plain `NSApplication` as
            // `NSApp`, so calling `snaildock_ui::run_app()` in-process would panic inside GPUI
            // (`Ivar platform not found on class NSApplication`). Always re-exec cleanly with
            // `--direct` so GPUI can instantiate its own `GPUIApplication` subclass.
            #[cfg(unix)]
            if let Ok(exe) = std::env::current_exe() {
                use std::os::unix::process::CommandExt;
                let mut cmd = std::process::Command::new(exe);
                cmd.arg("--direct");
                for arg in &args {
                    if arg != "--direct" {
                        cmd.arg(arg);
                    }
                }
                let exec_err = cmd.exec();
                eprintln!("[snaildock] failed to re-exec --direct fallback: {exec_err}");
            }
            std::process::exit(1);
        }
        return;
    }

    snaildock_ui::run_app();
}
