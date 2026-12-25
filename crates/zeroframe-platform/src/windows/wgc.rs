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
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::{SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE};
use windows::core::{BOOL, IInspectable, Interface, Ref, factory};
use zeroframe_core::{LumaGrid, fit_patch_aligned};

use super::wic;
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

static MTA_KEEPALIVE: Once = Once::new();

pub fn ensure_winrt_mta() {
    // Pin the process-wide COM/WinRT MTA so short-lived worker/test threads exiting never tear
    // down the MTA and invalidate windows-rs's cached WinRT activation factories.
    MTA_KEEPALIVE.call_once(|| unsafe {
        let _ = CoIncrementMTAUsage();
    });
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

pub struct WgcEncodedFrame {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub src_w: u32,
    pub src_h: u32,
    pub out_w: u32,
    pub out_h: u32,
    pub jpeg: Vec<u8>,
    pub luma: LumaGrid,
}

/// Hardware GPU downscaler (`ID3D11VideoProcessor`) so 4K/1440p/1080p textures shrink to target
/// vision patch bounds right on the GPU before PCIe staging readback (up to 9× less memory traffic).
struct GpuScaler {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
    scaled_tex: ID3D11Texture2D,
    out_view: ID3D11VideoProcessorOutputView,
    cached_in: Option<(usize, ID3D11VideoProcessorInputView)>,
}

impl GpuScaler {
    fn try_new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        in_w: u32,
        in_h: u32,
        out_w: u32,
        out_h: u32,
    ) -> Option<Self> {
        let video_device: ID3D11VideoDevice = device.cast().ok()?;
        let video_context: ID3D11VideoContext = context.cast().ok()?;

        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: in_w,
            InputHeight: in_h,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: out_w,
            OutputHeight: out_h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&desc) }.ok()?;
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }.ok()?;

        let scaled_tex = create_render_target_texture(device, out_w, out_h).ok()?;
        let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut out_view: Option<ID3D11VideoProcessorOutputView> = None;
        unsafe {
            video_device.CreateVideoProcessorOutputView(
                &scaled_tex,
                &enumerator,
                &out_desc,
                Some(&mut out_view),
            )
        }
        .ok()?;
        let out_view = out_view?;

        let src_rect = RECT {
            left: 0,
            top: 0,
            right: in_w as i32,
            bottom: in_h as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: out_w as i32,
            bottom: out_h as i32,
        };
        // Full-range RGB 0..255 (`RGB_Range = 0`, `Nominal_Range = 2 << 4`) so GPU scaling never
        // compresses desktop blacks/whites into studio TV range (16..235).
        let full_rgb = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 2 << 4 };
        unsafe {
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &full_rgb);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &full_rgb);
            if let Ok(vc1) = video_context.cast::<ID3D11VideoContext1>() {
                vc1.VideoProcessorSetStreamColorSpace1(
                    &processor,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                vc1.VideoProcessorSetOutputColorSpace1(
                    &processor,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
            }
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));
        }

        Some(Self {
            video_device,
            video_context,
            enumerator,
            processor,
            in_w,
            in_h,
            out_w,
            out_h,
            scaled_tex,
            out_view,
            cached_in: None,
        })
    }

    fn matches(&self, in_w: u32, in_h: u32, out_w: u32, out_h: u32) -> bool {
        self.in_w == in_w && self.in_h == in_h && self.out_w == out_w && self.out_h == out_h
    }

    fn scale(&mut self, src_tex: &ID3D11Texture2D) -> Result<&ID3D11Texture2D> {
        let src_ptr = src_tex.as_raw() as usize;
        let need_new_view = self
            .cached_in
            .as_ref()
            .is_none_or(|(ptr, _)| *ptr != src_ptr);
        if need_new_view {
            let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
            unsafe {
                self.video_device.CreateVideoProcessorInputView(
                    src_tex,
                    &self.enumerator,
                    &in_desc,
                    Some(&mut in_view),
                )
            }
            .map_err(|e| {
                PlatformError::CaptureFailed(format!("CreateVideoProcessorInputView failed: {e}"))
            })?;
            let in_view = in_view.ok_or_else(|| {
                PlatformError::CaptureFailed("CreateVideoProcessorInputView returned null".into())
            })?;
            self.cached_in = Some((src_ptr, in_view));
        }

        let in_view = self.cached_in.as_ref().expect("input view cached").1.clone();
        let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: BOOL(1),
            pInputSurface: ManuallyDrop::new(Some(in_view)),
            ..Default::default()
        }];
        let blt_res = unsafe {
            self.video_context
                .VideoProcessorBlt(&self.processor, &self.out_view, 0, &streams)
        };
        // Release the ManuallyDrop COM reference we passed into D3D11_VIDEO_PROCESSOR_STREAM.
        unsafe { ManuallyDrop::drop(&mut streams[0].pInputSurface) };
        blt_res.map_err(|e| PlatformError::CaptureFailed(format!("VideoProcessorBlt failed: {e}")))?;
        Ok(&self.scaled_tex)
    }
}

struct UnmapGuard<'a> {
    ctx: &'a ID3D11DeviceContext,
    tex: &'a ID3D11Texture2D,
}

impl Drop for UnmapGuard<'_> {
    fn drop(&mut self) {
        unsafe { self.ctx.Unmap(self.tex, 0) };
    }
}

struct GpuFrameSlot {
    d3d_context: ID3D11DeviceContext,
    latest_gpu_tex: Option<ID3D11Texture2D>,
    staging_tex: Option<ID3D11Texture2D>,
    staging_w: u32,
    staging_h: u32,
    gpu_scaler: Option<GpuScaler>,
    gpu_scaler_unsupported: bool,
    scratch_bgra: Vec<u8>,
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
                staging_w: 0,
                staging_h: 0,
                gpu_scaler: None,
                gpu_scaler_unsupported: false,
                scratch_bgra: Vec::new(),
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
                                    slot.staging_w = 0;
                                    slot.staging_h = 0;
                                    slot.gpu_scaler = None;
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

    fn grab_latest(
        &self,
        max_width: u32,
        jpeg_quality: u8,
        first_frame_timeout: Duration,
    ) -> Result<WgcEncodedFrame> {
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

        let src_w = slot.width;
        let src_h = slot.height;
        let seq = slot.seq;
        let timestamp_ms = slot.timestamp_ms;
        let (out_w, out_h) = fit_patch_aligned(src_w, src_h, max_width);

        // Downscale right on the GPU via D3D11 VideoProcessor whenever shrinking so PCIe staging
        // readback only transfers the target dimensions (e.g. 1280×720 = 3.6 MB instead of 4K 33 MB).
        let (read_tex, read_w, read_h) = if (out_w < src_w || out_h < src_h)
            && !slot.gpu_scaler_unsupported
        {
            let need_new_scaler = slot
                .gpu_scaler
                .as_ref()
                .is_none_or(|s| !s.matches(src_w, src_h, out_w, out_h));
            if need_new_scaler {
                match GpuScaler::try_new(
                    &self.d3d_device,
                    &slot.d3d_context,
                    src_w,
                    src_h,
                    out_w,
                    out_h,
                ) {
                    Some(scaler) => slot.gpu_scaler = Some(scaler),
                    None => {
                        slot.gpu_scaler = None;
                        slot.gpu_scaler_unsupported = true;
                        tracing::debug!(
                            "D3D11 VideoProcessor unavailable; falling back to CPU bilinear downscale"
                        );
                    }
                }
            }
            if let Some(ref mut scaler) = slot.gpu_scaler {
                match scaler.scale(&latest_gpu) {
                    Ok(scaled) => (scaled.clone(), out_w, out_h),
                    Err(err) => {
                        tracing::debug!(error = %err, "VideoProcessorBlt failed; falling back to CPU downscale");
                        slot.gpu_scaler = None;
                        slot.gpu_scaler_unsupported = true;
                        (latest_gpu, src_w, src_h)
                    }
                }
            } else {
                (latest_gpu, src_w, src_h)
            }
        } else {
            (latest_gpu, src_w, src_h)
        };

        if slot.staging_tex.is_none() || slot.staging_w != read_w || slot.staging_h != read_h {
            slot.staging_tex = Some(create_staging_texture(&self.d3d_device, read_w, read_h)?);
            slot.staging_w = read_w;
            slot.staging_h = read_h;
        }
        let staging = slot.staging_tex.as_ref().expect("staging texture initialized").clone();
        let d3d_ctx = slot.d3d_context.clone();

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            d3d_ctx.CopyResource(&staging, &read_tex);
            d3d_ctx
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| PlatformError::CaptureFailed(format!("D3D11 Map failed: {e}")))?;
        }
        let _unmap = UnmapGuard {
            ctx: &d3d_ctx,
            tex: &staging,
        };

        let row_pitch = mapped.RowPitch as usize;
        let row_bytes = (read_w as usize) * 4;
        if mapped.pData.is_null() || row_pitch < row_bytes {
            return Err(PlatformError::CaptureFailed(
                "invalid D3D11 mapped staging buffer".into(),
            ));
        }

        let total_mapped_bytes = row_pitch * (read_h as usize);
        let raw_slice =
            unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, total_mapped_bytes) };

        // Compute 256×160 BT.601 luma grid directly from mapped staging memory.
        let luma = LumaGrid::from_bgra(raw_slice, read_w, read_h, row_pitch);

        // Encode JPEG directly from mapped BGRA staging memory via native WIC (zero BGRA→RGBA copy).
        let (final_w, final_h, jpeg) = if read_w == out_w && read_h == out_h {
            let bytes = wic::encode_bgra_direct(raw_slice, read_w, read_h, row_pitch, jpeg_quality)?;
            (out_w, out_h, bytes)
        } else {
            wic::encode_bgra_scaled(
                raw_slice,
                read_w,
                read_h,
                row_pitch,
                max_width,
                jpeg_quality,
                &mut slot.scratch_bgra,
            )?
        };

        Ok(WgcEncodedFrame {
            seq,
            timestamp_ms,
            src_w,
            src_h,
            out_w: final_w,
            out_h: final_h,
            jpeg,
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
        max_width: u32,
        jpeg_quality: u8,
        first_frame_timeout: Duration,
    ) -> Result<WgcEncodedFrame> {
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
            .grab_latest(max_width, jpeg_quality, first_frame_timeout);
        // A window that grew and has not redrawn since sends no whole frame by itself. A new
        // session always starts with one.
        if guard.as_ref().is_some_and(ActiveWgcSession::is_outgrown) {
            *guard = None;
            let active = ActiveWgcSession::start(target)?;
            res = active.grab_latest(max_width, jpeg_quality, first_frame_timeout);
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
    let attempts = [
        (
            D3D_DRIVER_TYPE_HARDWARE,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        ),
        (D3D_DRIVER_TYPE_HARDWARE, D3D11_CREATE_DEVICE_BGRA_SUPPORT),
        (D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_BGRA_SUPPORT),
    ];
    for (driver, flags) in attempts {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let hr = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                flags,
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

fn create_render_target_texture(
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
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }.map_err(|e| {
        PlatformError::CaptureFailed(format!("CreateTexture2D(RENDER_TARGET): {e}"))
    })?;
    tex.ok_or_else(|| PlatformError::CaptureFailed("CreateTexture2D returned null".into()))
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
