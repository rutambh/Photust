//! Windows Imaging Component (WIC) helpers.
//!
//! Two jobs:
//! 1. HEIF/HEIC/AVIF still images — there is no pure-Rust HEVC intra decoder,
//!    so we hand the file to Windows' own codec stack (same as Explorer).
//! 2. Scaled JPEG decode — the WIC JPEG codec exposes DCT-scaled decoding via
//!    `IWICBitmapSourceTransform`: the decoder produces pixels directly at a
//!    fraction (1/1, 1/2, 1/4, 1/8) of native size, skipping most of the IDCT
//!    work and never allocating a native-resolution buffer. This is the single
//!    biggest speed + peak-memory win for JPEG previews and filmstrip fallback
//!    thumbnails.

use std::path::Path;

use crate::decoder::Pix;

/// JPEG decoded through WIC's scaled-decode path.
pub struct WicScaled {
    /// Native (stored-orientation) dimensions reported by the decoder.
    pub native_w: u32,
    pub native_h: u32,
    /// Dimensions actually produced (a DCT rung at or near the request).
    pub width: u32,
    pub height: u32,
    /// RGB (24-bit codec output, the common case) or RGBA.
    pub pixels: Pix,
}

/// True for HEIF-family still-image extensions decoded via WIC.
pub fn is_heif_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "heic" | "heif" | "heics" | "heifs" | "avif" | "avifs"
            )
        })
        .unwrap_or(false)
}

#[cfg(windows)]
mod imp {
    use super::{Path, Pix, WicScaled};
    use std::cell::RefCell;
    use windows::core::{HSTRING, Interface};
    use windows::Win32::Foundation::GENERIC_READ;
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory2, GUID_WICPixelFormat24bppBGR, GUID_WICPixelFormat24bppRGB,
        GUID_WICPixelFormat32bppBGR, GUID_WICPixelFormat32bppBGRA, GUID_WICPixelFormat32bppPBGRA,
        GUID_WICPixelFormat32bppPRGBA, GUID_WICPixelFormat32bppRGBA, IWICBitmapSourceTransform,
        IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom,
        WICBitmapTransformRotate0, WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };

    thread_local! {
        static FACTORY: RefCell<Option<IWICImagingFactory>> = const { RefCell::new(None) };
    }

    /// Per-thread cached WIC factory (also initializes COM once per thread).
    pub(super) fn factory() -> Result<IWICImagingFactory, String> {
        FACTORY.with(|cell| {
            let mut guard = cell.borrow_mut();
            if let Some(f) = guard.as_ref() {
                return Ok(f.clone());
            }
            unsafe {
                // Ignore RPC_E_CHANGED_MODE etc.: COM may already be initialized
                // in another mode by a host library, which is still usable.
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            let f: IWICImagingFactory =
                unsafe { CoCreateInstance(&CLSID_WICImagingFactory2, None, CLSCTX_INPROC_SERVER) }
                    .map_err(|e| format!("Creating WIC factory failed ({e})"))?;
            *guard = Some(f.clone());
            Ok(f)
        })
    }

    /// HEIF/HEIC/AVIF still image via WIC (full frame, stored orientation).
    pub fn decode_via_wic(path: &Path) -> Result<(u32, u32, Vec<u8>), String> {
        let err = |what: &str, e: windows::core::Error| {
            format!(
                "{what} failed ({e}). For HEIF/HEIC, install Microsoft's free \
                 \"HEIF Image Extensions\" (and \"HEVC Video Extensions\") from the Microsoft Store."
            )
        };
        let factory = super::imp::factory().map_err(|_| {
            "Creating WIC factory failed. For HEIF/HEIC, install Microsoft's free \
             \"HEIF Image Extensions\" (and \"HEVC Video Extensions\") from the Microsoft Store."
                .to_string()
        })?;

        let decoder = unsafe {
            factory.CreateDecoderFromFilename(
                &HSTRING::from(path.as_os_str()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
        }
        .map_err(|e| err("Opening HEIF image", e))?;

        let frame = unsafe { decoder.GetFrame(0) }.map_err(|e| err("Reading HEIF frame", e))?;
        let (mut w, mut h) = (0u32, 0u32);
        unsafe { frame.GetSize(&mut w, &mut h) }.map_err(|e| err("Getting HEIF size", e))?;
        if w == 0 || h == 0 {
            return Err("HEIF image reports zero size".to_string());
        }

        let converter = unsafe { factory.CreateFormatConverter() }
            .map_err(|e| err("Creating WIC converter", e))?;
        unsafe {
            converter.Initialize(
                &frame,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
        }
        .map_err(|e| err("Converting HEIF image to RGBA", e))?;

        let stride = w.checked_mul(4).ok_or("HEIF width overflow")?;
        let mut pixels = vec![0u8; (stride as usize) * h as usize];
        unsafe {
            let _ = converter.CopyPixels(std::ptr::null(), stride, &mut pixels);
        }

        Ok((w, h, pixels))
    }

    fn closest_size(
        t: &IWICBitmapSourceTransform,
        want_w: u32,
        want_h: u32,
    ) -> Option<(u32, u32)> {
        let (mut w, mut h) = (want_w.max(1), want_h.max(1));
        unsafe { t.GetClosestSize(&mut w, &mut h) }.ok()?;
        if w == 0 || h == 0 {
            None
        } else {
            Some((w, h))
        }
    }

    fn copy_pixels_at(
        t: &IWICBitmapSourceTransform,
        w: u32,
        h: u32,
    ) -> Result<Pix, String> {
        // Ask the codec which output format it can actually produce. For a
        // 32bppRGBA request the Windows JPEG codec answers 24bppBGR (its
        // DCT-scaled path produces 3 bytes per pixel, BGR order), so every
        // 24/32-bit BGR/RGB variant has to be converted explicitly. 24-bit
        // output stays RGB (no need to widen to RGBA); 32-bit becomes RGBA.
        let mut fmt = GUID_WICPixelFormat32bppRGBA;
        let _ = unsafe { t.GetClosestPixelFormat(&mut fmt) };
        let is_24 = fmt == GUID_WICPixelFormat24bppBGR || fmt == GUID_WICPixelFormat24bppRGB;
        let is_32 = fmt == GUID_WICPixelFormat32bppRGBA
            || fmt == GUID_WICPixelFormat32bppPRGBA
            || fmt == GUID_WICPixelFormat32bppBGRA
            || fmt == GUID_WICPixelFormat32bppPBGRA
            || fmt == GUID_WICPixelFormat32bppBGR;
        if !is_24 && !is_32 {
            return Err(format!("WIC image codec returned unsupported pixel format {fmt:?}"));
        }
        let bpp: u32 = if is_24 { 3 } else { 4 };
        let stride = w.checked_mul(bpp).ok_or("WIC width overflow")?;
        let mut buf = vec![0u8; (stride as usize) * h as usize];
        unsafe {
            t.CopyPixels(
                std::ptr::null(),
                w,
                h,
                &fmt,
                WICBitmapTransformRotate0,
                stride,
                &mut buf,
            )
        }
        .map_err(|e| format!("WIC scaled CopyPixels failed ({e})"))?;

        let out_px = (w as usize) * (h as usize);
        if is_24 {
            if fmt == GUID_WICPixelFormat24bppBGR {
                let mut out = Vec::with_capacity(out_px * 3);
                for c in buf.chunks_exact(3) {
                    out.extend_from_slice(&[c[2], c[1], c[0]]);
                }
                Ok(Pix::Rgb(out))
            } else {
                // 24bppRGB is already in the order we want.
                buf.truncate(out_px * 3);
                Ok(Pix::Rgb(buf))
            }
        } else {
            let mut out = Vec::with_capacity(out_px * 4);
            if fmt == GUID_WICPixelFormat32bppRGBA || fmt == GUID_WICPixelFormat32bppPRGBA {
                for c in buf.chunks_exact(4) {
                    out.extend_from_slice(&[c[0], c[1], c[2], 255]);
                }
            } else {
                // 32bpp BGR / BGRA / PBGRA: swap red and blue; force opaque.
                for c in buf.chunks_exact(4) {
                    out.extend_from_slice(&[c[2], c[1], c[0], 255]);
                }
            }
            Ok(Pix::Rgba(out))
        }
    }

    /// Decode a JPEG using WIC's DCT-scaled decoder, aiming for `max_dim` on
    /// the long edge. Picks the nearest DCT rung; if the next rung above the
    /// target is far too large (e.g. 4096 px for a 2560 target), accepts the
    /// rung below instead when it is at least 75% of the target — a 2048 px
    /// preview of a 12 MP photo costs ~13 MB instead of ~50 MB and decodes
    /// ~2.5x faster, while still covering 1080p displays 1:1.
    pub fn decode_jpeg_scaled_wic(path: &Path, max_dim: u32) -> Result<WicScaled, String> {
        let factory = factory()?;
        let decoder = unsafe {
            factory.CreateDecoderFromFilename(
                &HSTRING::from(path.as_os_str()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
        }
        .map_err(|e| format!("WIC JPEG open failed ({e})"))?;
        let frame = unsafe { decoder.GetFrame(0) }
            .map_err(|e| format!("WIC JPEG frame failed ({e})"))?;
        let (mut nat_w, mut nat_h) = (0u32, 0u32);
        unsafe { frame.GetSize(&mut nat_w, &mut nat_h) }
            .map_err(|e| format!("WIC JPEG size failed ({e})"))?;
        if nat_w == 0 || nat_h == 0 {
            return Err("WIC JPEG reports zero size".to_string());
        }
        let transform: IWICBitmapSourceTransform =
            frame.cast().map_err(|e| format!("WIC JPEG has no transform ({e})"))?;

        let long = nat_w.max(nat_h);
        let want_long = max_dim.clamp(1, long);
        let scale = want_long as f32 / long as f32;
        let want_w = ((nat_w as f32 * scale).round() as u32).max(1);
        let want_h = ((nat_h as f32 * scale).round() as u32).max(1);

        let Some((w0, h0)) = closest_size(&transform, want_w, want_h) else {
            return Err("WIC JPEG GetClosestSize failed".to_string());
        };
        let mut chosen = (w0, h0);

        if want_long < long && w0.max(h0) as f32 > want_long as f32 * 1.25 {
            // The rung returned is much larger than needed — probe the next
            // lower rung and take it if it still keeps ≥ 75% of the target.
            let half = (want_long / 2).max(1);
            let hs = half as f32 / long as f32;
            let hw = ((nat_w as f32 * hs).round() as u32).max(1);
            let hh = ((nat_h as f32 * hs).round() as u32).max(1);
            if let Some((w1, h1)) = closest_size(&transform, hw, hh) {
                let l1 = w1.max(h1) as f32;
                if l1 >= want_long as f32 * 0.75 && l1 < w0.max(h0) as f32 {
                    chosen = (w1, h1);
                }
            }
        }

        let (w, h) = chosen;
        let pixels = copy_pixels_at(&transform, w, h)?;
        Ok(WicScaled {
            native_w: nat_w,
            native_h: nat_h,
            width: w,
            height: h,
            pixels,
        })
    }
}

#[cfg(windows)]
pub use imp::{decode_jpeg_scaled_wic, decode_via_wic};

#[cfg(not(windows))]
pub fn decode_via_wic(_path: &Path) -> Result<(u32, u32, Vec<u8>), String> {
    Err("HEIF decoding is only supported on Windows".to_string())
}

#[cfg(not(windows))]
pub fn decode_jpeg_scaled_wic(_path: &Path, _max_dim: u32) -> Result<WicScaled, String> {
    Err("WIC decoding is only supported on Windows".to_string())
}

// GUIDs are referenced implicitly through the pixel format statics above.
