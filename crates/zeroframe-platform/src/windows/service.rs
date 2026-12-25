//! Windows elevated persistent service (`ZeroFrameElevatedService`).
//!
//! Runs a single `WindowsPlatform` instance inside an interactive, highest-privilege (`High IL`)
//! Windows Scheduled Task launched via `conhost.exe --headless` (zero console window).
//! Standard-privilege CLI and MCP processes automatically connect over a per-user Named Pipe
//! protected by:
//! 1. Kernel DACL granting access only to SYSTEM, Administrators, and the installing user SID
//! 2. Kernel Mandatory Label (`S:(ML;;NW;;;ME)`) blocking Low/Untrusted sandboxed processes
//! 3. `PIPE_REJECT_REMOTE_CLIENTS` blocking network/SMB clients
//! 4. Windows Session ID verification (`GetNamedPipeClientProcessId` + `ProcessIdToSessionId`)
//! 5. Per-start random 256-bit secret token stored in `%LOCALAPPDATA%\ZeroFrame\service.json`

use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::net::windows::named_pipe::ServerOptions;
use tokio::sync::watch;
use uuid::Uuid;
use windows::core::{BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows::Win32::System::Pipes::GetNamedPipeClientProcessId;
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, OpenProcessToken,
};

use super::{OwnedHandle, WindowsPlatform, is_current_process_elevated};
use crate::service_proto::{
    RemotePlatform, SERVICE_PROTOCOL_VERSION, ServiceHelloInfo, ServicePayload, ServiceRequest,
    ServiceResponse, StreamConnector, client_handshake, read_frame_sync, serve_connection,
    write_frame_sync,
};
use crate::{DesktopPlatform, PlatformError, Result};

pub const TASK_NAME: &str = "ZeroFrameElevatedService";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const ERROR_PIPE_BUSY: i32 = 231;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStateFile {
    pub protocol: u32,
    pub pipe: String,
    pub token: String,
    pub pid: u32,
    pub version: String,
    pub elevated: bool,
    pub binary: String,
    pub user_sid: String,
    pub started_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub platform: String,
    pub task_name: String,
    pub installed: bool,
    pub task_state: String,
    pub running: bool,
    pub elevated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pipe: Option<String>,
    pub binary: String,
    pub state_file: String,
    pub caller_elevated: bool,
    pub will_use_service: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElevatedActionResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<ServiceStatus>,
}

/// Stable admin-owned install location for the elevated service binary so non-elevated processes
/// cannot overwrite it (preventing local privilege escalation and build/upgrade file locks).
pub fn installed_binary_path() -> PathBuf {
    let base = std::env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    base.join("ZeroFrame").join("zeroframe-service.exe")
}

/// Per-user runtime state directory (`%LOCALAPPDATA%\ZeroFrame`).
pub fn default_state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        return dir.join("ZeroFrame");
    }
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ZeroFrame")
}

pub fn state_file_path(state_dir: &Path) -> PathBuf {
    state_dir.join("service.json")
}

pub fn pipe_name_for_sid(user_sid: &str) -> String {
    format!(r"\\.\pipe\zeroframe-service-{user_sid}")
}

/// Strict validation before interpolating a SID into SDDL, pipe names, or Scheduled Task XML.
pub fn is_valid_sid_string(sid: &str) -> bool {
    sid.starts_with("S-")
        && sid.len() >= 6
        && sid.len() <= 128
        && sid.bytes().all(|b| b.is_ascii_digit() || b == b'-' || b == b'S')
        && sid[2..].bytes().all(|b| b.is_ascii_digit() || b == b'-')
}

/// Return the Windows string SID (`S-1-5-21-...`) of the current process's user token.
pub fn current_user_sid() -> Result<String> {
    let mut tok = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) }
        .map_err(|e| PlatformError::InputFailed(format!("OpenProcessToken(self): {e}")))?;
    let tok = OwnedHandle(tok);

    let mut len = 0u32;
    let _ = unsafe { GetTokenInformation(tok.0, TokenUser, None, 0, &mut len) };
    if (len as usize) < size_of::<TOKEN_USER>() {
        return Err(PlatformError::InputFailed(
            "GetTokenInformation(TokenUser) returned an empty buffer".into(),
        ));
    }
    let words = (len as usize).div_ceil(size_of::<usize>());
    let mut buf = vec![0usize; words];
    unsafe {
        GetTokenInformation(
            tok.0,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            len,
            &mut len,
        )
    }
    .map_err(|e| PlatformError::InputFailed(format!("GetTokenInformation(TokenUser): {e}")))?;

    let user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let mut raw = PWSTR::null();
    unsafe { ConvertSidToStringSidW(user.User.Sid, &mut raw) }
        .map_err(|e| PlatformError::InputFailed(format!("ConvertSidToStringSidW: {e}")))?;
    let sid = unsafe { raw.to_string() }
        .map_err(|e| PlatformError::InputFailed(format!("invalid UTF-16 SID: {e}")));
    unsafe {
        let _ = LocalFree(Some(HLOCAL(raw.0.cast())));
    }
    let sid = sid?;
    if !is_valid_sid_string(&sid) {
        return Err(PlatformError::InputFailed(format!(
            "unexpected user SID format: {sid}"
        )));
    }
    Ok(sid)
}

fn generate_token() -> String {
    format!(
        "{:032x}{:032x}",
        Uuid::new_v4().as_u128(),
        Uuid::new_v4().as_u128()
    )
}

/// Owned Win32 security descriptor built from an SDDL string.
struct PipeSecurity {
    sd: PSECURITY_DESCRIPTOR,
}

// SAFETY: `sd` points to an immutable self-relative security descriptor on the process heap
// allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW` and freed on `Drop`.
unsafe impl Send for PipeSecurity {}
unsafe impl Sync for PipeSecurity {}

impl PipeSecurity {
    fn for_user_sid(user_sid: &str) -> Result<Self> {
        if !is_valid_sid_string(user_sid) {
            return Err(PlatformError::InputFailed(format!(
                "invalid user SID `{user_sid}`"
            )));
        }
        // Protected DACL: SYSTEM, Administrators, and this exact user only.
        // Medium mandatory label (`NW` = NO_WRITE_UP): permits this user's normal apps
        // (Medium IL) while blocking Low/Untrusted sandboxed processes.
        let sddl = format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{user_sid})S:(ML;;NW;;;ME)");
        let wide: Vec<u16> = std::ffi::OsStr::new(&sddl)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        }
        .map_err(|e| {
            PlatformError::InputFailed(format!("failed to build pipe security descriptor: {e}"))
        })?;
        Ok(Self { sd })
    }

    fn as_attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd.0,
            bInheritHandle: BOOL(0),
        }
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        if !self.sd.0.is_null() {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.sd.0)));
            }
        }
    }
}

fn verify_same_session(pipe_handle: HANDLE) -> bool {
    let mut client_pid = 0u32;
    if unsafe { GetNamedPipeClientProcessId(pipe_handle, &mut client_pid) }.is_err()
        || client_pid == 0
    {
        return false;
    }
    let mut client_session = 0u32;
    let mut self_session = 0u32;
    let ok_client = unsafe { ProcessIdToSessionId(client_pid, &mut client_session) }.is_ok();
    let ok_self = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut self_session) }.is_ok();
    ok_client && ok_self && client_session == self_session
}

fn create_pipe_instance(
    pipe_name: &str,
    sec: &PipeSecurity,
    first: bool,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    let mut sa = sec.as_attributes();
    let mut opts = ServerOptions::new();
    opts.first_pipe_instance(first).reject_remote_clients(true);
    unsafe {
        opts.create_with_security_attributes_raw(
            pipe_name,
            (&mut sa as *mut SECURITY_ATTRIBUTES).cast::<c_void>(),
        )
    }
}

fn write_state_file(state_dir: &Path, state: &ServiceStateFile) -> Result<()> {
    fs::create_dir_all(state_dir).map_err(|e| {
        PlatformError::InputFailed(format!(
            "cannot create service state dir {}: {e}",
            state_dir.display()
        ))
    })?;
    let path = state_file_path(state_dir);
    let tmp = state_dir.join(format!("service.json.tmp.{}", std::process::id()));
    let body = serde_json::to_vec_pretty(state)
        .map_err(|e| PlatformError::InputFailed(format!("serialize service state: {e}")))?;
    fs::write(&tmp, &body).map_err(|e| {
        PlatformError::InputFailed(format!("cannot write {}: {e}", tmp.display()))
    })?;
    if fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
        fs::write(&path, &body).map_err(|e| {
            PlatformError::InputFailed(format!("cannot write {}: {e}", path.display()))
        })?;
    }
    Ok(())
}

pub fn read_state_file(state_dir: &Path) -> Option<ServiceStateFile> {
    let raw = fs::read(state_file_path(state_dir)).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn remove_own_state_file(state_dir: &Path, my_pid: u32) {
    if read_state_file(state_dir).is_some_and(|s| s.pid == my_pid) {
        let _ = fs::remove_file(state_file_path(state_dir));
    }
}

fn open_pipe_with_retry(pipe_name: &str) -> Result<File> {
    let deadline = Instant::now() + Duration::from_millis(600);
    loop {
        match OpenOptions::new().read(true).write(true).open(pipe_name) {
            Ok(file) => return Ok(file),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                return Err(PlatformError::InputFailed(format!(
                    "cannot connect to ZeroFrame service pipe `{pipe_name}`: {e}"
                )));
            }
        }
    }
}

/// Client connector backed by the per-user Windows Named Pipe described in `service.json`.
pub struct NamedPipeConnector {
    state_dir: PathBuf,
}

impl NamedPipeConnector {
    pub fn new(state_dir: PathBuf) -> Self {
        Self { state_dir }
    }
}

impl StreamConnector for NamedPipeConnector {
    type Stream = File;

    fn connect(&self) -> Result<(Self::Stream, ServiceHelloInfo)> {
        let state = read_state_file(&self.state_dir).ok_or_else(|| {
            PlatformError::InputFailed("ZeroFrame service state file not found".into())
        })?;
        if state.protocol != SERVICE_PROTOCOL_VERSION {
            return Err(PlatformError::Unsupported(format!(
                "ZeroFrame service protocol mismatch: got {}, expected {SERVICE_PROTOCOL_VERSION}",
                state.protocol
            )));
        }
        let mut file = open_pipe_with_retry(&state.pipe)?;
        let info = client_handshake(&mut file, &state.token)?;
        Ok((file, info))
    }
}

/// Run the persistent Windows service daemon loop (normally invoked by the Scheduled Task via
/// `conhost.exe --headless`).
pub async fn run_service(state_dir: PathBuf, user_sid_override: Option<String>) -> Result<()> {
    run_service_with_pipe(state_dir, user_sid_override, None).await
}

async fn run_service_with_pipe(
    state_dir: PathBuf,
    user_sid_override: Option<String>,
    pipe_override: Option<String>,
) -> Result<()> {
    let user_sid = match user_sid_override {
        Some(sid) if is_valid_sid_string(&sid) => sid,
        Some(bad) => {
            return Err(PlatformError::InputFailed(format!(
                "invalid --user-sid `{bad}`"
            )));
        }
        None => current_user_sid()?,
    };
    let pipe_name = pipe_override.unwrap_or_else(|| pipe_name_for_sid(&user_sid));
    let sec = PipeSecurity::for_user_sid(&user_sid)?;
    let token = Arc::new(generate_token());
    let my_pid = std::process::id();
    let elevated = is_current_process_elevated();
    let version = env!("CARGO_PKG_VERSION").to_string();
    let binary = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_default();

    // Retry briefly on first pipe bind in case a previous instance is still finishing shutdown.
    let mut server = {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match create_pipe_instance(&pipe_name, &sec, true) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => {
                    return Err(PlatformError::InputFailed(format!(
                        "cannot bind ZeroFrame service pipe `{pipe_name}` (is another instance already running?): {e}"
                    )));
                }
            }
        }
    };

    let state = ServiceStateFile {
        protocol: SERVICE_PROTOCOL_VERSION,
        pipe: pipe_name.clone(),
        token: (*token).clone(),
        pid: my_pid,
        version: version.clone(),
        elevated,
        binary,
        user_sid,
        started_at: Utc::now().to_rfc3339(),
    };
    write_state_file(&state_dir, &state)?;

    let platform: Arc<dyn DesktopPlatform> = Arc::new(WindowsPlatform::new());
    let hello_info = ServiceHelloInfo {
        pid: my_pid,
        version,
        elevated,
    };
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    tracing::info!(
        pid = my_pid,
        elevated,
        pipe = %pipe_name,
        "ZeroFrame service listening"
    );

    loop {
        tokio::select! {
            _ = shutdown_rx.wait_for(|v| *v) => {
                tracing::info!("ZeroFrame service received shutdown request");
                break;
            }
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("ZeroFrame service interrupted by Ctrl+C");
                break;
            }
            connected = server.connect() => {
                if let Err(e) = connected {
                    tracing::warn!("named pipe accept error: {e}");
                    continue;
                }
                let client = server;
                match create_pipe_instance(&pipe_name, &sec, false) {
                    Ok(next) => server = next,
                    Err(e) => {
                        tracing::error!("failed to recreate service pipe instance: {e}");
                        break;
                    }
                }
                let handle = HANDLE(client.as_raw_handle() as *mut _);
                if !verify_same_session(handle) {
                    tracing::warn!("rejected ZeroFrame service client from another Windows session");
                    continue;
                }
                let plat = Arc::clone(&platform);
                let info = hello_info.clone();
                let tok = Arc::clone(&token);
                let stop = shutdown_tx.clone();
                tokio::spawn(async move {
                    serve_connection(client, plat, info, tok, stop).await;
                });
            }
        }
    }

    remove_own_state_file(&state_dir, my_pid);
    Ok(())
}

/// Check if an elevated service is currently running and transparently route through it when the
/// current process is non-elevated. Returns `None` when already elevated, opted out via env, or no
/// live service is reachable.
pub fn try_connect_elevated_service() -> Option<Arc<dyn DesktopPlatform>> {
    if env_truthy("ZEROFRAME_NO_SERVICE") || env_truthy("ZEROFRAME_DIRECT") {
        return None;
    }
    let allow_non_elevated = env_truthy("ZEROFRAME_ALLOW_NON_ELEVATED_SERVICE");
    if is_current_process_elevated() && !allow_non_elevated {
        return None;
    }
    let state_dir = std::env::var_os("ZEROFRAME_SERVICE_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(default_state_dir);
    let state = read_state_file(&state_dir)?;
    if state.protocol != SERVICE_PROTOCOL_VERSION || (!state.elevated && !allow_non_elevated) {
        return None;
    }
    let connector = NamedPipeConnector::new(state_dir);
    let (stream, info) = connector.connect().ok()?;
    if !info.elevated && !allow_non_elevated {
        return None;
    }
    Some(Arc::new(RemotePlatform::new(connector, stream, info)))
}

fn env_truthy(key: &str) -> bool {
    std::env::var(key)
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Ping the service described in `state_dir`.
pub fn ping_service(state_dir: &Path) -> Option<ServiceHelloInfo> {
    let connector = NamedPipeConnector::new(state_dir.to_path_buf());
    let (mut stream, _) = connector.connect().ok()?;
    write_frame_sync(&mut stream, &ServiceRequest::Ping, &[]).ok()?;
    let (resp, _): (ServiceResponse, _) = read_frame_sync(&mut stream).ok()?;
    match resp {
        ServiceResponse::Ok {
            payload:
                ServicePayload::Pong {
                    pid,
                    version,
                    elevated,
                },
        } => Some(ServiceHelloInfo {
            pid,
            version,
            elevated,
        }),
        _ => None,
    }
}

/// Ask a running service to shut down cleanly over its authenticated Named Pipe (no UAC needed).
pub fn request_shutdown(state_dir: &Path) -> bool {
    let connector = NamedPipeConnector::new(state_dir.to_path_buf());
    let Ok((mut stream, _)) = connector.connect() else {
        return false;
    };
    if write_frame_sync(&mut stream, &ServiceRequest::Shutdown, &[]).is_err() {
        return false;
    }
    let _ = read_frame_sync::<_, ServiceResponse>(&mut stream);
    true
}

// --- Windows Scheduled Task Management -----------------------------------------------------------

fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn encode_ps_utf16_b64(script: &str) -> String {
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn run_powershell(script: &str) -> Result<String> {
    let wrapped = format!("$ProgressPreference = 'SilentlyContinue'; {script}");
    let encoded = encode_ps_utf16_b64(&wrapped);
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-OutputFormat",
            "Text",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &encoded,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| PlatformError::InputFailed(format!("failed to launch powershell.exe: {e}")))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(PlatformError::InputFailed(detail));
    }
    Ok(stdout)
}

fn query_task_state() -> (bool, String) {
    let script = format!(
        "$t = Get-ScheduledTask -TaskName {} -ErrorAction SilentlyContinue; \
         if ($null -eq $t) {{ 'NotInstalled' }} else {{ [string]$t.State }}",
        ps_quote(TASK_NAME)
    );
    match run_powershell(&script) {
        Ok(s) if s == "NotInstalled" || s.is_empty() => (false, "NotInstalled".into()),
        Ok(s) => (true, s),
        Err(_) => (false, "Unknown".into()),
    }
}

/// Inspect Scheduled Task + live pipe health (always read-only, never needs UAC).
pub fn service_status(state_dir: &Path) -> ServiceStatus {
    let (installed, task_state) = query_task_state();
    let state_file = read_state_file(state_dir);
    let pong = ping_service(state_dir);
    let caller_elevated = is_current_process_elevated();
    let running = pong.is_some();
    let elevated = pong
        .as_ref()
        .map(|p| p.elevated)
        .unwrap_or_else(|| state_file.as_ref().is_some_and(|s| s.elevated));
    let will_use_service =
        running && elevated && !caller_elevated && !env_truthy("ZEROFRAME_NO_SERVICE");

    let note = if running && elevated {
        if caller_elevated {
            Some("Running elevated; current process is already elevated so it operates directly.".into())
        } else {
            Some("Running elevated; ZeroFrame CLI and MCP commands route through this service automatically.".into())
        }
    } else if installed {
        Some("Scheduled task is installed but not responding. Run `zeroframe service start` or `zeroframe service install`.".into())
    } else {
        Some("Not installed. Run `zeroframe service install` once to control administrator games without UAC prompts.".into())
    };

    ServiceStatus {
        platform: "windows".into(),
        task_name: TASK_NAME.into(),
        installed,
        task_state,
        running,
        elevated,
        pid: pong.as_ref().map(|p| p.pid),
        version: pong.as_ref().map(|p| p.version.clone()),
        pipe: state_file.as_ref().map(|s| s.pipe.clone()),
        binary: installed_binary_path().display().to_string(),
        state_file: state_file_path(state_dir).display().to_string(),
        caller_elevated,
        will_use_service,
        note,
    }
}

fn wait_until_stopped(state_dir: &Path, old_pid: Option<u32>, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let ping = ping_service(state_dir);
        let still_alive = match (old_pid, ping) {
            (Some(pid), _) => WindowsPlatform::is_pid_alive_sync(pid),
            (None, Some(_)) => true,
            (None, None) => false,
        };
        if !still_alive {
            return true;
        }
        thread::sleep(Duration::from_millis(80));
    }
    false
}

fn wait_until_running(
    state_dir: &Path,
    previous_pid: Option<u32>,
    timeout: Duration,
) -> Option<ServiceHelloInfo> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(info) = ping_service(state_dir)
            && previous_pid != Some(info.pid)
        {
            return Some(info);
        }
        thread::sleep(Duration::from_millis(120));
    }
    None
}

fn stop_running_elevated_service(state_dir: &Path) {
    let old_pid = ping_service(state_dir)
        .map(|p| p.pid)
        .or_else(|| read_state_file(state_dir).map(|s| s.pid));
    let _ = request_shutdown(state_dir);
    if wait_until_stopped(state_dir, old_pid, Duration::from_secs(2)) {
        return;
    }
    let script = format!(
        "Stop-ScheduledTask -TaskName {} -ErrorAction SilentlyContinue",
        ps_quote(TASK_NAME)
    );
    let _ = run_powershell(&script);
    if wait_until_stopped(state_dir, old_pid, Duration::from_secs(2)) {
        return;
    }
    // Last resort (only when already elevated): terminate specifically the recorded service PID
    // if its image name is `zeroframe-service`.
    if let Some(pid) = old_pid {
        let kill = format!(
            "$p = Get-Process -Id {pid} -ErrorAction SilentlyContinue; \
             if ($p -and $p.ProcessName -eq 'zeroframe-service') {{ Stop-Process -Id {pid} -Force -ErrorAction SilentlyContinue }}"
        );
        let _ = run_powershell(&kill);
        let _ = wait_until_stopped(state_dir, Some(pid), Duration::from_secs(2));
    }
}

/// Perform the privileged installation steps (must be called while elevated).
pub fn install_elevated(
    source_exe: &Path,
    state_dir: &Path,
    user_sid: &str,
) -> Result<ServiceStatus> {
    if !is_current_process_elevated() {
        return Err(PlatformError::PermissionDenied(
            "install_elevated requires administrator privileges".into(),
        ));
    }
    if !is_valid_sid_string(user_sid) {
        return Err(PlatformError::InputFailed(format!(
            "invalid user SID `{user_sid}`"
        )));
    }
    let old_pid = ping_service(state_dir).map(|p| p.pid);
    stop_running_elevated_service(state_dir);

    let dest = installed_binary_path();
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            PlatformError::InputFailed(format!("cannot create {}: {e}", parent.display()))
        })?;
    }
    if source_exe != dest {
        fs::copy(source_exe, &dest).map_err(|e| {
            PlatformError::InputFailed(format!(
                "cannot copy {} to {}: {e}",
                source_exe.display(),
                dest.display()
            ))
        })?;
    }

    let conhost = PathBuf::from(
        std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()),
    )
    .join("System32")
    .join("conhost.exe");
    let task_args = format!(
        "--headless \"{}\" service run --state-dir \"{}\" --user-sid \"{}\"",
        dest.display(),
        state_dir.display(),
        user_sid
    );

    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         $sidObj = New-Object System.Security.Principal.SecurityIdentifier({sid}); \
         $account = $sidObj.Translate([System.Security.Principal.NTAccount]).Value; \
         $action = New-ScheduledTaskAction -Execute {exec} -Argument {args}; \
         $trigger = New-ScheduledTaskTrigger -AtLogOn -User $account; \
         $principal = New-ScheduledTaskPrincipal -UserId $account -LogonType Interactive -RunLevel Highest; \
         $settings = New-ScheduledTaskSettingsSet \
           -AllowStartIfOnBatteries \
           -DontStopIfGoingOnBatteries \
           -StartWhenAvailable \
           -MultipleInstances IgnoreNew \
           -ExecutionTimeLimit ([TimeSpan]::Zero) \
           -RestartCount 999 \
           -RestartInterval (New-TimeSpan -Minutes 1); \
         Register-ScheduledTask -TaskName {name} -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Description 'ZeroFrame elevated desktop & game testing helper' -Force | Out-Null; \
         Start-ScheduledTask -TaskName {name}",
        exec = ps_quote(&conhost.display().to_string()),
        args = ps_quote(&task_args),
        sid = ps_quote(user_sid),
        name = ps_quote(TASK_NAME),
    );
    run_powershell(&script)?;

    let info = wait_until_running(state_dir, old_pid, Duration::from_secs(6)).ok_or_else(|| {
        PlatformError::InputFailed(
            "ZeroFrame elevated service was registered and started, but did not respond on its pipe within 6 seconds"
                .into(),
        )
    })?;
    if !info.elevated {
        return Err(PlatformError::PermissionDenied(
            "ZeroFrame service started, but is not running with elevated privileges".into(),
        ));
    }

    Ok(service_status(state_dir))
}

/// Perform the privileged uninstallation steps (must be called while elevated).
pub fn uninstall_elevated(state_dir: &Path) -> Result<ServiceStatus> {
    if !is_current_process_elevated() {
        return Err(PlatformError::PermissionDenied(
            "uninstall_elevated requires administrator privileges".into(),
        ));
    }
    stop_running_elevated_service(state_dir);

    let script = format!(
        "Unregister-ScheduledTask -TaskName {} -Confirm:$false -ErrorAction SilentlyContinue",
        ps_quote(TASK_NAME)
    );
    let _ = run_powershell(&script);

    let dest = installed_binary_path();
    let _ = fs::remove_file(&dest);
    if let Some(parent) = dest.parent() {
        let _ = fs::remove_dir(parent);
    }
    let _ = fs::remove_file(state_file_path(state_dir));

    Ok(service_status(state_dir))
}

/// Start the installed Scheduled Task (must be called while elevated).
pub fn start_elevated(state_dir: &Path) -> Result<ServiceStatus> {
    if !is_current_process_elevated() {
        return Err(PlatformError::PermissionDenied(
            "start_elevated requires administrator privileges".into(),
        ));
    }
    if let Some(info) = ping_service(state_dir)
        && info.elevated
    {
        return Ok(service_status(state_dir));
    }
    let (installed, _) = query_task_state();
    if !installed {
        return Err(PlatformError::TargetNotFound(
            "ZeroFrameElevatedService is not installed; run `zeroframe service install` first"
                .into(),
        ));
    }
    let script = format!(
        "$ErrorActionPreference = 'Stop'; Start-ScheduledTask -TaskName {}",
        ps_quote(TASK_NAME)
    );
    run_powershell(&script)?;
    if wait_until_running(state_dir, None, Duration::from_secs(6)).is_none() {
        return Err(PlatformError::InputFailed(
            "ZeroFrame service did not come online within 6 seconds".into(),
        ));
    }
    Ok(service_status(state_dir))
}

/// Stop the running service. Tries authenticated pipe shutdown first (needs no UAC), falling back
/// to elevated `Stop-ScheduledTask` only if the daemon did not respond.
pub fn stop_service(state_dir: &Path) -> Result<ServiceStatus> {
    let old_pid = ping_service(state_dir).map(|p| p.pid);
    if old_pid.is_none() {
        return Ok(service_status(state_dir));
    }
    let _ = request_shutdown(state_dir);
    if wait_until_stopped(state_dir, old_pid, Duration::from_secs(3)) {
        return Ok(service_status(state_dir));
    }
    if is_current_process_elevated() {
        stop_running_elevated_service(state_dir);
        return Ok(service_status(state_dir));
    }
    run_elevated_subcommand(&["service", "stop", "--elevated-child"], state_dir)
}

pub fn install_service(source_exe: Option<&Path>, state_dir: &Path) -> Result<ServiceStatus> {
    let src = match source_exe {
        Some(p) => p.to_path_buf(),
        None => std::env::current_exe()
            .map_err(|e| PlatformError::InputFailed(format!("current_exe: {e}")))?,
    };
    let user_sid = current_user_sid()?;
    if is_current_process_elevated() {
        return install_elevated(&src, state_dir, &user_sid);
    }

    let src_s = src.display().to_string();
    let dir_s = state_dir.display().to_string();
    let _ = run_elevated_subcommand(
        &[
            "service",
            "install",
            "--elevated-child",
            "--source-exe",
            &src_s,
            "--state-dir",
            &dir_s,
            "--user-sid",
            &user_sid,
        ],
        state_dir,
    )?;

    // End-to-end verification from the non-elevated caller side (proves Medium -> High pipe works).
    let info = ping_service(state_dir).ok_or_else(|| {
        PlatformError::InputFailed(
            "ZeroFrame elevated service installed, but non-elevated pipe ping failed".into(),
        )
    })?;
    if !info.elevated {
        return Err(PlatformError::PermissionDenied(
            "ZeroFrame service responded, but without elevated privileges".into(),
        ));
    }
    Ok(service_status(state_dir))
}

pub fn uninstall_service(state_dir: &Path) -> Result<ServiceStatus> {
    if is_current_process_elevated() {
        return uninstall_elevated(state_dir);
    }
    let dir_s = state_dir.display().to_string();
    let _ = run_elevated_subcommand(
        &["service", "uninstall", "--elevated-child", "--state-dir", &dir_s],
        state_dir,
    )?;
    Ok(service_status(state_dir))
}

pub fn start_service(state_dir: &Path) -> Result<ServiceStatus> {
    if let Some(info) = ping_service(state_dir)
        && info.elevated
    {
        return Ok(service_status(state_dir));
    }
    if is_current_process_elevated() {
        return start_elevated(state_dir);
    }
    let dir_s = state_dir.display().to_string();
    let _ = run_elevated_subcommand(
        &["service", "start", "--elevated-child", "--state-dir", &dir_s],
        state_dir,
    )?;
    Ok(service_status(state_dir))
}

pub fn restart_service(state_dir: &Path) -> Result<ServiceStatus> {
    let _ = stop_service(state_dir)?;
    start_service(state_dir)
}

/// Idempotent one-step readiness check: returns immediately with zero UAC prompt if the elevated
/// service is already running, starts it if installed and stopped, or installs it once if absent.
pub fn ensure_service(source_exe: Option<&Path>, state_dir: &Path) -> Result<ServiceStatus> {
    let status = service_status(state_dir);
    if status.running && status.elevated {
        return Ok(status);
    }
    if status.installed {
        return start_service(state_dir);
    }
    install_service(source_exe, state_dir)
}

/// Re-launch the current `zeroframe.exe` through Windows UAC (`Start-Process -Verb RunAs -Wait`)
/// and read back its structured JSON result.
fn run_elevated_subcommand(args: &[&str], state_dir: &Path) -> Result<ServiceStatus> {
    let exe = std::env::current_exe()
        .map_err(|e| PlatformError::InputFailed(format!("current_exe: {e}")))?;
    let result_path = std::env::temp_dir().join(format!("zeroframe-svc-{}.json", Uuid::new_v4()));
    let result_s = result_path.display().to_string();

    let mut all_args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    all_args.push("--result-file".into());
    all_args.push(result_s);

    // Format Windows command-line quoting cleanly for Start-Process -ArgumentList
    // (avoiding trailing backslash escaping the closing quote).
    let arg_line = all_args
        .iter()
        .map(|a| {
            let trimmed = if a.len() > 3 && a.ends_with('\\') {
                a.trim_end_matches('\\')
            } else {
                a.as_str()
            };
            format!("\"{}\"", trimmed.replace('"', "\\\""))
        })
        .collect::<Vec<_>>()
        .join(" ");

    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         try {{ \
           $p = Start-Process -FilePath {exe} -ArgumentList {args} -Verb RunAs -WindowStyle Hidden -Wait -PassThru; \
           Write-Output ('EXIT=' + $p.ExitCode) \
         }} catch {{ \
           $msg = $_.Exception.Message; \
           if ($msg -match 'cancel|1223|取消') {{ Write-Error 'UAC_CANCELLED'; exit 1223 }} \
           Write-Error $msg; exit 1 \
         }}",
        exe = ps_quote(&exe.display().to_string()),
        args = ps_quote(&arg_line),
    );

    let ps_res = run_powershell(&script);
    let parsed = fs::read(&result_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<ElevatedActionResult>(&b).ok());
    let _ = fs::remove_file(&result_path);

    if let Some(res) = parsed {
        if res.ok {
            return Ok(res.status.unwrap_or_else(|| service_status(state_dir)));
        }
        return Err(PlatformError::InputFailed(
            res.error
                .unwrap_or_else(|| "elevated ZeroFrame helper failed".into()),
        ));
    }

    match ps_res {
        Ok(_) => Ok(service_status(state_dir)),
        Err(PlatformError::InputFailed(msg)) if msg.contains("UAC_CANCELLED") => {
            Err(PlatformError::PermissionDenied(
                "UAC elevation was cancelled by the user".into(),
            ))
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sid_validation_accepts_windows_sids_and_rejects_sddl_injection() {
        assert!(is_valid_sid_string("S-1-5-21-3623811015-3361044348-30300820-1013"));
        assert!(is_valid_sid_string("S-1-5-18"));
        assert!(!is_valid_sid_string(""));
        assert!(!is_valid_sid_string("WD"));
        assert!(!is_valid_sid_string("S-1-5-21)(A;;GA;;;WD"));
        assert!(!is_valid_sid_string("S-1-5-21;drop"));
    }

    #[test]
    fn current_user_sid_and_pipe_security_work_on_windows() {
        let sid = current_user_sid().expect("must resolve current user SID");
        assert!(is_valid_sid_string(&sid), "{sid}");
        let sec = PipeSecurity::for_user_sid(&sid).expect("SDDL must compile");
        assert!(!sec.sd.0.is_null());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn named_pipe_service_round_trips_real_windows_platform() {
        let state_dir =
            std::env::temp_dir().join(format!("zeroframe-svc-test-{}", Uuid::new_v4()));
        let test_pipe = format!(r"\\.\pipe\zeroframe-service-test-{}", Uuid::new_v4());
        let dir_srv = state_dir.clone();
        // Use an isolated test pipe name so tests never collide with a live installed service.
        let srv_handle =
            tokio::spawn(async move { run_service_with_pipe(dir_srv, None, Some(test_pipe)).await });

        // Wait until the service binds and writes service.json.
        let dir_wait = state_dir.clone();
        let info = tokio::task::spawn_blocking(move || {
            wait_until_running(&dir_wait, None, Duration::from_secs(4))
        })
        .await
        .unwrap()
        .expect("Windows Named Pipe service did not answer Ping");
        assert_eq!(info.pid, std::process::id());

        // Connect through RemotePlatform + NamedPipeConnector and call real WindowsPlatform methods.
        let connector = NamedPipeConnector::new(state_dir.clone());
        let (stream, hello) = tokio::task::spawn_blocking({
            let c = NamedPipeConnector::new(state_dir.clone());
            move || c.connect()
        })
        .await
        .unwrap()
        .unwrap();
        let remote = Arc::new(RemotePlatform::new(connector, stream, hello));

        let displays = {
            let r = Arc::clone(&remote);
            tokio::task::spawn_blocking(move || r.list_displays())
                .await
                .unwrap()
                .unwrap()
        };
        assert!(!displays.is_empty(), "expected at least one display");

        let caps = {
            let r = Arc::clone(&remote);
            tokio::task::spawn_blocking(move || r.capabilities())
                .await
                .unwrap()
        };
        assert_eq!(caps.os, "windows");
        assert!(caps.notes[0].contains("ZeroFrame Service active"), "{:?}", caps.notes);

        // Shut down cleanly over the authenticated Named Pipe.
        assert!(request_shutdown(&state_dir));
        let exit_res = tokio::time::timeout(Duration::from_secs(3), srv_handle)
            .await
            .expect("service did not exit after Shutdown")
            .unwrap();
        assert!(exit_res.is_ok(), "{exit_res:?}");
        assert!(!state_file_path(&state_dir).exists(), "service.json must be cleaned up on exit");
        let _ = fs::remove_dir_all(&state_dir);
    }
}
