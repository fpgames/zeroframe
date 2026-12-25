//! `zeroframe service`: manage the persistent elevated Windows helper service
//! (`ZeroFrameElevatedService`) so normal-privilege AI agents and shells can control administrator
//! games without UAC prompts.

use std::path::PathBuf;

use anyhow::Result;
use clap::Subcommand;

#[derive(Subcommand)]
pub enum ServiceAction {
    /// Install and start the persistent elevated Windows service (prompts UAC once; starts at logon)
    Install {
        #[arg(long, hide = true)]
        elevated_child: bool,
        #[arg(long, hide = true)]
        source_exe: Option<PathBuf>,
        #[arg(long, hide = true)]
        state_dir: Option<PathBuf>,
        #[arg(long, hide = true)]
        user_sid: Option<String>,
        #[arg(long, hide = true)]
        result_file: Option<PathBuf>,
    },
    /// Stop and remove the elevated Windows service and its Scheduled Task
    Uninstall {
        #[arg(long, hide = true)]
        elevated_child: bool,
        #[arg(long, hide = true)]
        state_dir: Option<PathBuf>,
        #[arg(long, hide = true)]
        result_file: Option<PathBuf>,
    },
    /// Show whether the elevated Windows service is installed, running, and active (prints JSON)
    Status {
        #[arg(long, hide = true)]
        state_dir: Option<PathBuf>,
    },
    /// Start the installed elevated Windows service
    Start {
        #[arg(long, hide = true)]
        elevated_child: bool,
        #[arg(long, hide = true)]
        state_dir: Option<PathBuf>,
        #[arg(long, hide = true)]
        result_file: Option<PathBuf>,
    },
    /// Stop the running elevated Windows service
    Stop {
        #[arg(long, hide = true)]
        elevated_child: bool,
        #[arg(long, hide = true)]
        state_dir: Option<PathBuf>,
        #[arg(long, hide = true)]
        result_file: Option<PathBuf>,
    },
    /// Restart the elevated Windows service
    Restart {
        #[arg(long, hide = true)]
        state_dir: Option<PathBuf>,
    },
    /// Ensure OS permissions / elevated helper are ready (idempotent: zero prompt if already active)
    Ensure {
        #[arg(long, hide = true)]
        source_exe: Option<PathBuf>,
        #[arg(long, hide = true)]
        state_dir: Option<PathBuf>,
    },
    /// Run the Windows service daemon loop in the current process (invoked by the Scheduled Task)
    #[command(hide = true)]
    Run {
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        user_sid: Option<String>,
    },
}

#[cfg(target_os = "windows")]
pub async fn run_service_command(action: ServiceAction) -> Result<()> {
    use std::fs;
    use zeroframe_platform::windows::service::{
        self, ElevatedActionResult, ServiceStatus,
    };

    fn write_child_result(
        result_file: Option<&PathBuf>,
        res: &zeroframe_platform::Result<ServiceStatus>,
    ) {
        let Some(path) = result_file else { return };
        let payload = match res {
            Ok(status) => ElevatedActionResult {
                ok: true,
                error: None,
                status: Some(status.clone()),
            },
            Err(e) => ElevatedActionResult {
                ok: false,
                error: Some(e.to_string()),
                status: None,
            },
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&payload) {
            let _ = fs::write(path, bytes);
        }
    }

    match action {
        ServiceAction::Install {
            elevated_child,
            source_exe,
            state_dir,
            user_sid,
            result_file,
        } => {
            let dir = state_dir.unwrap_or_else(service::default_state_dir);
            let res = if elevated_child {
                let src = source_exe
                    .or_else(|| std::env::current_exe().ok())
                    .ok_or_else(|| anyhow::anyhow!("cannot determine zeroframe binary path"))?;
                let sid = match user_sid {
                    Some(s) => s,
                    None => service::current_user_sid()?,
                };
                let r = service::install_elevated(&src, &dir, &sid);
                write_child_result(result_file.as_ref(), &r);
                r
            } else {
                service::install_service(source_exe.as_deref(), &dir)
            };
            let status = res?;
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        ServiceAction::Uninstall {
            elevated_child,
            state_dir,
            result_file,
        } => {
            let dir = state_dir.unwrap_or_else(service::default_state_dir);
            let res = if elevated_child {
                let r = service::uninstall_elevated(&dir);
                write_child_result(result_file.as_ref(), &r);
                r
            } else {
                service::uninstall_service(&dir)
            };
            let status = res?;
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        ServiceAction::Status { state_dir } => {
            let dir = state_dir.unwrap_or_else(service::default_state_dir);
            let status = service::service_status(&dir);
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        ServiceAction::Start {
            elevated_child,
            state_dir,
            result_file,
        } => {
            let dir = state_dir.unwrap_or_else(service::default_state_dir);
            let res = if elevated_child {
                let r = service::start_elevated(&dir);
                write_child_result(result_file.as_ref(), &r);
                r
            } else {
                service::start_service(&dir)
            };
            let status = res?;
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        ServiceAction::Stop {
            elevated_child,
            state_dir,
            result_file,
        } => {
            let dir = state_dir.unwrap_or_else(service::default_state_dir);
            let res = if elevated_child {
                let r = service::stop_service(&dir);
                write_child_result(result_file.as_ref(), &r);
                r
            } else {
                service::stop_service(&dir)
            };
            let status = res?;
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        ServiceAction::Restart { state_dir } => {
            let dir = state_dir.unwrap_or_else(service::default_state_dir);
            let status = service::restart_service(&dir)?;
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        ServiceAction::Ensure {
            source_exe,
            state_dir,
        } => {
            let dir = state_dir.unwrap_or_else(service::default_state_dir);
            let status = service::ensure_service(source_exe.as_deref(), &dir)?;
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        ServiceAction::Run {
            state_dir,
            user_sid,
        } => {
            let dir = state_dir.unwrap_or_else(service::default_state_dir);
            Box::pin(service::run_service(dir, user_sid)).await?;
            Ok(())
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub async fn run_service_command(action: ServiceAction) -> Result<()> {
    match action {
        ServiceAction::Status { .. } => {
            #[cfg(target_os = "macos")]
            {
                use zeroframe_platform::DesktopPlatform;
                let caps = zeroframe_platform::macos::MacPlatform::new().capabilities();
                let ready = caps.screen_capture_granted && caps.accessibility_granted;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "platform": "macos",
                        "supported": true,
                        "installed": ready,
                        "running": ready,
                        "ready": ready,
                        "screen_capture_granted": caps.screen_capture_granted,
                        "accessibility_granted": caps.accessibility_granted,
                        "note": if ready {
                            "Screen Recording and Accessibility permissions are granted."
                        } else {
                            "Run `zeroframe doctor --fix` (or `zeroframe service ensure`) to request Screen Recording and Accessibility permissions."
                        }
                    }))?
                );
                return Ok(());
            }
            #[cfg(not(target_os = "macos"))]
            {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "platform": std::env::consts::OS,
                        "supported": false,
                        "installed": false,
                        "running": false,
                        "note": "The elevated persistent service is only used on Windows (for administrator games)."
                    }))?
                );
                Ok(())
            }
        }
        ServiceAction::Ensure { .. } => {
            #[cfg(target_os = "macos")]
            {
                let (screen, ax) = zeroframe_platform::macos::request_permissions();
                let ready = screen && ax;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "platform": "macos",
                        "installed": ready,
                        "running": ready,
                        "ready": ready,
                        "screen_capture_granted": screen,
                        "accessibility_granted": ax,
                        "note": if ready {
                            "Screen Recording and Accessibility permissions are granted."
                        } else {
                            "System permission prompt opened. Enable your terminal/agent app in System Settings -> Privacy & Security -> Screen Recording & Accessibility, then restart the app."
                        }
                    }))?
                );
                return Ok(());
            }
            #[cfg(not(target_os = "macos"))]
            anyhow::bail!(
                "`zeroframe service ensure` is supported on Windows (elevated helper) and macOS (TCC permission prompts)."
            )
        }
        _ => anyhow::bail!(
            "`zeroframe service` lifecycle commands are only needed on Windows (to control administrator games without UAC prompts). On macOS, run `zeroframe doctor --fix` or `zeroframe service ensure`."
        ),
    }
}
