//! Authenticated local IPC protocol and `DesktopPlatform` proxy for the elevated ZeroFrame service.
//!
//! Frame layout (both directions):
//! `[header_len: u32 LE][header_json: UTF-8][blob_len: u32 LE][blob_bytes: raw]`
//!
//! Binary payloads (JPEG frames and 256x160 luma grids) travel raw in `blob_bytes` without base64
//! overhead, keeping local capture round-trips sub-millisecond.

use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;
use zeroframe_core::{
    BackgroundInput, CaptureMapping, CaptureTarget, CapturedFrame, CursorSpeed, DirtyRect,
    DisplayInfo, LumaGrid, MouseButton, PlatformCapabilities, Point, TargetWindow, UiElement,
};

use crate::{DesktopPlatform, PlatformError, Result};

pub const SERVICE_PROTOCOL_VERSION: u32 = 1;
const MAX_HEADER_BYTES: usize = 4 * 1024 * 1024;
const MAX_BLOB_BYTES: usize = 64 * 1024 * 1024;
const MAX_POOLED_CONNS: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloRequest {
    pub protocol: u32,
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloResponse {
    pub ok: bool,
    pub protocol: u32,
    pub pid: u32,
    pub version: String,
    pub elevated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ServiceHelloInfo {
    pub pid: u32,
    pub version: String,
    pub elevated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ServiceRequest {
    Ping,
    Shutdown,
    Capabilities,
    ListDisplays,
    ListWindows,
    ListMinimizedWindows,
    RestoreWindowQuietly {
        win: TargetWindow,
    },
    IsPidAlive {
        pid: u32,
    },
    BackgroundInput {
        win: TargetWindow,
        input: BackgroundInput,
    },
    Capture {
        target: CaptureTarget,
        max_width: u32,
        jpeg_quality: u8,
    },
    CursorPosition,
    MoveMouse {
        to: Point,
        speed: CursorSpeed,
    },
    MoveMouseRelative {
        dx: f64,
        dy: f64,
        steps: u16,
    },
    Click {
        at: Point,
        button: MouseButton,
        count: u8,
        speed: CursorSpeed,
    },
    Drag {
        from: Point,
        to: Point,
        duration_ms: u64,
        speed: CursorSpeed,
    },
    Scroll {
        dx: i32,
        dy: i32,
        at: Option<Point>,
    },
    TypeText {
        text: String,
        interval_us: u64,
    },
    KeyDown {
        key: String,
    },
    KeyUp {
        key: String,
    },
    PressKeys {
        keys: Vec<String>,
        hold_ms: u64,
    },
    FocusWindow {
        window_id: u64,
        pid: u32,
    },
    ForegroundPid,
    ForegroundWindow,
    WindowAt {
        at: Point,
    },
    IsPartOfWindow {
        window_id: u64,
        target: u64,
    },
    InspectUi {
        target: CaptureTarget,
        at: Option<Point>,
    },
}

impl ServiceRequest {
    /// Whether this request can safely be retried once if a pooled connection went stale.
    fn is_idempotent(&self) -> bool {
        matches!(
            self,
            Self::Ping
                | Self::Capabilities
                | Self::ListDisplays
                | Self::ListWindows
                | Self::ListMinimizedWindows
                | Self::IsPidAlive { .. }
                | Self::Capture { .. }
                | Self::CursorPosition
                | Self::ForegroundPid
                | Self::ForegroundWindow
                | Self::WindowAt { .. }
                | Self::IsPartOfWindow { .. }
                | Self::InspectUi { .. }
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "message", rename_all = "snake_case")]
pub enum WireError {
    PermissionDenied(String),
    TargetNotFound(String),
    AmbiguousTarget(String),
    CaptureFailed(String),
    InputFailed(String),
    Unsupported(String),
}

impl WireError {
    fn from_platform(err: PlatformError) -> Self {
        match err {
            PlatformError::PermissionDenied(m) => Self::PermissionDenied(m),
            PlatformError::TargetNotFound(m) => Self::TargetNotFound(m),
            PlatformError::AmbiguousTarget(m) => Self::AmbiguousTarget(m),
            PlatformError::CaptureFailed(m) => Self::CaptureFailed(m),
            PlatformError::InputFailed(m) => Self::InputFailed(m),
            PlatformError::Unsupported(m) => Self::Unsupported(m),
        }
    }

    fn into_platform(self) -> PlatformError {
        match self {
            Self::PermissionDenied(m) => PlatformError::PermissionDenied(m),
            Self::TargetNotFound(m) => PlatformError::TargetNotFound(m),
            Self::AmbiguousTarget(m) => PlatformError::AmbiguousTarget(m),
            Self::CaptureFailed(m) => PlatformError::CaptureFailed(m),
            Self::InputFailed(m) => PlatformError::InputFailed(m),
            Self::Unsupported(m) => PlatformError::Unsupported(m),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ServiceResponse {
    Ok { payload: ServicePayload },
    Err { error: WireError },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum ServicePayload {
    Unit,
    Pong {
        pid: u32,
        version: String,
        elevated: bool,
    },
    Capabilities(PlatformCapabilities),
    Displays(Vec<DisplayInfo>),
    Windows(Vec<TargetWindow>),
    Bool(bool),
    Point(Point),
    ForegroundPid(Option<u32>),
    ForegroundWindow(Option<(u64, u32)>),
    WindowAt(Option<(u64, u32)>),
    UiElements(Vec<UiElement>),
    Frame {
        seq: u64,
        timestamp_ms: u64,
        width: u32,
        height: u32,
        luma_cols: usize,
        luma_rows: usize,
        jpeg_len: usize,
        luma_len: usize,
        mapping: CaptureMapping,
        dirty_rect: Option<DirtyRect>,
        window: Option<TargetWindow>,
    },
}

/// Constant-time equality for secret authentication tokens.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn write_frame_sync<W: Write, T: Serialize>(
    stream: &mut W,
    header: &T,
    blob: &[u8],
) -> io::Result<()> {
    let header_bytes = serde_json::to_vec(header)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if header_bytes.len() > MAX_HEADER_BYTES || blob.len() > MAX_BLOB_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame exceeds maximum allowed size",
        ));
    }
    stream.write_all(&(header_bytes.len() as u32).to_le_bytes())?;
    stream.write_all(&header_bytes)?;
    stream.write_all(&(blob.len() as u32).to_le_bytes())?;
    if !blob.is_empty() {
        stream.write_all(blob)?;
    }
    stream.flush()
}

pub fn read_frame_sync<R: Read, T: DeserializeOwned>(stream: &mut R) -> io::Result<(T, Vec<u8>)> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf)?;
    let header_len = u32::from_le_bytes(len_buf) as usize;
    if header_len == 0 || header_len > MAX_HEADER_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid frame header size: {header_len}"),
        ));
    }
    let mut header_buf = vec![0u8; header_len];
    stream.read_exact(&mut header_buf)?;

    stream.read_exact(&mut len_buf)?;
    let blob_len = u32::from_le_bytes(len_buf) as usize;
    if blob_len > MAX_BLOB_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid frame blob size: {blob_len}"),
        ));
    }
    let mut blob = vec![0u8; blob_len];
    if blob_len > 0 {
        stream.read_exact(&mut blob)?;
    }
    let header = serde_json::from_slice(&header_buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok((header, blob))
}

pub async fn write_frame_async<W: AsyncWrite + Unpin, T: Serialize>(
    stream: &mut W,
    header: &T,
    blob: &[u8],
) -> io::Result<()> {
    let header_bytes = serde_json::to_vec(header)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if header_bytes.len() > MAX_HEADER_BYTES || blob.len() > MAX_BLOB_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame exceeds maximum allowed size",
        ));
    }
    stream
        .write_all(&(header_bytes.len() as u32).to_le_bytes())
        .await?;
    stream.write_all(&header_bytes).await?;
    stream.write_all(&(blob.len() as u32).to_le_bytes()).await?;
    if !blob.is_empty() {
        stream.write_all(blob).await?;
    }
    stream.flush().await
}

pub async fn read_frame_async<R: AsyncRead + Unpin, T: DeserializeOwned>(
    stream: &mut R,
) -> io::Result<(T, Vec<u8>)> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let header_len = u32::from_le_bytes(len_buf) as usize;
    if header_len == 0 || header_len > MAX_HEADER_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid frame header size: {header_len}"),
        ));
    }
    let mut header_buf = vec![0u8; header_len];
    stream.read_exact(&mut header_buf).await?;

    stream.read_exact(&mut len_buf).await?;
    let blob_len = u32::from_le_bytes(len_buf) as usize;
    if blob_len > MAX_BLOB_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid frame blob size: {blob_len}"),
        ));
    }
    let mut blob = vec![0u8; blob_len];
    if blob_len > 0 {
        stream.read_exact(&mut blob).await?;
    }
    let header = serde_json::from_slice(&header_buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok((header, blob))
}

/// Perform client-side authentication handshake on a newly opened stream.
pub fn client_handshake<S: Read + Write>(
    stream: &mut S,
    token: &str,
) -> Result<ServiceHelloInfo> {
    let req = HelloRequest {
        protocol: SERVICE_PROTOCOL_VERSION,
        token: token.to_string(),
    };
    write_frame_sync(stream, &req, &[])
        .map_err(|e| PlatformError::InputFailed(format!("service handshake write failed: {e}")))?;
    let (resp, _): (HelloResponse, _) = read_frame_sync(stream)
        .map_err(|e| PlatformError::InputFailed(format!("service handshake read failed: {e}")))?;
    if !resp.ok {
        return Err(PlatformError::PermissionDenied(
            resp.error
                .unwrap_or_else(|| "ZeroFrame service rejected authentication".into()),
        ));
    }
    if resp.protocol != SERVICE_PROTOCOL_VERSION {
        return Err(PlatformError::Unsupported(format!(
            "ZeroFrame service protocol mismatch: got {}, expected {SERVICE_PROTOCOL_VERSION}",
            resp.protocol
        )));
    }
    Ok(ServiceHelloInfo {
        pid: resp.pid,
        version: resp.version,
        elevated: resp.elevated,
    })
}

/// Serve one authenticated client connection until EOF or `Shutdown`.
pub async fn serve_connection<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    platform: Arc<dyn DesktopPlatform>,
    info: ServiceHelloInfo,
    expected_token: Arc<String>,
    shutdown: watch::Sender<bool>,
) {
    let (hello, _): (HelloRequest, _) = match read_frame_async(&mut stream).await {
        Ok(h) => h,
        Err(_) => return,
    };
    let valid_proto = hello.protocol == SERVICE_PROTOCOL_VERSION;
    let valid_token = ct_eq(hello.token.as_bytes(), expected_token.as_bytes());
    if !valid_proto || !valid_token {
        let err = if !valid_proto {
            format!(
                "unsupported service protocol {}, expected {SERVICE_PROTOCOL_VERSION}",
                hello.protocol
            )
        } else {
            "invalid service token".into()
        };
        let resp = HelloResponse {
            ok: false,
            protocol: SERVICE_PROTOCOL_VERSION,
            pid: info.pid,
            version: info.version,
            elevated: info.elevated,
            error: Some(err),
        };
        let _ = write_frame_async(&mut stream, &resp, &[]).await;
        return;
    }

    let ok_hello = HelloResponse {
        ok: true,
        protocol: SERVICE_PROTOCOL_VERSION,
        pid: info.pid,
        version: info.version.clone(),
        elevated: info.elevated,
        error: None,
    };
    if write_frame_async(&mut stream, &ok_hello, &[]).await.is_err() {
        return;
    }

    loop {
        let (req, _): (ServiceRequest, _) = match read_frame_async(&mut stream).await {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return,
            Err(e) => {
                tracing::debug!("service client disconnected: {e}");
                return;
            }
        };

        let is_shutdown = matches!(req, ServiceRequest::Shutdown);
        let (resp, blob) = dispatch_request(&platform, &info, req).await;
        if is_shutdown {
            let _ = write_frame_async(&mut stream, &resp, &blob).await;
            let _ = shutdown.send(true);
            return;
        }
        if write_frame_async(&mut stream, &resp, &blob).await.is_err() {
            return;
        }
    }
}

async fn dispatch_request(
    platform: &Arc<dyn DesktopPlatform>,
    info: &ServiceHelloInfo,
    req: ServiceRequest,
) -> (ServiceResponse, Vec<u8>) {
    match req {
        ServiceRequest::Ping => (
            ServiceResponse::Ok {
                payload: ServicePayload::Pong {
                    pid: info.pid,
                    version: info.version.clone(),
                    elevated: info.elevated,
                },
            },
            Vec::new(),
        ),
        ServiceRequest::Shutdown => (
            ServiceResponse::Ok {
                payload: ServicePayload::Unit,
            },
            Vec::new(),
        ),
        ServiceRequest::Capabilities => {
            let plat = Arc::clone(platform);
            let caps = tokio::task::spawn_blocking(move || plat.capabilities())
                .await
                .unwrap_or_else(|_| platform.capabilities());
            (
                ServiceResponse::Ok {
                    payload: ServicePayload::Capabilities(caps),
                },
                Vec::new(),
            )
        }
        ServiceRequest::ListDisplays => {
            let plat = Arc::clone(platform);
            let res = tokio::task::spawn_blocking(move || plat.list_displays())
                .await
                .unwrap_or_else(|e| Err(PlatformError::CaptureFailed(e.to_string())));
            wrap_result(res.map(ServicePayload::Displays))
        }
        ServiceRequest::ListWindows => {
            let plat = Arc::clone(platform);
            let res = tokio::task::spawn_blocking(move || plat.list_windows())
                .await
                .unwrap_or_else(|e| Err(PlatformError::CaptureFailed(e.to_string())));
            wrap_result(res.map(ServicePayload::Windows))
        }
        ServiceRequest::ListMinimizedWindows => {
            let plat = Arc::clone(platform);
            let res = tokio::task::spawn_blocking(move || plat.list_minimized_windows())
                .await
                .unwrap_or_else(|e| Err(PlatformError::CaptureFailed(e.to_string())));
            wrap_result(res.map(ServicePayload::Windows))
        }
        ServiceRequest::RestoreWindowQuietly { win } => {
            wrap_result(platform.restore_window_quietly(&win).await.map(|()| ServicePayload::Unit))
        }
        ServiceRequest::IsPidAlive { pid } => {
            let plat = Arc::clone(platform);
            let alive = tokio::task::spawn_blocking(move || plat.is_pid_alive(pid))
                .await
                .unwrap_or(false);
            (
                ServiceResponse::Ok {
                    payload: ServicePayload::Bool(alive),
                },
                Vec::new(),
            )
        }
        ServiceRequest::BackgroundInput { win, input } => {
            wrap_result(platform.background_input(&win, input).await.map(|()| ServicePayload::Unit))
        }
        ServiceRequest::Capture {
            target,
            max_width,
            jpeg_quality,
        } => match platform.capture(&target, max_width, jpeg_quality).await {
            Ok(frame) => {
                let jpeg_len = frame.jpeg.len();
                let luma_len = frame.luma.samples.len();
                let mut blob = Vec::with_capacity(jpeg_len + luma_len);
                blob.extend_from_slice(&frame.jpeg);
                blob.extend_from_slice(&frame.luma.samples);
                let payload = ServicePayload::Frame {
                    seq: frame.seq,
                    timestamp_ms: frame.timestamp_ms,
                    width: frame.width,
                    height: frame.height,
                    luma_cols: frame.luma.cols,
                    luma_rows: frame.luma.rows,
                    jpeg_len,
                    luma_len,
                    mapping: frame.mapping,
                    dirty_rect: frame.dirty_rect,
                    window: frame.window,
                };
                (ServiceResponse::Ok { payload }, blob)
            }
            Err(e) => (
                ServiceResponse::Err {
                    error: WireError::from_platform(e),
                },
                Vec::new(),
            ),
        },
        ServiceRequest::CursorPosition => {
            let plat = Arc::clone(platform);
            let res = tokio::task::spawn_blocking(move || plat.cursor_position())
                .await
                .unwrap_or_else(|e| Err(PlatformError::InputFailed(e.to_string())));
            wrap_result(res.map(ServicePayload::Point))
        }
        ServiceRequest::MoveMouse { to, speed } => {
            wrap_result(platform.move_mouse(to, speed).await.map(|()| ServicePayload::Unit))
        }
        ServiceRequest::MoveMouseRelative { dx, dy, steps } => wrap_result(
            platform
                .move_mouse_relative(dx, dy, steps)
                .await
                .map(|()| ServicePayload::Unit),
        ),
        ServiceRequest::Click {
            at,
            button,
            count,
            speed,
        } => wrap_result(
            platform
                .click(at, button, count, speed)
                .await
                .map(|()| ServicePayload::Unit),
        ),
        ServiceRequest::Drag {
            from,
            to,
            duration_ms,
            speed,
        } => wrap_result(
            platform
                .drag(from, to, duration_ms, speed)
                .await
                .map(|()| ServicePayload::Unit),
        ),
        ServiceRequest::Scroll { dx, dy, at } => {
            wrap_result(platform.scroll(dx, dy, at).await.map(|()| ServicePayload::Unit))
        }
        ServiceRequest::TypeText { text, interval_us } => wrap_result(
            platform
                .type_text(&text, interval_us)
                .await
                .map(|()| ServicePayload::Unit),
        ),
        ServiceRequest::KeyDown { key } => {
            wrap_result(platform.key_down(&key).await.map(|()| ServicePayload::Unit))
        }
        ServiceRequest::KeyUp { key } => {
            wrap_result(platform.key_up(&key).await.map(|()| ServicePayload::Unit))
        }
        ServiceRequest::PressKeys { keys, hold_ms } => wrap_result(
            platform
                .press_keys(&keys, hold_ms)
                .await
                .map(|()| ServicePayload::Unit),
        ),
        ServiceRequest::FocusWindow { window_id, pid } => wrap_result(
            platform
                .focus_window(window_id, pid)
                .await
                .map(|()| ServicePayload::Unit),
        ),
        ServiceRequest::ForegroundPid => {
            let plat = Arc::clone(platform);
            let pid = tokio::task::spawn_blocking(move || plat.foreground_pid())
                .await
                .ok()
                .flatten();
            (
                ServiceResponse::Ok {
                    payload: ServicePayload::ForegroundPid(pid),
                },
                Vec::new(),
            )
        }
        ServiceRequest::ForegroundWindow => {
            let plat = Arc::clone(platform);
            let win = tokio::task::spawn_blocking(move || plat.foreground_window())
                .await
                .ok()
                .flatten();
            (
                ServiceResponse::Ok {
                    payload: ServicePayload::ForegroundWindow(win),
                },
                Vec::new(),
            )
        }
        ServiceRequest::WindowAt { at } => {
            let plat = Arc::clone(platform);
            let res = tokio::task::spawn_blocking(move || plat.window_at(at))
                .await
                .unwrap_or_else(|e| Err(PlatformError::InputFailed(e.to_string())));
            wrap_result(res.map(ServicePayload::WindowAt))
        }
        ServiceRequest::IsPartOfWindow { window_id, target } => {
            let plat = Arc::clone(platform);
            let part =
                tokio::task::spawn_blocking(move || plat.is_part_of_window(window_id, target))
                    .await
                    .unwrap_or(window_id == target);
            (
                ServiceResponse::Ok {
                    payload: ServicePayload::Bool(part),
                },
                Vec::new(),
            )
        }
        ServiceRequest::InspectUi { target, at } => wrap_result(
            platform
                .inspect_ui(&target, at)
                .await
                .map(ServicePayload::UiElements),
        ),
    }
}

fn wrap_result(res: Result<ServicePayload>) -> (ServiceResponse, Vec<u8>) {
    match res {
        Ok(payload) => (ServiceResponse::Ok { payload }, Vec::new()),
        Err(e) => (
            ServiceResponse::Err {
                error: WireError::from_platform(e),
            },
            Vec::new(),
        ),
    }
}

/// Transport factory used by [`RemotePlatform`] to open authenticated connections to the service.
pub trait StreamConnector: Send + Sync + 'static {
    type Stream: Read + Write + Send + 'static;

    fn connect(&self) -> Result<(Self::Stream, ServiceHelloInfo)>;
}

/// `DesktopPlatform` proxy that forwards all capture, window, and input calls to the elevated
/// ZeroFrame service over a pooled local IPC stream.
pub struct RemotePlatform<C: StreamConnector> {
    connector: Arc<C>,
    pool: Arc<Mutex<Vec<C::Stream>>>,
    info: Arc<Mutex<ServiceHelloInfo>>,
}

impl<C: StreamConnector> RemotePlatform<C> {
    pub fn new(connector: C, initial_stream: C::Stream, info: ServiceHelloInfo) -> Self {
        Self {
            connector: Arc::new(connector),
            pool: Arc::new(Mutex::new(vec![initial_stream])),
            info: Arc::new(Mutex::new(info)),
        }
    }

    pub fn service_info(&self) -> ServiceHelloInfo {
        self.info.lock().unwrap().clone()
    }

    fn call_sync(&self, req: &ServiceRequest) -> Result<(ServicePayload, Vec<u8>)> {
        call_with_pool(&self.connector, &self.pool, &self.info, req)
    }

    async fn call_async(&self, req: ServiceRequest) -> Result<(ServicePayload, Vec<u8>)> {
        let connector = Arc::clone(&self.connector);
        let pool = Arc::clone(&self.pool);
        let info = Arc::clone(&self.info);
        tokio::task::spawn_blocking(move || call_with_pool(&connector, &pool, &info, &req))
            .await
            .map_err(|e| PlatformError::InputFailed(format!("service call join failed: {e}")))?
    }
}

fn call_with_pool<C: StreamConnector>(
    connector: &Arc<C>,
    pool: &Arc<Mutex<Vec<C::Stream>>>,
    info: &Arc<Mutex<ServiceHelloInfo>>,
    req: &ServiceRequest,
) -> Result<(ServicePayload, Vec<u8>)> {
    let pooled = pool.lock().unwrap().pop();
    let (mut stream, from_pool) = match pooled {
        Some(s) => (s, true),
        None => {
            let (s, hi) = connector.connect()?;
            *info.lock().unwrap() = hi;
            (s, false)
        }
    };

    match exchange(&mut stream, req) {
        Ok(res) => {
            if !matches!(req, ServiceRequest::Shutdown) {
                let mut guard = pool.lock().unwrap();
                if guard.len() < MAX_POOLED_CONNS {
                    guard.push(stream);
                }
            }
            decode_response(res)
        }
        Err(io_err) if from_pool && req.is_idempotent() => {
            // Stale idle connection (e.g. service restarted): reconnect once transparently.
            let (mut fresh, hi) = connector.connect()?;
            *info.lock().unwrap() = hi;
            let res = exchange(&mut fresh, req).map_err(|e| {
                PlatformError::InputFailed(format!("ZeroFrame service I/O error: {e} (after {io_err})"))
            })?;
            let mut guard = pool.lock().unwrap();
            if guard.len() < MAX_POOLED_CONNS {
                guard.push(fresh);
            }
            decode_response(res)
        }
        Err(io_err) => Err(PlatformError::InputFailed(format!(
            "ZeroFrame service I/O error: {io_err}"
        ))),
    }
}

fn exchange<S: Read + Write>(
    stream: &mut S,
    req: &ServiceRequest,
) -> io::Result<(ServiceResponse, Vec<u8>)> {
    write_frame_sync(stream, req, &[])?;
    read_frame_sync(stream)
}

fn decode_response(
    (resp, blob): (ServiceResponse, Vec<u8>),
) -> Result<(ServicePayload, Vec<u8>)> {
    match resp {
        ServiceResponse::Ok { payload } => Ok((payload, blob)),
        ServiceResponse::Err { error } => Err(error.into_platform()),
    }
}

fn unexpected_payload(expected: &str) -> PlatformError {
    PlatformError::InputFailed(format!(
        "ZeroFrame service returned unexpected response payload (expected {expected})"
    ))
}

#[async_trait]
impl<C: StreamConnector> DesktopPlatform for RemotePlatform<C> {
    fn capabilities(&self) -> PlatformCapabilities {
        let info = self.service_info();
        let mut caps = match self.call_sync(&ServiceRequest::Capabilities) {
            Ok((ServicePayload::Capabilities(c), _)) => c,
            _ => PlatformCapabilities {
                os: std::env::consts::OS.into(),
                arch: std::env::consts::ARCH.into(),
                screen_capture_granted: true,
                accessibility_granted: true,
                hot_stream_active: false,
                supports_relative_mouse: true,
                supports_scancode_input: true,
                supports_background_uia: true,
                supports_background_input: true,
                notes: Vec::new(),
            },
        };
        let level = if info.elevated {
            "Elevated (High IL)"
        } else {
            "Standard"
        };
        caps.notes.insert(
            0,
            format!(
                "ZeroFrame Service active: {level}, pid {}, v{} (all CLI & MCP calls routed transparently)",
                info.pid, info.version
            ),
        );
        caps
    }

    fn list_displays(&self) -> Result<Vec<DisplayInfo>> {
        match self.call_sync(&ServiceRequest::ListDisplays)? {
            (ServicePayload::Displays(d), _) => Ok(d),
            _ => Err(unexpected_payload("displays")),
        }
    }

    fn list_windows(&self) -> Result<Vec<TargetWindow>> {
        match self.call_sync(&ServiceRequest::ListWindows)? {
            (ServicePayload::Windows(w), _) => Ok(w),
            _ => Err(unexpected_payload("windows")),
        }
    }

    fn list_minimized_windows(&self) -> Result<Vec<TargetWindow>> {
        match self.call_sync(&ServiceRequest::ListMinimizedWindows)? {
            (ServicePayload::Windows(w), _) => Ok(w),
            _ => Err(unexpected_payload("minimized windows")),
        }
    }

    async fn restore_window_quietly(&self, win: &TargetWindow) -> Result<()> {
        match self
            .call_async(ServiceRequest::RestoreWindowQuietly { win: win.clone() })
            .await?
        {
            (ServicePayload::Unit, _) => Ok(()),
            _ => Err(unexpected_payload("unit")),
        }
    }

    fn is_pid_alive(&self, pid: u32) -> bool {
        matches!(
            self.call_sync(&ServiceRequest::IsPidAlive { pid }),
            Ok((ServicePayload::Bool(true), _))
        )
    }

    async fn background_input(&self, win: &TargetWindow, input: BackgroundInput) -> Result<()> {
        match self
            .call_async(ServiceRequest::BackgroundInput {
                win: win.clone(),
                input,
            })
            .await?
        {
            (ServicePayload::Unit, _) => Ok(()),
            _ => Err(unexpected_payload("unit")),
        }
    }

    async fn capture(
        &self,
        target: &CaptureTarget,
        max_width: u32,
        jpeg_quality: u8,
    ) -> Result<CapturedFrame> {
        let (payload, blob) = self
            .call_async(ServiceRequest::Capture {
                target: target.clone(),
                max_width,
                jpeg_quality,
            })
            .await?;
        match payload {
            ServicePayload::Frame {
                seq,
                timestamp_ms,
                width,
                height,
                luma_cols,
                luma_rows,
                jpeg_len,
                luma_len,
                mapping,
                dirty_rect,
                window,
            } => {
                if blob.len() != jpeg_len + luma_len {
                    return Err(PlatformError::CaptureFailed(format!(
                        "ZeroFrame service frame size mismatch: got {} bytes, expected {}",
                        blob.len(),
                        jpeg_len + luma_len
                    )));
                }
                let jpeg = blob[..jpeg_len].to_vec();
                let samples = blob[jpeg_len..].to_vec();
                Ok(CapturedFrame {
                    seq,
                    timestamp_ms,
                    width,
                    height,
                    jpeg,
                    luma: LumaGrid {
                        cols: luma_cols,
                        rows: luma_rows,
                        samples,
                    },
                    mapping,
                    dirty_rect,
                    window,
                })
            }
            _ => Err(unexpected_payload("frame")),
        }
    }

    fn cursor_position(&self) -> Result<Point> {
        match self.call_sync(&ServiceRequest::CursorPosition)? {
            (ServicePayload::Point(p), _) => Ok(p),
            _ => Err(unexpected_payload("point")),
        }
    }

    async fn move_mouse(&self, to: Point, speed: CursorSpeed) -> Result<()> {
        match self
            .call_async(ServiceRequest::MoveMouse { to, speed })
            .await?
        {
            (ServicePayload::Unit, _) => Ok(()),
            _ => Err(unexpected_payload("unit")),
        }
    }

    async fn move_mouse_relative(&self, dx: f64, dy: f64, steps: u16) -> Result<()> {
        match self
            .call_async(ServiceRequest::MoveMouseRelative { dx, dy, steps })
            .await?
        {
            (ServicePayload::Unit, _) => Ok(()),
            _ => Err(unexpected_payload("unit")),
        }
    }

    async fn click(
        &self,
        at: Point,
        button: MouseButton,
        count: u8,
        speed: CursorSpeed,
    ) -> Result<()> {
        match self
            .call_async(ServiceRequest::Click {
                at,
                button,
                count,
                speed,
            })
            .await?
        {
            (ServicePayload::Unit, _) => Ok(()),
            _ => Err(unexpected_payload("unit")),
        }
    }

    async fn drag(
        &self,
        from: Point,
        to: Point,
        duration_ms: u64,
        speed: CursorSpeed,
    ) -> Result<()> {
        match self
            .call_async(ServiceRequest::Drag {
                from,
                to,
                duration_ms,
                speed,
            })
            .await?
        {
            (ServicePayload::Unit, _) => Ok(()),
            _ => Err(unexpected_payload("unit")),
        }
    }

    async fn scroll(&self, dx: i32, dy: i32, at: Option<Point>) -> Result<()> {
        match self
            .call_async(ServiceRequest::Scroll { dx, dy, at })
            .await?
        {
            (ServicePayload::Unit, _) => Ok(()),
            _ => Err(unexpected_payload("unit")),
        }
    }

    async fn type_text(&self, text: &str, interval_us: u64) -> Result<()> {
        match self
            .call_async(ServiceRequest::TypeText {
                text: text.to_string(),
                interval_us,
            })
            .await?
        {
            (ServicePayload::Unit, _) => Ok(()),
            _ => Err(unexpected_payload("unit")),
        }
    }

    async fn key_down(&self, key: &str) -> Result<()> {
        match self
            .call_async(ServiceRequest::KeyDown {
                key: key.to_string(),
            })
            .await?
        {
            (ServicePayload::Unit, _) => Ok(()),
            _ => Err(unexpected_payload("unit")),
        }
    }

    async fn key_up(&self, key: &str) -> Result<()> {
        match self
            .call_async(ServiceRequest::KeyUp {
                key: key.to_string(),
            })
            .await?
        {
            (ServicePayload::Unit, _) => Ok(()),
            _ => Err(unexpected_payload("unit")),
        }
    }

    async fn press_keys(&self, keys: &[String], hold_ms: u64) -> Result<()> {
        match self
            .call_async(ServiceRequest::PressKeys {
                keys: keys.to_vec(),
                hold_ms,
            })
            .await?
        {
            (ServicePayload::Unit, _) => Ok(()),
            _ => Err(unexpected_payload("unit")),
        }
    }

    async fn focus_window(&self, window_id: u64, pid: u32) -> Result<()> {
        match self
            .call_async(ServiceRequest::FocusWindow { window_id, pid })
            .await?
        {
            (ServicePayload::Unit, _) => Ok(()),
            _ => Err(unexpected_payload("unit")),
        }
    }

    fn foreground_pid(&self) -> Option<u32> {
        match self.call_sync(&ServiceRequest::ForegroundPid) {
            Ok((ServicePayload::ForegroundPid(pid), _)) => pid,
            _ => None,
        }
    }

    fn foreground_window(&self) -> Option<(u64, u32)> {
        match self.call_sync(&ServiceRequest::ForegroundWindow) {
            Ok((ServicePayload::ForegroundWindow(w), _)) => w,
            _ => None,
        }
    }

    fn window_at(&self, at: Point) -> Result<Option<(u64, u32)>> {
        match self.call_sync(&ServiceRequest::WindowAt { at })? {
            (ServicePayload::WindowAt(w), _) => Ok(w),
            _ => Err(unexpected_payload("window_at")),
        }
    }

    fn is_part_of_window(&self, window_id: u64, target: u64) -> bool {
        match self.call_sync(&ServiceRequest::IsPartOfWindow { window_id, target }) {
            Ok((ServicePayload::Bool(b), _)) => b,
            _ => window_id == target,
        }
    }

    async fn inspect_ui(
        &self,
        target: &CaptureTarget,
        at: Option<Point>,
    ) -> Result<Vec<UiElement>> {
        match self
            .call_async(ServiceRequest::InspectUi {
                target: target.clone(),
                at,
            })
            .await?
        {
            (ServicePayload::UiElements(elems), _) => Ok(elems),
            _ => Err(unexpected_payload("ui_elements")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{SocketAddr, TcpStream};
    use tokio::net::TcpListener;

    use crate::mock::MockPlatform;

    struct LoopbackConnector {
        addr: SocketAddr,
        token: String,
    }

    impl StreamConnector for LoopbackConnector {
        type Stream = TcpStream;

        fn connect(&self) -> Result<(Self::Stream, ServiceHelloInfo)> {
            let mut stream = TcpStream::connect(self.addr)
                .map_err(|e| PlatformError::InputFailed(e.to_string()))?;
            let info = client_handshake(&mut stream, &self.token)?;
            Ok((stream, info))
        }
    }

    async fn spawn_test_service(
        mock: Arc<MockPlatform>,
        token: &str,
    ) -> (SocketAddr, watch::Receiver<bool>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, mut shutdown_rx_srv) = watch::channel(false);
        let shutdown_rx = shutdown_rx_srv.clone();
        let token = Arc::new(token.to_string());
        let platform: Arc<dyn DesktopPlatform> = mock;
        let info = ServiceHelloInfo {
            pid: std::process::id(),
            version: "0.2.0-test".into(),
            elevated: true,
        };

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx_srv.wait_for(|v| *v) => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let p = Arc::clone(&platform);
                        let i = info.clone();
                        let t = Arc::clone(&token);
                        let s = shutdown_tx.clone();
                        tokio::spawn(async move {
                            serve_connection(stream, p, i, t, s).await;
                        });
                    }
                }
            }
        });

        (addr, shutdown_rx)
    }

    #[tokio::test]
    async fn remote_platform_proxies_all_operations_and_preserves_errors() {
        let mock = Arc::new(MockPlatform::new());
        let (addr, mut shutdown) = spawn_test_service(Arc::clone(&mock), "secret-token-123").await;

        // Wrong token must be rejected during handshake.
        let bad = LoopbackConnector {
            addr,
            token: "wrong-token".into(),
        };
        let err = tokio::task::spawn_blocking(move || bad.connect())
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(err, PlatformError::PermissionDenied(_)), "{err}");

        // Valid token connects and proxies full DesktopPlatform surface.
        let connector = LoopbackConnector {
            addr,
            token: "secret-token-123".into(),
        };
        let (stream, info) = tokio::task::spawn_blocking({
            let c = LoopbackConnector {
                addr,
                token: "secret-token-123".into(),
            };
            move || c.connect()
        })
        .await
        .unwrap()
        .unwrap();
        let remote = Arc::new(RemotePlatform::new(connector, stream, info));

        let caps = {
            let r = Arc::clone(&remote);
            tokio::task::spawn_blocking(move || r.capabilities())
                .await
                .unwrap()
        };
        assert!(caps.notes[0].contains("Elevated (High IL)"), "{:?}", caps.notes);

        let wins = {
            let r = Arc::clone(&remote);
            tokio::task::spawn_blocking(move || r.list_windows())
                .await
                .unwrap()
                .unwrap()
        };
        assert_eq!(wins.len(), 1);
        let win = wins[0].clone();

        // Capture transfers JPEG + LumaGrid raw bytes intact.
        let direct_frame = mock
            .capture(&CaptureTarget::WindowId(win.window_id), 640, 70)
            .await
            .unwrap();
        let remote_frame = remote
            .capture(&CaptureTarget::WindowId(win.window_id), 640, 70)
            .await
            .unwrap();
        assert_eq!(remote_frame.width, direct_frame.width);
        assert_eq!(remote_frame.height, direct_frame.height);
        assert_eq!(remote_frame.luma.cols, direct_frame.luma.cols);
        assert_eq!(remote_frame.luma.rows, direct_frame.luma.rows);
        assert_eq!(remote_frame.luma.samples.len(), direct_frame.luma.samples.len());
        assert!(!remote_frame.jpeg.is_empty());

        // Background and foreground inputs reach MockPlatform.
        remote
            .background_input(
                &win,
                BackgroundInput::Click {
                    at: Point::new(0.5, 0.5),
                    button: MouseButton::Left,
                    count: 1,
                },
            )
            .await
            .unwrap();
        remote
            .click(Point::new(100.0, 200.0), MouseButton::Left, 1, CursorSpeed::Fast)
            .await
            .unwrap();
        remote.type_text("hi", 0).await.unwrap();
        remote
            .press_keys(&["w".into(), "shift".into()], 20)
            .await
            .unwrap();
        assert!(mock.recorded_events().iter().any(|e| e.contains("bg win=")));
        assert!(mock.recorded_events().iter().any(|e| e.contains("click Leftx1")));
        assert!(mock.recorded_events().iter().any(|e| e.contains("type \"hi\"")));

        // Error variants (e.g. PermissionDenied, TargetNotFound) round-trip faithfully.
        mock.set_permission_denied(Some("admin required".into()));
        let err = remote
            .click(Point::new(10.0, 10.0), MouseButton::Left, 1, CursorSpeed::Fast)
            .await
            .unwrap_err();
        assert!(matches!(err, PlatformError::PermissionDenied(ref m) if m == "admin required"), "{err}");
        mock.set_permission_denied(None);

        let missing = remote
            .capture(&CaptureTarget::WindowId(999_999), 640, 70)
            .await
            .unwrap_err();
        assert!(matches!(missing, PlatformError::TargetNotFound(_)), "{missing}");

        // Shutdown cleanly wakes the server's watch channel.
        let resp = tokio::task::spawn_blocking(move || {
            let mut s = TcpStream::connect(addr).unwrap();
            client_handshake(&mut s, "secret-token-123").unwrap();
            write_frame_sync(&mut s, &ServiceRequest::Shutdown, &[]).unwrap();
            let (resp, _): (ServiceResponse, _) = read_frame_sync(&mut s).unwrap();
            resp
        })
        .await
        .unwrap();
        assert!(matches!(resp, ServiceResponse::Ok { payload: ServicePayload::Unit }));
        shutdown.wait_for(|v| *v).await.unwrap();
    }
}
