//! Native Windows Imaging Component (WIC) JPEG encoder and fast BGRA downscaler.
//!
//! Encodes `DXGI_FORMAT_B8G8R8A8_UNORM` / `GUID_WICPixelFormat32bppBGR` directly from D3D11
//! mapped staging memory with arbitrary `RowPitch` stride — zero intermediate pixel allocation
//! and zero BGRA→RGBA swizzle, using Windows' SIMD-accelerated native `WindowsCodecs.dll`.

use std::cell::RefCell;
use std::mem::ManuallyDrop;

use image::codecs::jpeg::JpegEncoder;
use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR,
    IWICBitmapFrameEncode, IWICImagingFactory, WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::StructuredStorage::{
    CreateStreamOnHGlobal, GetHGlobalFromStream, IPropertyBag2, PROPBAG2,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, STATFLAG_NONAME, STATSTG,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_R4};
use windows::core::PWSTR;
use zeroframe_core::fit_patch_aligned;

use super::wgc::ensure_winrt_mta;
use crate::{PlatformError, Result};

thread_local! {
    static WIC_FACTORY: RefCell<Option<IWICImagingFactory>> = const { RefCell::new(None) };
    static BGR24_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn with_wic_factory<T, F>(f: F) -> Result<T>
where
    F: FnOnce(&IWICImagingFactory) -> Result<T>,
{
    ensure_winrt_mta();
    WIC_FACTORY.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            let factory: IWICImagingFactory =
                unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                    .map_err(|e| {
                        PlatformError::CaptureFailed(format!("WIC factory creation failed: {e}"))
                    })?;
            *slot = Some(factory);
        }
        f(slot.as_ref().expect("WIC factory initialized"))
    })
}

/// Strip the alpha/padding byte from stride-padded top-down BGRA into tightly packed 24bpp BGR
/// (exact channel order expected by Windows WIC's native JPEG encoder, zero R/B swizzle).
fn pack_bgra_to_bgr24(bgra: &[u8], width: u32, height: u32, stride: usize, dst: &mut Vec<u8>) {
    let w = width as usize;
    let h = height as usize;
    let dst_row_bytes = w * 3;
    dst.resize(dst_row_bytes * h, 0);
    for y in 0..h {
        let src_row = &bgra[y * stride..y * stride + w * 4];
        let dst_row = &mut dst[y * dst_row_bytes..(y + 1) * dst_row_bytes];
        for (src_px, dst_px) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(3)) {
            dst_px[0] = src_px[0];
            dst_px[1] = src_px[1];
            dst_px[2] = src_px[2];
        }
    }
}

/// Encode tightly packed top-down 24bpp BGR pixels to JPEG via Windows Imaging Component (WIC).
fn encode_bgr24_wic(bgr24: &[u8], width: u32, height: u32, jpeg_quality: u8) -> Result<Vec<u8>> {
    let dst_stride = (width as usize) * 3;
    let min_bytes = dst_stride.saturating_mul(height as usize);
    if width == 0 || height == 0 || bgr24.len() < min_bytes {
        return Err(PlatformError::CaptureFailed("invalid BGR24 buffer".into()));
    }

    with_wic_factory(|factory| unsafe {
        let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true).map_err(|e| {
            PlatformError::CaptureFailed(format!("CreateStreamOnHGlobal failed: {e}"))
        })?;

        let encoder = factory
            .CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())
            .map_err(|e| PlatformError::CaptureFailed(format!("WIC CreateEncoder failed: {e}")))?;

        encoder
            .Initialize(&stream, WICBitmapEncoderNoCache)
            .map_err(|e| {
                PlatformError::CaptureFailed(format!("WIC encoder Initialize failed: {e}"))
            })?;

        let mut frame: Option<IWICBitmapFrameEncode> = None;
        let mut props: Option<IPropertyBag2> = None;
        encoder
            .CreateNewFrame(&mut frame, &mut props)
            .map_err(|e| PlatformError::CaptureFailed(format!("WIC CreateNewFrame failed: {e}")))?;
        let frame = frame
            .ok_or_else(|| PlatformError::CaptureFailed("WIC CreateNewFrame returned null".into()))?;

        if let Some(ref bag) = props {
            let mut prop_name: Vec<u16> = "ImageQuality\0".encode_utf16().collect();
            let prop_bag = PROPBAG2 {
                pstrName: PWSTR(prop_name.as_mut_ptr()),
                ..Default::default()
            };
            let q = (jpeg_quality.clamp(1, 100) as f32) / 100.0;
            let var = VARIANT {
                Anonymous: VARIANT_0 {
                    Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                        vt: VT_R4,
                        wReserved1: 0,
                        wReserved2: 0,
                        wReserved3: 0,
                        Anonymous: VARIANT_0_0_0 { fltVal: q },
                    }),
                },
            };
            let _ = bag.Write(1, &prop_bag, &var);
        }

        frame
            .Initialize(props.as_ref())
            .map_err(|e| PlatformError::CaptureFailed(format!("WIC frame Initialize failed: {e}")))?;
        frame
            .SetSize(width, height)
            .map_err(|e| PlatformError::CaptureFailed(format!("WIC SetSize failed: {e}")))?;

        let mut fmt = GUID_WICPixelFormat24bppBGR;
        frame
            .SetPixelFormat(&mut fmt)
            .map_err(|e| PlatformError::CaptureFailed(format!("WIC SetPixelFormat failed: {e}")))?;
        if fmt != GUID_WICPixelFormat24bppBGR {
            return Err(PlatformError::CaptureFailed(
                "WIC JPEG encoder rejected 24bppBGR pixel format".into(),
            ));
        }

        frame
            .WritePixels(height, dst_stride as u32, &bgr24[..min_bytes])
            .map_err(|e| PlatformError::CaptureFailed(format!("WIC WritePixels failed: {e}")))?;
        frame
            .Commit()
            .map_err(|e| PlatformError::CaptureFailed(format!("WIC frame Commit failed: {e}")))?;
        encoder
            .Commit()
            .map_err(|e| PlatformError::CaptureFailed(format!("WIC encoder Commit failed: {e}")))?;

        let mut stat = STATSTG::default();
        stream
            .Stat(&mut stat, STATFLAG_NONAME)
            .map_err(|e| PlatformError::CaptureFailed(format!("IStream::Stat failed: {e}")))?;
        let byte_len = stat.cbSize as usize;
        if byte_len == 0 {
            return Err(PlatformError::CaptureFailed(
                "WIC produced empty JPEG stream".into(),
            ));
        }

        let hglobal = GetHGlobalFromStream(&stream).map_err(|e| {
            PlatformError::CaptureFailed(format!("GetHGlobalFromStream failed: {e}"))
        })?;
        let ptr = GlobalLock(hglobal) as *const u8;
        if ptr.is_null() {
            return Err(PlatformError::CaptureFailed("GlobalLock returned null".into()));
        }
        let out = std::slice::from_raw_parts(ptr, byte_len).to_vec();
        let _ = GlobalUnlock(hglobal);
        Ok(out)
    })
}

/// Encode tightly or stride-padded top-down BGRA/BGRX pixels directly to JPEG via WIC.
pub fn encode_bgra_wic(
    bgra: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    jpeg_quality: u8,
) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        return Err(PlatformError::CaptureFailed("empty frame".into()));
    }
    let min_bytes = stride.saturating_mul(height as usize);
    if stride < (width as usize) * 4 || bgra.len() < min_bytes {
        return Err(PlatformError::CaptureFailed(
            "BGRA buffer smaller than stride * height".into(),
        ));
    }
    BGR24_SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        pack_bgra_to_bgr24(bgra, width, height, stride, &mut scratch);
        encode_bgr24_wic(&scratch, width, height, jpeg_quality)
    })
}

/// Fast fixed-point bilinear BGRA→BGRA downscaler used when GPU downscaling is unavailable
/// (e.g. WARP software adapter or GDI fallback). Reuses `dst` capacity across frames.
pub fn downscale_bgra_bilinear(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    dst_w: u32,
    dst_h: u32,
    dst: &mut Vec<u8>,
) {
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let sw = src_w as usize;
    let sh = src_h as usize;
    dst.resize(dw * dh * 4, 0);
    if dw == 0 || dh == 0 || sw == 0 || sh == 0 {
        return;
    }

    // Precompute X lookup table (16.16 fixed point) so the inner loop has zero divisions.
    let x_step: u64 = ((sw as u64) << 16) / (dw as u64);
    let y_step: u64 = ((sh as u64) << 16) / (dh as u64);
    let max_x = sw - 1;
    let max_y = sh - 1;

    let mut x_table: Vec<(usize, usize, u32, u32)> = Vec::with_capacity(dw);
    for dx in 0..dw {
        let sx_fp = (dx as u64) * x_step + (x_step >> 1);
        let sx_fp = sx_fp.saturating_sub(1 << 15);
        let x0 = ((sx_fp >> 16) as usize).min(max_x);
        let x1 = (x0 + 1).min(max_x);
        let fx = ((sx_fp >> 8) & 0xFF) as u32;
        x_table.push((x0 * 4, x1 * 4, 256 - fx, fx));
    }

    for dy in 0..dh {
        let sy_fp = (dy as u64) * y_step + (y_step >> 1);
        let sy_fp = sy_fp.saturating_sub(1 << 15);
        let y0 = ((sy_fp >> 16) as usize).min(max_y);
        let y1 = (y0 + 1).min(max_y);
        let fy = ((sy_fp >> 8) & 0xFF) as u32;
        let inv_fy = 256 - fy;

        let row0 = &src[y0 * src_stride..y0 * src_stride + sw * 4];
        let row1 = &src[y1 * src_stride..y1 * src_stride + sw * 4];
        let dst_row = &mut dst[dy * dw * 4..(dy + 1) * dw * 4];

        for (dx, &(x0_off, x1_off, inv_fx, fx)) in x_table.iter().enumerate() {
            let w00 = inv_fx * inv_fy;
            let w10 = fx * inv_fy;
            let w01 = inv_fx * fy;
            let w11 = fx * fy;

            let d_off = dx * 4;
            let b = (row0[x0_off] as u32 * w00
                + row0[x1_off] as u32 * w10
                + row1[x0_off] as u32 * w01
                + row1[x1_off] as u32 * w11
                + 32768)
                >> 16;
            let g = (row0[x0_off + 1] as u32 * w00
                + row0[x1_off + 1] as u32 * w10
                + row1[x0_off + 1] as u32 * w01
                + row1[x1_off + 1] as u32 * w11
                + 32768)
                >> 16;
            let r = (row0[x0_off + 2] as u32 * w00
                + row0[x1_off + 2] as u32 * w10
                + row1[x0_off + 2] as u32 * w01
                + row1[x1_off + 2] as u32 * w11
                + 32768)
                >> 16;

            dst_row[d_off] = b as u8;
            dst_row[d_off + 1] = g as u8;
            dst_row[d_off + 2] = r as u8;
            dst_row[d_off + 3] = 255;
        }
    }
}

/// Pure-Rust JPEG fallback used only if WIC is unavailable on a stripped Windows environment.
fn encode_bgra_rust_fallback(
    bgra: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    jpeg_quality: u8,
) -> Result<Vec<u8>> {
    let w = width as usize;
    let h = height as usize;
    let mut rgb = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        let row = &bgra[y * stride..y * stride + w * 4];
        for px in row.chunks_exact(4) {
            rgb.push(px[2]);
            rgb.push(px[1]);
            rgb.push(px[0]);
        }
    }
    let mut jpeg = Vec::with_capacity(65536);
    let mut enc = JpegEncoder::new_with_quality(&mut jpeg, jpeg_quality);
    enc.encode(&rgb, width, height, image::ExtendedColorType::Rgb8)
        .map_err(|e| PlatformError::CaptureFailed(e.to_string()))?;
    Ok(jpeg)
}

/// Encode already-sized BGRA pixels directly to JPEG (WIC primary, pure-Rust fallback).
pub fn encode_bgra_direct(
    bgra: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    jpeg_quality: u8,
) -> Result<Vec<u8>> {
    match encode_bgra_wic(bgra, width, height, stride, jpeg_quality) {
        Ok(jpeg) => Ok(jpeg),
        Err(err) => {
            tracing::debug!(error = %err, "WIC JPEG encode failed; falling back to pure-Rust encoder");
            encode_bgra_rust_fallback(bgra, width, height, stride, jpeg_quality)
        }
    }
}

/// Downscale (if needed) to 28 px patch-aligned bounds and encode BGRA to JPEG without allocating
/// any intermediate RGBA/RGB image buffers on the WIC hot path.
pub fn encode_bgra_scaled(
    bgra: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    max_width: u32,
    jpeg_quality: u8,
    scratch: &mut Vec<u8>,
) -> Result<(u32, u32, Vec<u8>)> {
    let (out_w, out_h) = fit_patch_aligned(src_w, src_h, max_width);
    if out_w == src_w && out_h == src_h {
        let jpeg = encode_bgra_direct(bgra, src_w, src_h, src_stride, jpeg_quality)?;
        return Ok((out_w, out_h, jpeg));
    }
    downscale_bgra_bilinear(bgra, src_w, src_h, src_stride, out_w, out_h, scratch);
    let jpeg = encode_bgra_direct(scratch, out_w, out_h, (out_w as usize) * 4, jpeg_quality)?;
    Ok((out_w, out_h, jpeg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wic_encodes_bgra_with_stride_preserving_rgb_channels() {
        let w = 64u32;
        let h = 48u32;
        let stride = (w as usize) * 4 + 32; // padded like D3D11 RowPitch
        let mut bgra = vec![0xAAu8; stride * (h as usize)];
        for y in 0..(h as usize) {
            for x in 0..(w as usize) {
                let off = y * stride + x * 4;
                // Left half: pure red (BGRA = [0, 0, 255, 255])
                // Right half: pure blue (BGRA = [255, 0, 0, 255])
                if x < (w as usize) / 2 {
                    bgra[off] = 0;
                    bgra[off + 1] = 0;
                    bgra[off + 2] = 255;
                    bgra[off + 3] = 255;
                } else {
                    bgra[off] = 255;
                    bgra[off + 1] = 0;
                    bgra[off + 2] = 0;
                    bgra[off + 3] = 255;
                }
            }
        }

        let jpeg = encode_bgra_wic(&bgra, w, h, stride, 90).expect("WIC JPEG encode");
        assert!(jpeg.starts_with(&[0xFF, 0xD8, 0xFF]), "valid JPEG SOI header");

        let decoded = image::load_from_memory(&jpeg).expect("decode WIC JPEG").to_rgb8();
        assert_eq!(decoded.dimensions(), (w, h));

        let left = decoded.get_pixel(8, 24);
        assert!(left[0] > 220 && left[1] < 30 && left[2] < 30, "left pixel should be red, got {:?}", left);
        let right = decoded.get_pixel(w - 8, 24);
        assert!(right[2] > 220 && right[1] < 30 && right[0] < 30, "right pixel should be blue, got {:?}", right);
    }

    #[test]
    fn bilinear_downscale_and_encode_matches_patch_aligned_size() {
        let w = 320u32;
        let h = 180u32;
        let stride = (w as usize) * 4;
        let mut bgra = vec![0u8; stride * (h as usize)];
        for px in bgra.chunks_exact_mut(4) {
            px[0] = 20;
            px[1] = 210;
            px[2] = 40;
            px[3] = 255;
        }
        let mut scratch = Vec::new();
        let (ow, oh, jpeg) = encode_bgra_scaled(&bgra, w, h, stride, 168, 80, &mut scratch)
            .expect("scaled encode");
        assert_eq!((ow, oh), fit_patch_aligned(w, h, 168));
        let decoded = image::load_from_memory(&jpeg).expect("decode").to_rgb8();
        assert_eq!(decoded.dimensions(), (ow, oh));
        let center = decoded.get_pixel(ow / 2, oh / 2);
        assert!(center[1] > 190 && center[0] < 60 && center[2] < 50, "green preserved: {:?}", center);
    }
}
