//! Persistent `Windows.Graphics.Capture` (WGC) + Direct3D 11 staging readback hot stream.
//!
//! Uses documented public WinRT & Direct3D 11 APIs:
//! - `Direct3D11CaptureFramePool::CreateFreeThreaded` (no UI DispatcherQueue required)
//! - GPU-to-GPU copy into a persistent `DEFAULT` texture inside `FrameArrived` so the capture pool
//!   never stalls and idle CPU overhead stays near zero
//! - On-demand `STAGING` texture readback + 256×160 BT.601 luma sampling + single-pass BGRA→RGBA
//!   conversion when `grab_frame()` is called (< 5 ms warm on hardware GPUs)
//! - Supports both window (`CreateForWindow`, capturing DX11/DX12/Vulkan/borderless games without
//!   GDI black frames) and monitor (`CreateForMonitor`) targets, with dynamic resize recreation
//! - Overlay window exclusion via `SetWindowDisplayAffinity(..., WDA_EXCLUDEFROMCAPTURE)`

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::{SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE};
use windows::core::{IInspectable, Interface, Ref, factory};
use zeroframe_core::LumaGrid;

use crate::{PlatformError, Result};

thread_local! {
    static WINRT_THREAD_INIT: Cell<bool> = const { Cell::new(false) };
}

/// Wrapper for agile / MTA COM & WinRT handles (Direct3D11 & free-threaded WGC objects)
/// whose access is serialized or thread-safe across MTA threads.
struct SendCom<T>(T);

impl<T> SendCom<T> {
    fn get(&self) -> &T {
        &self.0
    }
}

// SAFETY: All wrapped COM/WinRT interfaces here are either thread-safe D3D11/WinRT agile objects
// (`ID3D11Device`, `IDirect3DDevice`, `Direct3D11CaptureFramePool` via `CreateFreeThreaded`,
// `GraphicsCaptureItem`, `GraphicsCaptureSession`) or exclusively accessed under a `Mutex`.
unsafe impl<T> Send for SendCom<T> {}

pub fn ensure_winrt_mta() {
    WINRT_THREAD_INIT.with(|init| {
        if !init.get() {
            unsafe {
                // Ignore RPC_E_CHANGED_MODE if caller already initialized COM/WinRT on this thread.
                let _ = RoInitialize(RO_INIT_MULTITHREADED);
            }
            init.set(true);
        }
    });
}

/// Returns `true` if `Windows.Graphics.Capture` is supported by the current Windows session.
pub fn is_wgc_supported() -> bool {
    ensure_winrt_mta();
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

/// Mark an overlay/HUD window with `WDA_EXCLUDEFROMCAPTURE` so it never pollutes WGC or GDI frames.
pub fn exclude_window_from_capture(hwnd: HWND) -> Result<()> {
    unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) }
        .map_err(|e| PlatformError::CaptureFailed(format!("SetWindowDisplayAffinity failed: {e}")))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WgcTargetKey {
    Window(isize),
    Monitor(isize),
}

pub struct WgcRawFrame {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub luma: LumaGrid,
}

struct GpuFrameSlot {
    d3d_context: ID3D11DeviceContext,
    latest_gpu_tex: Option<ID3D11Texture2D>,
    staging_tex: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    seq: u64,
    timestamp_ms: u64,
    pool_size: SizeInt32,
    /// The window outgrew the pool: the newest frame was cut off and thrown away, and the next one
    /// at the full size is awaited.
    outgrown: bool,
}

/// How long a capture waits for the first whole frame after the window grew. It normally arrives
/// with the window's next redraw.
const REGROW_WAIT: Duration = Duration::from_millis(250);

// SAFETY: `GpuFrameSlot` is only ever accessed while holding `SharedCaptureState::gpu` mutex,
// strictly serializing all `ID3D11DeviceContext` and texture operations across MTA threads.
unsafe impl Send for GpuFrameSlot {}

struct SharedCaptureState {
    gpu: Mutex<GpuFrameSlot>,
    ready_cv: Condvar,
    closed: AtomicBool,
}

struct ActiveWgcSession {
    target: WgcTargetKey,
    d3d_device: ID3D11Device,
    _winrt_device: IDirect3DDevice,
    item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    capture_session: GraphicsCaptureSession,
    frame_arrived_token: i64,
    closed_token: i64,
    shared: Arc<SharedCaptureState>,
}

// SAFETY: `ActiveWgcSession` holds agile MTA WinRT/D3D11 objects created with `CreateFreeThreaded`
// and is exclusively owned behind `WgcManager::session` mutex.
unsafe impl Send for ActiveWgcSession {}

impl ActiveWgcSession {
    fn start(target: WgcTargetKey) -> Result<Self> {
        ensure_winrt_mta();
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            return Err(PlatformError::Unsupported(
                "Windows.Graphics.Capture is not supported in this Windows session".into(),
            ));
        }

        let (d3d_device, d3d_context) = create_d3d11_device()?;
        let dxgi_device: IDXGIDevice = d3d_device
            .cast()
            .map_err(|e| PlatformError::CaptureFailed(format!("QI IDXGIDevice failed: {e}")))?;
        let winrt_device_inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
            .map_err(|e| {
                PlatformError::CaptureFailed(format!(
                    "CreateDirect3D11DeviceFromDXGIDevice failed: {e}"
                ))
            })?;
        let winrt_device: IDirect3DDevice = winrt_device_inspectable.cast().map_err(|e| {
            PlatformError::CaptureFailed(format!("cast IDirect3DDevice failed: {e}"))
        })?;

        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(|e| {
            PlatformError::CaptureFailed(format!(
                "IGraphicsCaptureItemInterop factory failed: {e}"
            ))
        })?;
        let item: GraphicsCaptureItem = match target {
            WgcTargetKey::Window(raw_hwnd) => unsafe {
                interop.CreateForWindow(HWND(raw_hwnd as *mut _))
            },
            WgcTargetKey::Monitor(raw_hmon) => unsafe {
                interop.CreateForMonitor(HMONITOR(raw_hmon as *mut _))
            },
        }
        .map_err(|e| PlatformError::CaptureFailed(format!("CreateForWindow/Monitor failed: {e}")))?;

        let initial_size = item
            .Size()
            .map_err(|e| PlatformError::CaptureFailed(format!("GraphicsCaptureItem::Size: {e}")))?;
        if initial_size.Width <= 0 || initial_size.Height <= 0 {
            return Err(PlatformError::CaptureFailed(format!(
                "capture item reported invalid size {}x{}",
                initial_size.Width, initial_size.Height
            )));
        }

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            initial_size,
        )
        .map_err(|e| PlatformError::CaptureFailed(format!("CreateFreeThreaded failed: {e}")))?;

        let shared = Arc::new(SharedCaptureState {
            gpu: Mutex::new(GpuFrameSlot {
                d3d_context,
                latest_gpu_tex: None,
                staging_tex: None,
                width: 0,
                height: 0,
                seq: 0,
                timestamp_ms: 0,
                pool_size: initial_size,
                outgrown: false,
            }),
            ready_cv: Condvar::new(),
            closed: AtomicBool::new(false),
        });

        let cb_shared = Arc::clone(&shared);
        let cb_device = SendCom(d3d_device.clone());
        let cb_winrt = SendCom(winrt_device.clone());
        let frame_handler = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
            move |sender: Ref<Direct3D11CaptureFramePool>, _args: Ref<IInspectable>| {
                let cb_device = cb_device.get();
                let cb_winrt = cb_winrt.get();
                if cb_shared.closed.load(Ordering::Acquire) {
                    return Ok(());
                }
                let Ok(pool) = sender.ok() else {
                    return Ok(());
                };
                // Drain pool to the freshest frame so we never fall behind at high refresh rates.
                let mut latest_frame = None;
                while let Ok(f) = pool.TryGetNextFrame() {
                    if let Some(prev) = latest_frame.replace(f) {
                        let _ = prev.Close();
                    }
                }
                let Some(frame) = latest_frame else {
                    return Ok(());
                };

                let mut need_recreate = None;
                if let Ok(content_size) = frame.ContentSize()
                    && content_size.Width > 0
                    && content_size.Height > 0
                    && let Ok(surface) = frame.Surface()
                    && let Ok(access) = surface.cast::<IDirect3DDxgiInterfaceAccess>()
                    && let Ok(src_tex) = unsafe { access.GetInterface::<ID3D11Texture2D>() }
                {
                    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe { src_tex.GetDesc(&mut src_desc) };
                    let copy_w = (content_size.Width as u32).min(src_desc.Width);
                    let copy_h = (content_size.Height as u32).min(src_desc.Height);
                    // The pool still has the window's former size: this frame lacks the right or
                    // bottom part of the picture.
                    let cut_off = content_size.Width as u32 > src_desc.Width
                        || content_size.Height as u32 > src_desc.Height;

                    if cut_off {
                        if let Ok(mut slot) = cb_shared.gpu.lock() {
                            slot.outgrown = true;
                            slot.pool_size = content_size;
                        }
                        need_recreate = Some(content_size);
                    } else if copy_w > 0 && copy_h > 0 {
                        let now_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as u64;

                        if let Ok(mut slot) = cb_shared.gpu.lock() {
                            let need_alloc = slot.latest_gpu_tex.is_none()
                                || slot.width != copy_w
                                || slot.height != copy_h;
                            if need_alloc {
                                if let Ok(tex) = create_default_texture(&cb_device, copy_w, copy_h)
                                {
                                    slot.latest_gpu_tex = Some(tex);
                                    slot.staging_tex = None;
                                    slot.width = copy_w;
                                    slot.height = copy_h;
                                }
                            }
                            if let Some(ref dst_tex) = slot.latest_gpu_tex {
                                unsafe {
                                    if copy_w == src_desc.Width && copy_h == src_desc.Height {
                                        slot.d3d_context.CopyResource(dst_tex, &src_tex);
                                    } else {
                                        let region = D3D11_BOX {
                                            left: 0,
                                            top: 0,
                                            front: 0,
                                            right: copy_w,
                                            bottom: copy_h,
                                            back: 1,
                                        };
                                        slot.d3d_context.CopySubresourceRegion(
                                            dst_tex,
                                            0,
                                            0,
                                            0,
                                            0,
                                            &src_tex,
                                            0,
                                            Some(&region),
                                        );
                                    }
                                }
                                slot.seq += 1;
                                slot.timestamp_ms = now_ms;
                                slot.outgrown = false;
                            }
                            if content_size.Width != slot.pool_size.Width
                                || content_size.Height != slot.pool_size.Height
                            {
                                slot.pool_size = content_size;
                                need_recreate = Some(content_size);
                            }
                        }
                        cb_shared.ready_cv.notify_all();
                    }
                }

                // Always release the capture frame before potentially recreating the pool.
                let _ = frame.Close();

                if let Some(new_size) = need_recreate {
                    let _ = pool.Recreate(
                        cb_winrt,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        2,
                        new_size,
                    );
                }
                Ok(())
            },
        );

        let frame_arrived_token = frame_pool
            .FrameArrived(&frame_handler)
            .map_err(|e| PlatformError::CaptureFailed(format!("FrameArrived subscribe: {e}")))?;

        let closed_shared = Arc::clone(&shared);
        let closed_handler = TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(
            move |_sender: Ref<GraphicsCaptureItem>, _args: Ref<IInspectable>| {
                closed_shared.closed.store(true, Ordering::Release);
                closed_shared.ready_cv.notify_all();
                Ok(())
            },
        );
        let closed_token = item
            .Closed(&closed_handler)
            .map_err(|e| PlatformError::CaptureFailed(format!("Item.Closed subscribe: {e}")))?;

        let capture_session = frame_pool
            .CreateCaptureSession(&item)
            .map_err(|e| PlatformError::CaptureFailed(format!("CreateCaptureSession: {e}")))?;

        // Window captures leave the cursor out, like macOS: a pointer moving over the game would
        // otherwise read as the game reacting. Whole-display captures keep it so the agent sees it.
        // Also drop the yellow capture border on Win11 / Win10 21H1+.
        let _ = capture_session
            .SetIsCursorCaptureEnabled(matches!(target, WgcTargetKey::Monitor(_)));
        let _ = capture_session.SetIsBorderRequired(false);

        capture_session
            .StartCapture()
            .map_err(|e| PlatformError::CaptureFailed(format!("StartCapture failed: {e}")))?;

        Ok(Self {
            target,
            d3d_device,
            _winrt_device: winrt_device,
            item,
            frame_pool,
            capture_session,
            frame_arrived_token,
            closed_token,
            shared,
        })
    }

    fn is_alive(&self) -> bool {
        !self.shared.closed.load(Ordering::Acquire)
    }

    /// The newest frame is from before the window grew.
    fn is_outgrown(&self) -> bool {
        self.is_alive() && self.shared.gpu.lock().is_ok_and(|s| s.outgrown)
    }

    fn grab_latest(&self, first_frame_timeout: Duration) -> Result<WgcRawFrame> {
        let mut slot = self
            .shared
            .gpu
            .lock()
            .map_err(|_| PlatformError::CaptureFailed("WGC mutex poisoned".into()))?;

        if slot.seq == 0 {
            let (guard, _) = self
                .shared
                .ready_cv
                .wait_timeout_while(slot, first_frame_timeout, |s| {
                    s.seq == 0 && !self.shared.closed.load(Ordering::Acquire)
                })
                .map_err(|_| PlatformError::CaptureFailed("WGC condvar wait failed".into()))?;
            slot = guard;
        }

        if slot.outgrown {
            let (guard, _) = self
                .shared
                .ready_cv
                .wait_timeout_while(slot, REGROW_WAIT, |s| {
                    s.outgrown && !self.shared.closed.load(Ordering::Acquire)
                })
                .map_err(|_| PlatformError::CaptureFailed("WGC condvar wait failed".into()))?;
            slot = guard;
        }

        if self.shared.closed.load(Ordering::Acquire) {
            return Err(PlatformError::CaptureFailed(
                "WGC capture target closed".into(),
            ));
        }

        let Some(latest_gpu) = slot.latest_gpu_tex.clone() else {
            return Err(PlatformError::CaptureFailed(
                "WGC hot stream did not receive a frame before timeout".into(),
            ));
        };

        let w = slot.width;
        let h = slot.height;
        let seq = slot.seq;
        let timestamp_ms = slot.timestamp_ms;

        if slot.staging_tex.is_none() {
            slot.staging_tex = Some(create_staging_texture(&self.d3d_device, w, h)?);
        }
        let staging = slot.staging_tex.as_ref().unwrap();

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            slot.d3d_context.CopyResource(staging, &latest_gpu);
            slot.d3d_context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| PlatformError::CaptureFailed(format!("D3D11 Map failed: {e}")))?;
        }

        let row_pitch = mapped.RowPitch as usize;
        let row_bytes = (w as usize) * 4;
        if mapped.pData.is_null() || row_pitch < row_bytes {
            unsafe { slot.d3d_context.Unmap(staging, 0) };
            return Err(PlatformError::CaptureFailed(
                "invalid D3D11 mapped staging buffer".into(),
            ));
        }

        let total_mapped_bytes = row_pitch * (h as usize);
        let raw_slice =
            unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, total_mapped_bytes) };

        // Compute 256x160 BT.601 luma grid directly from mapped staging memory.
        let luma = LumaGrid::from_bgra(raw_slice, w, h, row_pitch);

        // Single-pass copy + BGRA -> RGBA swizzle from staging RAM into tight pixel buffer.
        let mut rgba = vec![0u8; row_bytes * (h as usize)];
        for y in 0..(h as usize) {
            let src_row = &raw_slice[y * row_pitch..y * row_pitch + row_bytes];
            let dst_row = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
            for (src_px, dst_px) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                dst_px[0] = src_px[2];
                dst_px[1] = src_px[1];
                dst_px[2] = src_px[0];
                dst_px[3] = 255;
            }
        }

        unsafe { slot.d3d_context.Unmap(staging, 0) };

        Ok(WgcRawFrame {
            seq,
            timestamp_ms,
            width: w,
            height: h,
            rgba,
            luma,
        })
    }
}

impl Drop for ActiveWgcSession {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        let _ = self.frame_pool.RemoveFrameArrived(self.frame_arrived_token);
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.capture_session.Close();
        let _ = self.frame_pool.Close();
        self.shared.ready_cv.notify_all();
    }
}

/// Manages a single persistent hot `Windows.Graphics.Capture` stream and transparently switches
/// targets when the caller starts observing a different game window or monitor.
pub struct WgcManager {
    session: Mutex<Option<ActiveWgcSession>>,
}

impl Default for WgcManager {
    fn default() -> Self {
        Self::new()
    }
}

impl WgcManager {
    pub fn new() -> Self {
        Self {
            session: Mutex::new(None),
        }
    }

    pub fn is_hot_active(&self) -> bool {
        self.session
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(ActiveWgcSession::is_alive))
            .unwrap_or(false)
    }

    pub fn grab_frame(
        &self,
        target: WgcTargetKey,
        first_frame_timeout: Duration,
    ) -> Result<WgcRawFrame> {
        let mut guard = self
            .session
            .lock()
            .map_err(|_| PlatformError::CaptureFailed("WgcManager lock poisoned".into()))?;

        let need_restart = match guard.as_ref() {
            Some(active) => active.target != target || !active.is_alive(),
            None => true,
        };

        if need_restart {
            // Drop any previous session first so its WinRT capture border/pool closes cleanly.
            *guard = None;
            let active = ActiveWgcSession::start(target)?;
            *guard = Some(active);
        }

        let mut res = guard
            .as_ref()
            .expect("session initialized")
            .grab_latest(first_frame_timeout);
        // A window that grew and has not redrawn since sends no whole frame by itself. A new
        // session always starts with one.
        if guard.as_ref().is_some_and(ActiveWgcSession::is_outgrown) {
            *guard = None;
            let active = ActiveWgcSession::start(target)?;
            res = active.grab_latest(first_frame_timeout);
            *guard = Some(active);
        }
        if res.is_err() {
            // Clear dead/timed-out session so the next call can recover or fall back.
            *guard = None;
        }
        res
    }
}

fn create_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let hr = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        if hr.is_ok()
            && let (Some(dev), Some(ctx)) = (device, context)
        {
            return Ok((dev, ctx));
        }
    }
    Err(PlatformError::CaptureFailed(
        "D3D11CreateDevice failed for both HARDWARE and WARP drivers".into(),
    ))
}

fn create_default_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: 0,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }
        .map_err(|e| PlatformError::CaptureFailed(format!("CreateTexture2D(DEFAULT): {e}")))?;
    tex.ok_or_else(|| PlatformError::CaptureFailed("CreateTexture2D returned null".into()))
}

fn create_staging_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }
        .map_err(|e| PlatformError::CaptureFailed(format!("CreateTexture2D(STAGING): {e}")))?;
    tex.ok_or_else(|| PlatformError::CaptureFailed("CreateTexture2D(STAGING) returned null".into()))
}
