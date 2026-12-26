mod service_cmd;
mod setup;

use std::fs;
use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use zeroframe_core::{
    CaptureTarget, CoordSpace, ExecutionMode, FrameGate, LumaGrid, Point, TestReport,
    TestTraceRecorder, TokenUsage, TraceEvent, WaitBudget,
};
use zeroframe_dsl::{StreamingActionParser, parse_script};
use zeroframe_engine::{
    ExecutionContext, ReplayCase, ReviewInput, ReviewMode, RunOptions, SuiteRunOptions, SuiteRunner,
    TestSuiteSpec, rebuild_review, review as review_run,
    BatchOutcome, bind_target, capture_user_focus, ensure_target_focused, execute_batch,
    execute_batch_with_focus, executor::wait_for_screen_stable, keep_focus_enabled,
    restore_user_focus,
};
use zeroframe_mcp::{McpState, serve_http, serve_stdio};
use zeroframe_platform::{DesktopPlatform, mock::MockPlatform, native_platform};
use zeroframe_providers::{
    AuthMode, DuplexMode, ZeroFrameConfig, build_provider, config::starter_config_toml,
    detect_available_providers,
};
use zeroframe_realtime::{
    DuplexAiExecutor, RealtimeAgentRunner, RealtimeRunOptions, find_realtime_spec,
    list_realtime_specs, resolve_duplex, resolve_duplex_api_key, resolve_duplex_reviewer,
    run_with_config,
};
use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(
    name = "zeroframe",
    version,
    about = "See, operate and test one desktop or game window, for any AI agent (MCP) and from the command line",
    after_help = "Start here:\n  zeroframe setup     add ZeroFrame to the AI agents on this computer\n  zeroframe guide     how to use it, for agents and people\n  zeroframe doctor    check permissions, windows and models"
)]
struct Cli {
    /// Optional path to config.toml (defaults to ./zeroframe.toml or ~/.config/zeroframe/config.toml)
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Use the in-memory mock platform instead of real OS capture/input (great for CI & dry testing)
    #[arg(long, global = true)]
    mock: bool,

    /// Always start in background mode and degrade to brief foreground bursts only if the window ignores background input (default)
    #[arg(long, global = true, conflicts_with_all = ["background", "foreground"])]
    auto: bool,

    /// Strictly operate in background only; never touch the real mouse, keyboard focus or foreground app
    #[arg(long, global = true, conflicts_with = "foreground")]
    background: bool,

    /// Use foreground HID input bursts from step 1 (still restores focus between turns and yields to human mouse movement)
    #[arg(long, global = true)]
    foreground: bool,

    #[command(subcommand)]
    cmd: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum CoordArg {
    Norm1000,
    Pixels,
    Logical,
}

impl From<CoordArg> for CoordSpace {
    fn from(v: CoordArg) -> Self {
        match v {
            CoordArg::Norm1000 => CoordSpace::Norm1000,
            CoordArg::Pixels => CoordSpace::ImagePixels,
            CoordArg::Logical => CoordSpace::LogicalPoints,
        }
    }
}

#[derive(Args)]
struct WindowArgs {
    /// Window title or app name. Stops with a list of candidates if several windows match
    #[arg(long)]
    window: Option<String>,
    /// Exact window from `zeroframe windows`; use this when several windows share a title
    #[arg(long, conflicts_with_all = ["window", "pid"])]
    window_id: Option<u64>,
    /// Main window of this process
    #[arg(long, conflicts_with = "window")]
    pid: Option<u32>,
}

impl WindowArgs {
    fn target(&self) -> CaptureTarget {
        match self.selector() {
            Some(s) => CaptureTarget::from_selector(&s),
            None => CaptureTarget::PrimaryDisplay,
        }
    }

    fn selector(&self) -> Option<String> {
        self.window_id
            .map(|id| format!("id:{id}"))
            .or_else(|| self.pid.map(|pid| format!("pid:{pid}")))
            .or_else(|| self.window.clone().filter(|w| !w.trim().is_empty()))
    }
}

#[derive(Subcommand)]
enum Command {
    /// Add ZeroFrame to the AI agents on this computer (Claude Code, Codex, Cursor, VS Code, ...)
    Setup {
        /// Only these agents, e.g. `claude-code codex` (default: every one that is installed)
        agents: Vec<String>,
        /// Show which agents are known and installed, and change nothing
        #[arg(long)]
        list: bool,
        /// Take ZeroFrame out again
        #[arg(long, conflicts_with = "list")]
        remove: bool,
    },
    /// Print how to use ZeroFrame, written for AI agents (also as a skill in skills/zeroframe)
    Guide,
    /// Generate a starter ~/.config/zeroframe/config.toml with auto-detected zero-key providers
    Init {
        #[arg(long)]
        force: bool,
    },
    /// Check OS permissions, displays, active windows, and ready subscription CLIs / API keys
    Doctor {
        /// Request missing OS permissions (macOS TCC prompts) or ensure the elevated helper service (Windows)
        #[arg(long)]
        fix: bool,
    },
    /// List all supported domestic, overseas, subscription CLI, and local providers
    Providers,
    /// List visible desktop and game windows
    Windows,
    /// Take a screenshot of a window (default: the whole main display) and print what it is as JSON
    Observe {
        #[command(flatten)]
        window: WindowArgs,
        /// Save the screenshot to this .jpg file
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long, default_value_t = 1280)]
        max_width: u32,
        #[arg(long, default_value_t = 75)]
        quality: u8,
    },
    /// Click, type, press keys in a window and print what came of it as JSON. Fails (exit code 1) when
    /// an action could not be carried out
    Act {
        /// Action lines, e.g. "click 500 620"; several separated by line breaks; `-` reads them from
        /// standard input. `zeroframe guide` lists them
        actions: String,
        #[command(flatten)]
        window: WindowArgs,
        /// Wait for the window to settle and save a screenshot of the result to this .jpg file
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long, value_enum, default_value_t = CoordArg::Norm1000)]
        coord: CoordArg,
        /// Keep the target window in front after foreground actions instead of restoring your previous window
        #[arg(long)]
        keep_focus: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Run a black-box game test DSL script file and save a structured trace/report
    Exec {
        script: PathBuf,
        #[command(flatten)]
        window: WindowArgs,
        #[arg(long, value_enum, default_value_t = CoordArg::Norm1000)]
        coord: CoordArg,
        #[arg(long)]
        trace_dir: Option<PathBuf>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Run a YAML, Markdown (.md), or plain-text (.txt) black-box QA test suite with HTML timeline & JUnit XML reports
    Suite {
        /// Path to YAML (.yaml/.yml) or plain-text/Markdown (.md/.txt) test suite file
        file: Option<PathBuf>,
        /// Inline plain-text or Markdown black-box test case specification (alternative to FILE)
        #[arg(long)]
        text: Option<String>,
        #[command(flatten)]
        window: WindowArgs,
        #[arg(long)]
        model: Option<String>,
        /// Another model that decides whether AI cases passed, e.g. codex-cli:default
        /// (also ZEROFRAME_REVIEW_MODEL)
        #[arg(long)]
        review_model: Option<String>,
        #[arg(long)]
        trace_dir: Option<PathBuf>,
        /// Optional explicit output path for the standalone HTML visual timeline report
        #[arg(long)]
        html: Option<PathBuf>,
        /// Optional explicit output path for the CI-friendly JUnit XML report
        #[arg(long)]
        junit: Option<PathBuf>,
        #[arg(long)]
        fail_fast: bool,
        /// How the reviewer checks AI cases: standard | describe | close_look (over the suite file)
        #[arg(long)]
        review: Option<String>,
        /// Hold back a click when its target changed since the screenshot it was planned on
        /// (the default; over the suite file)
        #[arg(long, conflicts_with = "no_click_guard")]
        click_guard: bool,
        /// Only record the click checks, whatever the suite file says
        #[arg(long)]
        no_click_guard: bool,
        /// Force full-duplex video-stream execution for AI cases (overrides `[duplex].enabled`)
        #[arg(long, conflicts_with = "no_duplex")]
        duplex: bool,
        /// Disable full-duplex video-stream execution for AI cases (always use classic SSE / CLI)
        #[arg(long)]
        no_duplex: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// On-demand OS Accessibility / UI Automation inspection (opt-in; 0 ms overhead on normal runs)
    Inspect {
        #[command(flatten)]
        window: WindowArgs,
        #[arg(long)]
        x: Option<f64>,
        #[arg(long)]
        y: Option<f64>,
    },
    /// Run an autonomous vision-driven black-box game test or desktop task (auto-uses `[duplex]` video streaming when configured)
    Run {
        task: String,
        #[command(flatten)]
        window: WindowArgs,
        #[arg(long)]
        model: Option<String>,
        /// Another model that decides whether the run passed, e.g. codex-cli:default
        /// (also ZEROFRAME_REVIEW_MODEL)
        #[arg(long)]
        review_model: Option<String>,
        #[arg(long, default_value_t = 20)]
        max_steps: u32,
        #[arg(long)]
        trace_dir: Option<PathBuf>,
        /// How the reviewer checks the result: standard | describe | close_look
        /// (default: config `review_mode` or `describe`)
        #[arg(long)]
        review: Option<String>,
        /// Hold back a click when its target changed since the screenshot it was planned on
        /// (the default)
        #[arg(long, conflicts_with = "no_click_guard")]
        click_guard: bool,
        /// Never hold a click back, only record the click checks
        #[arg(long)]
        no_click_guard: bool,
        /// Force full-duplex video-stream execution (overrides `[duplex].enabled`)
        #[arg(long, conflicts_with = "no_duplex")]
        duplex: bool,
        /// Disable full-duplex video-stream execution (always use classic streaming SSE / CLI)
        #[arg(long)]
        no_duplex: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Re-run the review of a saved run from its trace, without the game (compare review modes or
    /// models on runs already made)
    Review {
        /// Run directory holding trace.jsonl and its screenshots (…/<run-id>/)
        run_dir: PathBuf,
        #[arg(long)]
        model: Option<String>,
        /// standard | describe | close_look (default: describe with --model, else standard)
        #[arg(long)]
        review: Option<String>,
        /// Suite file the run came from; with --case, checks come from the case
        #[arg(long)]
        suite: Option<PathBuf>,
        /// Case name in --suite
        #[arg(long)]
        case: Option<String>,
        /// Review as at this step instead of the run's last review
        #[arg(long)]
        at_step: Option<u32>,
        /// Ask this many times (the same request can be judged differently)
        #[arg(long, default_value_t = 1)]
        repeat: u32,
        /// Only rebuild and print what the reviewer would get; no model call
        #[arg(long)]
        prompt_only: bool,
        /// Save the review image (and with a model, each transcript) into this directory
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Run a native low-latency realtime multimodal session (OpenAI Realtime, Gemini Live, Doubao Seed-Realtime, Qwen-Omni-Realtime)
    Realtime {
        task: String,
        /// Realtime provider ID or alias (gemini-live | qwen-realtime | doubao-realtime | openai-realtime | custom-realtime; defaults to `[duplex].provider` or auto-detected key)
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// Another model that decides whether the run passed (defaults to config `review_model` or standard `model`)
        #[arg(long)]
        review_model: Option<String>,
        /// How the reviewer checks the result: standard | describe | close_look
        #[arg(long)]
        review: Option<String>,
        /// Optional WebSocket endpoint URL override (e.g. ws://127.0.0.1:8765/v1/realtime)
        #[arg(long)]
        url: Option<String>,
        #[command(flatten)]
        window: WindowArgs,
        #[arg(long, default_value_t = 20)]
        max_turns: u32,
        /// Most pictures per second sent while the window changes (0.5..=10.0, within what the provider takes; defaults to `[duplex].stream_fps` = 3.0)
        #[arg(long)]
        stream_fps: Option<f32>,
        /// Disable full-duplex background frame pumping (revert to strict turn-by-turn frames)
        #[arg(long)]
        no_full_duplex: bool,
        /// Disable mid-reply barge-in cancellation when a major scene change happens
        #[arg(long)]
        no_barge_in: bool,
        /// Hold back a click when its target changed since the screenshot it was planned on (default)
        #[arg(long, conflicts_with = "no_click_guard")]
        click_guard: bool,
        /// Never hold a click back, only record the click checks
        #[arg(long)]
        no_click_guard: bool,
        #[arg(long)]
        trace_dir: Option<PathBuf>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Start the MCP server (stdio by default, or Streamable HTTP with --http)
    Mcp {
        /// Listen on loopback HTTP (e.g. 127.0.0.1:8766) instead of stdio
        #[arg(long)]
        http: Option<SocketAddr>,
        /// Bearer token callers must send (also read from ZEROFRAME_MCP_TOKEN); required unless --http listens on this computer only
        #[arg(long, env = "ZEROFRAME_MCP_TOKEN")]
        token: Option<String>,
    },
    /// Run built-in latency micro-benchmarks (DSL streaming, 256x160 Luma diff, warm capture)
    Bench {
        #[arg(long, default_value_t = 20)]
        frames: usize,
    },
    /// Manage the persistent elevated Windows service (lets normal agents control admin games)
    Service {
        #[command(subcommand)]
        action: service_cmd::ServiceAction,
    },
}

fn main() -> Result<()> {
    // Give the execution thread an 8 MiB stack (matching macOS/Linux defaults) so unoptimized
    // debug builds never hit Windows' 1 MiB default stack limit when constructing async CLI futures,
    // and on macOS keep the OS main thread free to pump CFRunLoop for the native AppKit cursor overlay.
    let handle = std::thread::Builder::new()
        .name("zeroframe-main".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            #[cfg(target_os = "macos")]
            struct RunLoopGuard;
            #[cfg(target_os = "macos")]
            impl Drop for RunLoopGuard {
                fn drop(&mut self) {
                    zeroframe_platform::macos::stop_main_runloop();
                }
            }
            #[cfg(target_os = "macos")]
            let _rl_guard = RunLoopGuard;

            let rt = tokio::runtime::Builder::new_multi_thread()
                .thread_stack_size(4 * 1024 * 1024)
                .enable_all()
                .build()?;
            rt.block_on(Box::pin(async_main()))
        })?;
    #[cfg(target_os = "macos")]
    zeroframe_platform::macos::run_main_runloop();
    match handle.join() {
        Ok(res) => res,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

async fn async_main() -> Result<()> {
    let cli = Cli::parse();

    // Keep stdout clean for MCP stdio JSON-RPC by sending tracing logs to stderr.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();

    // These need neither the screen nor a configuration.
    let cmd = match cli.cmd {
        Command::Setup { agents, list, remove } => return run_setup(&agents, list, remove),
        Command::Guide => {
            print!("{}", guide());
            return Ok(());
        }
        Command::Service { action } => {
            return Box::pin(service_cmd::run_service_command(action)).await;
        }
        other => other,
    };

    let mut cfg = ZeroFrameConfig::load(cli.config.as_deref());
    let mode_flag = match (cli.auto, cli.background, cli.foreground) {
        (true, _, _) => Some(ExecutionMode::Auto),
        (_, true, _) => Some(ExecutionMode::Background),
        (_, _, true) => Some(ExecutionMode::Foreground),
        _ => None,
    };
    if let Some(mode) = mode_flag {
        cfg.mode = mode;
    }
    let platform: Arc<dyn DesktopPlatform> = if cli.mock {
        Arc::new(MockPlatform::new())
    } else {
        native_platform()?
    };

    match cmd {
        Command::Setup { .. } | Command::Guide | Command::Service { .. } => {
            unreachable!("done above")
        }
        Command::Init { force } => {
            let path = cli
                .config
                .unwrap_or_else(ZeroFrameConfig::default_config_path);
            if path.exists() && !force {
                println!(
                    "Config already exists at {} (use --force to overwrite).",
                    path.display()
                );
                return Ok(());
            }
            let detected = detect_available_providers(&cfg);
            let recommended = detected
                .iter()
                .find(|d| d.ready)
                .map(|d| d.suggested_spec.as_str())
                .unwrap_or("auto");
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&path, starter_config_toml(recommended))?;
            println!("Created ZeroFrame config at {}", path.display());
            println!("Recommended model: {recommended}");
        }
        Command::Doctor { fix } => {
            if fix && !cli.mock {
                #[cfg(target_os = "windows")]
                {
                    let dir = zeroframe_platform::windows::service::default_state_dir();
                    match zeroframe_platform::windows::service::ensure_service(None, &dir) {
                        Ok(svc) => eprintln!(
                            "[ZeroFrame] Elevated service ready (pid {}, High IL)",
                            svc.pid.unwrap_or(0)
                        ),
                        Err(e) => eprintln!("[ZeroFrame] Elevated service setup failed: {e}"),
                    }
                }
                #[cfg(target_os = "macos")]
                {
                    let (screen, ax) = zeroframe_platform::macos::request_permissions();
                    eprintln!(
                        "[ZeroFrame] macOS permissions: Screen Recording={}, Accessibility={}",
                        yes_no(screen),
                        yes_no(ax)
                    );
                }
            }
            let caps = platform.capabilities();
            let displays = platform.list_displays().unwrap_or_default();
            let windows = platform.list_windows().unwrap_or_default();
            let detected = detect_available_providers(&cfg);

            println!("=== ZeroFrame Doctor ===");
            println!("OS / Arch           : {} / {}", caps.os, caps.arch);
            println!("Screen Recording    : {}", yes_no(caps.screen_capture_granted));
            println!("Accessibility / HID : {}", yes_no(caps.accessibility_granted));
            println!("Relative Mouse (3D) : {}", yes_no(caps.supports_relative_mouse));
            println!("Hardware ScanCode   : {}", yes_no(caps.supports_scancode_input));
            println!("Background Control  : {}", yes_no(caps.supports_background_input));
            #[cfg(target_os = "windows")]
            if !cli.mock {
                let svc = zeroframe_platform::windows::service::service_status(
                    &zeroframe_platform::windows::service::default_state_dir(),
                );
                let line = if svc.running && svc.elevated {
                    format!(
                        "RUNNING (pid {}, High IL — {})",
                        svc.pid.unwrap_or(0),
                        if svc.will_use_service {
                            "active for this session"
                        } else {
                            "current shell is already elevated"
                        }
                    )
                } else if svc.installed {
                    format!(
                        "INSTALLED ({}, not responding — run `zeroframe doctor --fix`)",
                        svc.task_state
                    )
                } else {
                    "NOT INSTALLED (run `zeroframe doctor --fix` once to control administrator games)".into()
                };
                println!("Elevated Service    : {line}");
            }
            println!(
                "Input Mode          : {}",
                match cfg.mode {
                    ExecutionMode::Auto => "auto (background first — mouse, keyboard and active app untouched; degrades to brief foreground bursts only if a window ignores background input)",
                    ExecutionMode::Background => "background (strict background only — never touches mouse, keyboard or active app)",
                    ExecutionMode::Foreground => "foreground (foreground bursts — restores user focus between turns and yields on mouse movement)",
                    ExecutionMode::DryRun => "dry_run (no input is sent)",
                    ExecutionMode::Guide => "guide (no input is sent)",
                }
            );
            let duplex_line = match resolve_duplex(&cfg, None, None) {
                Ok(Some(plan)) => format!(
                    "READY ({}:{}, {:.1} FPS, barge_in={}, mode={:?})",
                    plan.spec_id, plan.model, plan.stream_fps, plan.barge_in, cfg.duplex.enabled
                ),
                Ok(None) if cfg.duplex.enabled == DuplexMode::Off => {
                    "DISABLED ([duplex].enabled = false)".into()
                }
                Ok(None) => "STANDBY (auto-fallback to classic streaming / CLI; configure `[duplex]` or export GEMINI_API_KEY / DASHSCOPE_API_KEY / ARK_API_KEY / OPENAI_API_KEY to accelerate)".into(),
                Err(e) => format!("MISCONFIGURED ({e})"),
            };
            println!("Duplex Video Stream : {duplex_line}");
            let rev_mode = cfg
                .resolve_review_mode_str(None)
                .unwrap_or_else(|| "describe (default)".into());
            let rev_model = cfg
                .review_model
                .as_deref()
                .unwrap_or("auto (static model for duplex runs, same model otherwise)");
            println!("Review Policy       : mode={rev_mode}, model={rev_model}");
            println!("Displays            : {}", displays.len());
            println!("Visible Windows     : {}", windows.len());
            for note in &caps.notes {
                println!("  [!] {note}");
            }
            println!("\n=== Ready Providers (Zero-Key & API Key) ===");
            let ready: Vec<_> = detected.iter().filter(|d| d.ready).collect();
            if ready.is_empty() {
                println!("  (none detected yet — MCP atomic tools still work with ZERO API key!)");
                println!("  Tip: sign into `claude` or `codex` CLI, start Ollama, or export ARK_API_KEY / DASHSCOPE_API_KEY / OPENAI_API_KEY.");
            } else {
                for p in ready {
                    println!(
                        "  [READY] {:<14} ({:?}) -> {}  |  --model {}",
                        p.id, p.auth_mode, p.detail, p.suggested_spec
                    );
                }
            }
            println!("\nConfig path: {}", ZeroFrameConfig::default_config_path().display());
        }
        Command::Providers => {
            let detected = detect_available_providers(&cfg);
            println!(
                "{:<14} {:<16} {:<8} {}",
                "PROVIDER", "AUTH", "STATUS", "DETAIL"
            );
            println!("{}", "-".repeat(86));
            for d in detected {
                let auth = match d.auth_mode {
                    AuthMode::SubscriptionCli => "Subscription",
                    AuthMode::Local => "Local(Free)",
                    AuthMode::ApiKey => "API Key",
                };
                let st = if d.ready { "READY" } else { "-" };
                println!("{:<14} {:<16} {:<8} {}", d.id, auth, st, d.detail);
            }
            println!("\n=== Native Realtime Multimodal Channels (`zeroframe realtime`) ===");
            println!(
                "{:<18} {:<8} {:<18} {}",
                "REALTIME PROVIDER", "STATUS", "ENV KEY", "DEFAULT MODEL"
            );
            println!("{}", "-".repeat(86));
            for rt in list_realtime_specs() {
                let ready = rt.env_key.is_empty()
                    || std::env::var(rt.env_key)
                        .ok()
                        .is_some_and(|v| !v.trim().is_empty());
                println!(
                    "{:<18} {:<8} {:<18} {} ({})",
                    rt.id,
                    if ready { "READY" } else { "-" },
                    rt.env_key,
                    rt.default_model,
                    rt.display_name
                );
            }
        }
        Command::Windows => {
            let mut wins = platform.list_windows()?;
            wins.extend(platform.list_minimized_windows().unwrap_or_default());
            println!("{}", serde_json::to_string_pretty(&wins)?);
        }
        Command::Observe {
            window,
            out,
            max_width,
            quality,
        } => {
            let target = window.target();
            let t0 = Instant::now();
            let frame = platform.capture(&target, max_width, quality).await?;
            let ms = t0.elapsed().as_millis();
            if let Some(path) = &out {
                fs::write(path, &frame.jpeg).with_context(|| format!("cannot write {}", path.display()))?;
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "seq": frame.seq,
                    "capture_ms": ms,
                    "width": frame.width,
                    "height": frame.height,
                    "jpeg_bytes": frame.jpeg.len(),
                    "screenshot": out.as_ref().map(|p| p.display().to_string()),
                    "dirty_rect": frame.dirty_rect,
                    "window": frame.window
                }))?
            );
        }
        Command::Act {
            actions,
            window,
            out,
            coord,
            keep_focus,
            dry_run,
        } => {
            let actions = if actions == "-" {
                let mut lines = String::new();
                std::io::stdin().read_to_string(&mut lines).context("cannot read the actions from standard input")?;
                lines
            } else {
                actions
            };
            let parsed = parse_script(&actions)
                .map_err(|(line, err)| anyhow::anyhow!("DSL error at line {line}: {err}"))?;
            let target = window.target();
            let mode = if dry_run {
                ExecutionMode::DryRun
            } else {
                cfg.mode
            };
            let target = bind_target(&platform, &target, mode).await?;
            let frame = platform
                .capture(&target, cfg.max_image_width, cfg.jpeg_quality)
                .await?;
            let prev_focus = if keep_focus {
                None
            } else {
                capture_user_focus(&platform, frame.window.as_ref(), mode)
            };
            ensure_target_focused(&platform, frame.window.as_ref(), mode).await;
            let ctx = ExecutionContext {
                mode,
                coord_space: coord.into(),
                cursor_speed: cfg.cursor_speed,
                typing_interval_us: cfg.typing_interval_us,
                target,
                max_image_width: cfg.max_image_width,
                jpeg_quality: cfg.jpeg_quality,
                mapping: frame.mapping,
                watch: Default::default(),
            };
            let mut credit = WaitBudget::zero();
            let stop = AtomicBool::new(false);
            let res = execute_batch_with_focus(
                &platform,
                &ctx,
                &parsed,
                &mut credit,
                &stop,
                1,
                None,
                keep_focus || keep_focus_enabled(),
            )
            .await;
            let mut result = serde_json::to_value(&res)?;
            if let Some(path) = &out {
                let after = wait_for_screen_stable(&platform, &ctx, Duration::from_millis(3000), &stop)
                    .await
                    .map_err(|e| anyhow::anyhow!("no screenshot of the result: {e}"));
                restore_user_focus(&platform, prev_focus, frame.window.as_ref().map(|w| w.pid)).await;
                let after = after?;
                fs::write(path, &after.jpeg).with_context(|| format!("cannot write {}", path.display()))?;
                result["screenshot"] = serde_json::json!(path.display().to_string());
            } else {
                restore_user_focus(&platform, prev_focus, frame.window.as_ref().map(|w| w.pid)).await;
            }
            println!("{}", serde_json::to_string_pretty(&result)?);
            done_or_error(&res)?;
        }
        Command::Exec {
            script,
            window,
            coord,
            trace_dir,
            dry_run,
        } => {
            let raw = fs::read_to_string(&script)
                .with_context(|| format!("failed to read {}", script.display()))?;
            let parsed = parse_script(&raw)
                .map_err(|(line, err)| anyhow::anyhow!("DSL error at line {line}: {err}"))?;
            let target = window.target();
            let mode = if dry_run {
                ExecutionMode::DryRun
            } else {
                cfg.mode
            };
            let target = bind_target(&platform, &target, mode).await?;
            let frame = platform
                .capture(&target, cfg.max_image_width, cfg.jpeg_quality)
                .await?;
            let prev_focus = capture_user_focus(&platform, frame.window.as_ref(), mode);
            ensure_target_focused(&platform, frame.window.as_ref(), mode).await;
            let ctx = ExecutionContext {
                mode,
                coord_space: coord.into(),
                cursor_speed: cfg.cursor_speed,
                typing_interval_us: cfg.typing_interval_us,
                target,
                max_image_width: cfg.max_image_width,
                jpeg_quality: cfg.jpeg_quality,
                mapping: frame.mapping,
                watch: Default::default(),
            };
            let mut trace = trace_dir
                .as_ref()
                .map(|d| TestTraceRecorder::create(d, "exec-script"))
                .transpose()?;
            if let Some(ref mut rec) = trace {
                let _ = rec.record(&TraceEvent::SessionStart {
                    run_id: rec.run_id().to_string(),
                    timestamp: TestTraceRecorder::now_iso(),
                    target: format!("{:?}", ctx.target),
                    task: script.display().to_string(),
                    coords: None,
                });
                let shot = rec
                    .save_screenshot("baseline", &frame.jpeg)
                    .ok()
                    .map(|p| p.display().to_string());
                let _ = rec.record(&TraceEvent::Observe {
                    step: 0,
                    frame_seq: frame.seq,
                    capture_ms: 0,
                    width: frame.width,
                    height: frame.height,
                    dirty_rect: frame.dirty_rect,
                    screenshot_path: shot,
                });
            }
            let mut credit = WaitBudget::zero();
            let stop = AtomicBool::new(false);
            let res =
                execute_batch(&platform, &ctx, &parsed, &mut credit, &stop, 1, trace.as_mut())
                    .await;
            restore_user_focus(&platform, prev_focus, frame.window.as_ref().map(|w| w.pid)).await;
            if let Some(ref mut rec) = trace {
                let passed =
                    res.failed_reason.is_none() && res.outcomes.iter().all(|o| o.ok) && !res.stopped;
                let summary = res
                    .terminal
                    .clone()
                    .unwrap_or_else(|| format!("Executed {} actions", res.outcomes.len()));
                let report = TestReport {
                    run_id: rec.run_id().to_string(),
                    task: script.display().to_string(),
                    passed,
                    inconclusive: false,
                    total_steps: 1,
                    total_actions: res.outcomes.len() as u32,
                    total_ms: res.total_ms,
                    checkpoints: res.checkpoints.clone(),
                    anomalies: res.failed_reason.iter().cloned().collect(),
                    summary: summary.clone(),
                    trace_dir: Some(rec.dir().display().to_string()),
                    token_usage: TokenUsage::default(),
                    verification: Vec::new(),
                    unverified_claims: Vec::new(),
                    screen_reactions: 0,
                };
                let _ = rec.record(&TraceEvent::SessionEnd {
                    timestamp: TestTraceRecorder::now_iso(),
                    passed,
                    total_steps: 1,
                    total_ms: res.total_ms,
                    summary,
                });
                let _ = rec.save_report(&report);
                let _ = rec.save_html_report(&report);
                let _ = rec.save_junit_xml(&report);
            }
            println!("{}", serde_json::to_string_pretty(&res)?);
            done_or_error(&res)?;
        }
        Command::Suite {
            file,
            text,
            window,
            model,
            review_model,
            trace_dir,
            html,
            junit,
            fail_fast,
            review,
            click_guard,
            no_click_guard,
            duplex,
            no_duplex,
            dry_run,
        } => {
            let review_override = review.as_deref().map(parse_review_mode).transpose()?;
            let click_guard_override = click_guard_choice(click_guard, no_click_guard);
            let duplex_override = duplex_choice(duplex, no_duplex);
            let (spec, base_dir) = if let Some(inline) = text {
                (
                    TestSuiteSpec::from_text_cases(&inline, "Inline Text QA Suite")?,
                    PathBuf::from("."),
                )
            } else if let Some(path) = file {
                let s = TestSuiteSpec::from_file_auto(&path)?;
                let dir = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."));
                (s, dir)
            } else {
                anyhow::bail!("provide a suite file path (.yaml/.md/.txt) or `--text \"...\"`");
            };
            let output_dir = trace_dir
                .or_else(|| cfg.trace_dir.clone().map(PathBuf::from))
                .or_else(|| Some(PathBuf::from("runs")));
            let runner = SuiteRunner::new(platform);
            let opts = SuiteRunOptions {
                window_override: window.selector(),
                model_override: model,
                mode_override: if dry_run {
                    Some(ExecutionMode::DryRun)
                } else {
                    mode_flag
                },
                fail_fast_override: fail_fast,
                output_dir,
                html_path: html,
                junit_path: junit,
                config: cfg,
                provider_override: None,
                reviewer_override: None,
                review_model_override: review_model,
                review_override,
                click_guard_override,
                ai_executor: Some(Arc::new(DuplexAiExecutor::new(duplex_override))),
            };
            let stop = Arc::new(AtomicBool::new(false));
            let report = runner.run(&spec, &base_dir, opts, stop).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            if !report.passed {
                let open = match report.inconclusive_cases() {
                    0 => String::new(),
                    n => format!(", {n} not confirmed (a person has to look)"),
                };
                anyhow::bail!(
                    "Test suite `{}` failed: {}/{} cases passed{open}",
                    report.name,
                    report.passed_cases,
                    report.total_cases
                );
            }
        }
        Command::Inspect { window, x, y } => {
            let target = window.target();
            let pt = match (x, y) {
                (Some(px), Some(py)) => Some(Point::new(px, py)),
                _ => None,
            };
            let elements = platform.inspect_ui(&target, pt).await?;
            println!("{}", serde_json::to_string_pretty(&elements)?);
        }
        Command::Run {
            task,
            window,
            model,
            review_model,
            max_steps,
            trace_dir,
            review,
            click_guard,
            no_click_guard,
            duplex,
            no_duplex,
            dry_run,
        } => {
            let review_mode = match cfg.resolve_review_mode_str(review.as_deref()) {
                Some(raw) => parse_review_mode(&raw)?,
                None => ReviewMode::default_for(true),
            };
            let duplex_override = duplex_choice(duplex, no_duplex);
            if let Ok(Some(plan)) = resolve_duplex(&cfg, model.as_deref(), duplex_override) {
                let rev = resolve_duplex_reviewer(&cfg, model.as_deref(), review_model.as_deref())
                    .ok()
                    .flatten()
                    .map(|r| format!("{}:{}", r.id, r.model))
                    .unwrap_or_else(|| "in-session".into());
                eprintln!(
                    "[ZeroFrame] channel=duplex provider={} model={} fps={:.1} barge_in={} reviewer={} review_mode={}",
                    plan.spec_id,
                    plan.model,
                    plan.stream_fps,
                    plan.barge_in,
                    rev,
                    review_mode.name(),
                );
            } else if let Ok(resolved) = cfg.resolve_provider(model.as_deref()) {
                eprintln!(
                    "[ZeroFrame] channel=standard provider={} ({:?}) model={} coord={:?} review_mode={}",
                    resolved.id,
                    resolved.auth_mode,
                    resolved.model,
                    resolved.coord_space,
                    review_mode.name(),
                );
            }
            let opts = RunOptions {
                task,
                target: window.target(),
                mode: if dry_run {
                    ExecutionMode::DryRun
                } else {
                    cfg.mode
                },
                cursor_speed: cfg.cursor_speed,
                typing_interval_us: cfg.typing_interval_us,
                max_image_width: cfg.max_image_width,
                jpeg_quality: cfg.jpeg_quality,
                max_steps,
                trace_dir: trace_dir.or_else(|| cfg.trace_dir.clone().map(PathBuf::from)),
                review_mode,
                click_guard: click_guard_choice(click_guard, no_click_guard).unwrap_or(true),
                ..Default::default()
            };
            let stop = Arc::new(AtomicBool::new(false));
            let dispatched = Box::pin(run_with_config(
                platform,
                &cfg,
                opts,
                model.as_deref(),
                review_model.as_deref(),
                duplex_override,
                stop,
            ))
            .await?;
            println!("{}", serde_json::to_string_pretty(&dispatched.report)?);
            if !dispatched.report.passed {
                anyhow::bail!("{}", dispatched.report.summary);
            }
        }
        Command::Review {
            run_dir,
            model,
            review,
            suite,
            case,
            at_step,
            repeat,
            prompt_only,
            out,
        } => {
            let asked = review.as_deref().map(parse_review_mode).transpose()?;
            let mode = asked.unwrap_or(ReviewMode::default_for(model.is_some()));
            let spec = suite.as_deref().map(TestSuiteSpec::from_file).transpose()?;
            let case_spec = match (&spec, case.as_deref()) {
                (Some(spec), Some(name)) => Some(
                    spec.cases
                        .iter()
                        .find(|c| c.name == name)
                        .ok_or_else(|| anyhow::anyhow!("no case `{name}` in the suite"))?,
                ),
                (Some(_), None) => anyhow::bail!("--suite needs --case"),
                (None, Some(_)) => anyhow::bail!("--case needs --suite"),
                (None, None) => None,
            };
            let replay_case = case_spec.map(|c| ReplayCase {
                case: c,
                check_steps: c.check_steps.unwrap_or(spec.as_ref().is_some_and(|s| s.check_steps)),
            });
            let rebuilt = rebuild_review(&run_dir, at_step, replay_case, mode)?;
            if let Some(dir) = out.as_ref() {
                std::fs::create_dir_all(dir)?;
                for (i, page) in rebuilt.shots.pages(mode).iter().enumerate() {
                    let page_no = if i == 0 { String::new() } else { format!("_{}", i + 1) };
                    std::fs::write(dir.join(format!("step{:03}_review{page_no}.jpg", rebuilt.step)), &page.0)?;
                }
            }
            let checks: Vec<serde_json::Value> = rebuilt
                .checks
                .iter()
                .map(|c| serde_json::json!({ "kind": c.kind.name(), "text": c.text }))
                .collect();
            let mut result = serde_json::json!({
                "run_dir": run_dir.display().to_string(),
                "step": rebuilt.step,
                "mode": mode.name(),
                "screenshots": rebuilt.shots.shot_lines(),
                "screenshot_details": rebuilt.shots.details,
                "checks": checks,
                "inputs": rebuilt.inputs,
                "facts": rebuilt.facts,
            });
            let mut failed: Option<String> = None;
            if prompt_only {
                result["system"] = serde_json::json!(zeroframe_engine::prompt::build_verify_system_prompt_for(mode));
                result["user"] = serde_json::json!(zeroframe_engine::prompt::build_verify_user_prompt(
                    &rebuilt.task,
                    &rebuilt.checks,
                    &rebuilt.shots,
                    &rebuilt.inputs,
                    &rebuilt.facts,
                    rebuilt.coords,
                    mode
                ));
            } else {
                let resolved = cfg.resolve_provider(model.as_deref())?;
                eprintln!("[ZeroFrame Review] provider={} model={} mode={}", resolved.id, resolved.model, mode.name());
                result["model"] = serde_json::json!(format!("{}:{}", resolved.id, resolved.model));
                let provider = build_provider(resolved)?;
                let mut usage = TokenUsage::default();
                let mut runs = Vec::new();
                for i in 1..=repeat.max(1) {
                    // Asking on would fail the same way.
                    if failed.is_some() {
                        break;
                    }
                    let outcome = review_run(
                        provider.as_ref(),
                        &ReviewInput {
                            task: &rebuilt.task,
                            checks: &rebuilt.checks,
                            shots: &rebuilt.shots,
                            inputs: &rebuilt.inputs,
                            facts: &rebuilt.facts,
                            coords: rebuilt.coords,
                            mode,
                        },
                        &mut usage,
                    )
                    .await;
                    if let Some(dir) = out.as_ref() {
                        std::fs::write(dir.join(format!("step{:03}_review_{i}.txt", rebuilt.step)), &outcome.transcript)?;
                    }
                    let passed = !outcome.checks.is_empty() && outcome.checks.iter().all(|c| c.passed());
                    failed = outcome.error;
                    runs.push(serde_json::json!({
                        "passed": passed,
                        "error": failed,
                        "cause": outcome.cause,
                        "verification": outcome.checks,
                        "transcript": outcome.transcript,
                    }));
                }
                result["runs"] = serde_json::json!(runs);
                result["token_usage"] = serde_json::to_value(&usage)?;
            }
            println!("{}", serde_json::to_string_pretty(&result)?);
            if let Some(why) = failed {
                anyhow::bail!("the run was not reviewed: {why}");
            }
        }
        Command::Realtime {
            task,
            provider,
            model,
            review_model,
            review,
            url,
            window,
            max_turns,
            stream_fps,
            no_full_duplex,
            no_barge_in,
            click_guard,
            no_click_guard,
            trace_dir,
            dry_run,
        } => {
            let resolved_provider_name = provider
                .or_else(|| cfg.duplex.provider.clone().filter(|s| !s.trim().is_empty()))
                .or_else(|| {
                    resolve_duplex(&cfg, None, Some(true))
                        .ok()
                        .flatten()
                        .map(|p| p.spec_id)
                })
                .unwrap_or_else(|| "openai-realtime".into());
            let spec = find_realtime_spec(&resolved_provider_name).ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown realtime provider `{resolved_provider_name}` (expected openai-realtime | gemini-live | doubao-realtime | qwen-realtime | custom-realtime)"
                )
            })?;
            let effective_model = model
                .or_else(|| cfg.duplex.model.clone().filter(|s| !s.trim().is_empty()));
            let effective_url = url
                .or_else(|| cfg.duplex.ws_url.clone().filter(|s| !s.trim().is_empty()));
            let effective_fps = spec.kind.stream_fps(stream_fps.unwrap_or(cfg.duplex.stream_fps));
            let effective_barge_in = !no_barge_in && cfg.duplex.barge_in;
            let review_mode = match cfg.resolve_review_mode_str(review.as_deref()) {
                Some(raw) => parse_review_mode(&raw)?,
                None => ReviewMode::default_for(true),
            };
            let api_key = resolve_duplex_api_key(&cfg, spec);
            let reviewer_resolved =
                resolve_duplex_reviewer(&cfg, None, review_model.as_deref())?;
            eprintln!(
                "[ZeroFrame Realtime] provider={} model={} url={} full_duplex={} fps={:.1} reviewer={} review_mode={}",
                spec.id,
                effective_model.as_deref().unwrap_or(spec.default_model),
                effective_url.as_deref().unwrap_or(spec.default_ws_url),
                !no_full_duplex,
                effective_fps,
                reviewer_resolved
                    .as_ref()
                    .map(|r| format!("{}:{}", r.id, r.model))
                    .unwrap_or_else(|| "in-session".into()),
                review_mode.name(),
            );
            let mut runner = RealtimeAgentRunner::new(platform);
            if let Some(rev) = reviewer_resolved {
                runner = runner.with_reviewer(build_provider(rev)?);
            }
            let opts = RealtimeRunOptions {
                provider: spec.kind,
                ws_url: effective_url,
                model: effective_model,
                api_key,
                task,
                review_mode,
                target: window.target(),
                mode: if dry_run {
                    ExecutionMode::DryRun
                } else {
                    cfg.mode
                },
                cursor_speed: cfg.cursor_speed,
                typing_interval_us: cfg.typing_interval_us,
                max_image_width: cfg.max_image_width,
                jpeg_quality: cfg.jpeg_quality,
                max_turns,
                trace_dir: trace_dir.or_else(|| cfg.trace_dir.map(PathBuf::from)),
                click_guard: click_guard_choice(click_guard, no_click_guard).unwrap_or(true),
                full_duplex: !no_full_duplex,
                stream_fps: effective_fps,
                stream_keepalive_ms: cfg.duplex.stream_keepalive_ms,
                barge_in_on_scene_change: effective_barge_in,
                ..Default::default()
            };
            let stop = Arc::new(AtomicBool::new(false));
            let report = Box::pin(runner.run_ws(opts, stop)).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            if !report.passed {
                anyhow::bail!("{}", report.summary);
            }
        }
        Command::Mcp { http, token } => {
            let state = McpState::new(platform, cfg);
            match http {
                Some(addr) => serve_http(state, addr, token).await?,
                None => serve_stdio(state).await?,
            }
        }
        Command::Bench { frames } => {
            run_benchmarks(&platform, frames).await?;
        }
    }
    Ok(())
}

fn yes_no(b: bool) -> &'static str {
    if b { "YES" } else { "NO" }
}

async fn run_benchmarks(platform: &Arc<dyn DesktopPlatform>, frames: usize) -> Result<()> {
    println!("=== ZeroFrame Latency Micro-Benchmarks ===");

    // 1. Streaming DSL parser benchmark (10,000 action lines)
    let t0 = Instant::now();
    let mut parser = StreamingActionParser::new();
    let mut parsed_count = 0usize;
    for _ in 0..2_000 {
        parsed_count += parser
            .feed("click 500 320\nhold w+shift 1200\naim 80 -15 8\nwait 150\ncheckpoint \"ok\"\n")
            .len();
    }
    let dsl_us = t0.elapsed().as_micros();
    println!(
        "1. Streaming DSL parser  : {parsed_count} actions in {dsl_us} µs ({:.2} µs/action)",
        dsl_us as f64 / parsed_count.max(1) as f64
    );

    // 2. 256x160 Luma grid dirty-rect benchmark (1,000 comparisons)
    let g1 = LumaGrid::solid(40);
    let mut g2 = LumaGrid::solid(40);
    g2.samples[50 * LumaGrid::DEFAULT_COLS + 100] = 220;
    g2.samples[50 * LumaGrid::DEFAULT_COLS + 101] = 220;
    let mut gate = FrameGate::default();
    let t1 = Instant::now();
    for i in 0..1_000 {
        let g = if i % 2 == 0 { g1.clone() } else { g2.clone() };
        let _ = gate.feed(g, 1280, 720);
    }
    let luma_us = t1.elapsed().as_micros();
    println!(
        "2. 256x160 Luma dirty-rect: 1000 diffs in {luma_us} µs ({:.2} µs/frame)",
        luma_us as f64 / 1000.0
    );

    // 3. Capture latency (cold 1st frame + warm p50/p95 from persistent hot stream)
    let target = CaptureTarget::PrimaryDisplay;
    let cold_t0 = Instant::now();
    match platform.capture(&target, 1280, 75).await {
        Ok(first) => {
            let cold_ms = cold_t0.elapsed().as_secs_f64() * 1000.0;
            let mut warm_ms = Vec::with_capacity(frames);
            for _ in 0..frames {
                let s = Instant::now();
                let _ = platform.capture(&target, 1280, 75).await?;
                warm_ms.push(s.elapsed().as_secs_f64() * 1000.0);
            }
            warm_ms.sort_by(|a, b| a.total_cmp(b));
            let p50 = warm_ms[warm_ms.len() / 2];
            let p95 = warm_ms[(warm_ms.len() * 95 / 100).min(warm_ms.len().saturating_sub(1))];
            println!(
                "3. Capture ({}x{}, {} B JPEG): cold={cold_ms:.2} ms | warm p50={p50:.2} ms, p95={p95:.2} ms",
                first.width,
                first.height,
                first.jpeg.len()
            );
        }
        Err(e) => {
            println!("3. Capture skipped ({e}) — run with `--mock` or grant Screen Recording permission.");
        }
    }
    Ok(())
}

/// What the flags say, else `ZEROFRAME_CLICK_GUARD` (`1` or `0`); `None`: not asked for.
fn click_guard_choice(on: bool, off: bool) -> Option<bool> {
    if on || off {
        return Some(on);
    }
    match std::env::var("ZEROFRAME_CLICK_GUARD").ok()?.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

/// What `--duplex` / `--no-duplex` say, else `ZEROFRAME_DUPLEX` (`1` or `0`); `None`: follow config.
fn duplex_choice(on: bool, off: bool) -> Option<bool> {
    if on || off {
        return Some(on);
    }
    match std::env::var("ZEROFRAME_DUPLEX").ok()?.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

/// An action that was not carried out is an error to whoever called, not only a line in the output.
fn done_or_error(res: &BatchOutcome) -> Result<()> {
    if let Some(reason) = &res.failed_reason {
        anyhow::bail!("FAIL: {reason}");
    }
    if let Some(failed) = res.outcomes.iter().find(|o| !o.ok) {
        anyhow::bail!("`{}` failed: {}", failed.dsl, failed.error.as_deref().unwrap_or("no reason given"));
    }
    Ok(())
}

/// The guide for agents, without the heading a skill file has.
fn guide() -> &'static str {
    let skill = include_str!("../../../skills/zeroframe/SKILL.md");
    skill.splitn(3, "---").nth(2).unwrap_or(skill).trim_start()
}

fn run_setup(only: &[String], list: bool, remove: bool) -> Result<()> {
    use setup::Outcome;
    let exe = std::env::current_exe().context("cannot tell where zeroframe is")?.display().to_string();
    let agents = setup::agents(&setup::Places::of_user()?);
    if let Some(unknown) = only.iter().find(|id| agents.iter().all(|a| a.id != id.as_str())) {
        let known: Vec<&str> = agents.iter().map(|a| a.id).collect();
        anyhow::bail!("unknown agent `{unknown}` (known: {})", known.join(", "));
    }
    let by_hand = || println!("\nAny other agent that supports MCP takes this entry:\n{:#}\nAgents that can only run commands: have them read `zeroframe guide`.", setup::snippet(&exe));
    if list {
        for a in &agents {
            println!("{:<16} {:<16} {}", a.id, a.name, if a.is_installed() { "installed" } else { "not found" });
        }
        by_hand();
        return Ok(());
    }
    let (mut handled, mut failed) = (0, 0);
    for a in &agents {
        if only.is_empty() && !a.is_installed() || !only.is_empty() && !only.iter().any(|id| id == a.id) {
            continue;
        }
        handled += 1;
        match (if remove { a.remove() } else { a.add(&exe) }, remove) {
            (Ok(Outcome::Done), false) => println!("{}: added", a.name),
            (Ok(Outcome::Done), true) => println!("{}: removed", a.name),
            (Ok(Outcome::AlreadyDone), false) => println!("{}: was already there", a.name),
            (Ok(Outcome::AlreadyDone), true) => println!("{}: was not there", a.name),
            (Ok(Outcome::ByHand(what)), _) => {
                failed += 1;
                println!("{}: to be done by hand. {what}", a.name);
            }
            (Err(e), _) => {
                failed += 1;
                println!("{}: did not work. {e:#}", a.name);
            }
        }
    }
    if handled == 0 {
        println!("No agent that setup knows was found on this computer.");
    }
    if !remove {
        if handled > failed {
            println!("\nRestart those agents, then ask one, for example: \"Use zeroframe to list my windows and show me one.\"");
        }
        by_hand();
    }
    if failed > 0 {
        anyhow::bail!("{failed} of {handled} agents need your hand, see above");
    }
    Ok(())
}

fn parse_review_mode(s: &str) -> Result<ReviewMode> {
    ReviewMode::parse(s).ok_or_else(|| anyhow::anyhow!("unknown review mode `{s}` (expected standard | describe | close_look)"))
}
