use std::fs::File;
use std::io::{BufReader, Cursor, Read};
use std::path::Path;
use std::sync::Arc;

use egui::{Color32, ColorImage};
use fast_image_resize::images::Image as FirImage;
use fast_image_resize::{FilterType, PixelType, ResizeOptions, Resizer};
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::scanner::{is_jpeg_extension, is_raw_extension};
use crate::wic::{decode_jpeg_scaled_wic, decode_via_wic, is_heif_extension};

/// Decoded image ready for a zero-copy GPU texture upload.
///
/// `image` is kept behind an `Arc` so the UI can hand it straight to
/// `TextureHandle::set` / `Context::load_texture` without cloning the pixel
/// buffer (egui's `ImageData::Color` is itself an `Arc<ColorImage>`). Pixels
/// are converted from RGBA bytes on the decoder thread, off the UI thread.
pub struct DecodedImage {
    /// Displayed original dimensions (EXIF orientation applied to the numbers).
    pub orig_width: u32,
    pub orig_height: u32,
    /// Quarter-turns clockwise still to apply at draw time (EXIF 3/6/8).
    pub gpu_rot: u8,
    /// Pixels already in `egui`'s native layout (`size` holds the stored size).
    pub image: Arc<ColorImage>,
}

/// Pixel storage for an intermediate decoded frame.
///
/// Opaque sources stay 3 bytes per pixel (RGB) all the way through orientation
/// and SIMD resizing, and are only widened when written into the final
/// `Color32` (or RGBA thumbnail) buffer. That removes a full-resolution RGBA
/// buffer (~25% of the peak) from every non-WIC path.
pub enum Pix {
    Rgb(Vec<u8>),
    Rgba(Vec<u8>),
}

impl Pix {
    fn bpp(&self) -> usize {
        match self {
            Pix::Rgb(_) => 3,
            Pix::Rgba(_) => 4,
        }
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Pix::Rgb(v) | Pix::Rgba(v) => v,
        }
    }

    fn is_empty(&self) -> bool {
        self.bytes().is_empty()
    }

    fn into_bytes(self) -> Vec<u8> {
        match self {
            Pix::Rgb(v) | Pix::Rgba(v) => v,
        }
    }

    /// Widen to opaque RGBA (alpha = 255) for the thumbnail cache / egui.
    fn into_rgba(self) -> Vec<u8> {
        match self {
            Pix::Rgba(v) => v,
            Pix::Rgb(v) => {
                let mut out = Vec::with_capacity(v.len() / 3 * 4);
                for c in v.chunks_exact(3) {
                    out.extend_from_slice(&[c[0], c[1], c[2], 255]);
                }
                out
            }
        }
    }
}

/// Result of the decode pipeline (shared by full previews and thumbnails).
struct RawDecoded {
    orig_width: u32,
    orig_height: u32,
    width: u32,
    height: u32,
    gpu_rot: u8,
    pixels: Pix,
}

/// Read EXIF orientation tag (1..=8) from the file header. Only the first
/// 256 KB are read — EXIF lives in APP1 segments near the start, so the full
/// file (up to tens of MB) no longer needs to be in memory just for this.
fn read_exif_orientation_header(bytes: &[u8]) -> u32 {
    let mut cursor = Cursor::new(bytes);
    let reader = exif::Reader::new();
    let Ok(exif_data) = reader.read_from_container(&mut cursor) else {
        return 1;
    };
    exif_data
        .get_field(exif::Tag::Orientation, exif::In::PRIMARY)
        .and_then(|f| f.value.get_uint(0))
        .unwrap_or(1)
}

fn read_exif_orientation_file(path: &Path) -> u32 {
    let Ok(file) = File::open(path) else {
        return 1;
    };
    let mut header = Vec::with_capacity(262_144);
    if file.take(262_144).read_to_end(&mut header).is_err() {
        return 1;
    }
    read_exif_orientation_header(&header)
}

/// Fast SIMD JPEG decode using zune-jpeg (used for embedded RAW previews,
/// EXIF thumbnails and as a fallback when the WIC path declines a file).
/// Outputs RGB (JPEG never has alpha).
fn decode_jpeg_fast(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(bytes, options);
    let pixels = decoder.decode().map_err(|e| format!("zune-jpeg: {:?}", e))?;
    let info = decoder.info().ok_or_else(|| "Missing JPEG info".to_string())?;
    Ok((info.width as u32, info.height as u32, pixels))
}

/// Extract an embedded EXIF JPEG thumbnail from the first bytes of a JPEG/RAW file.
/// For 50 MB+ 8K camera photos, this decodes a crisp filmstrip preview in < 0.5 ms
/// instead of reading and decoding the entire file!
fn extract_exif_thumb_from_header(header: &[u8]) -> Option<&[u8]> {
    if header.len() < 32 {
        return None;
    }
    // Skip outer SOI (0..2) so we find the embedded EXIF thumbnail SOI
    let mut i = 2;
    let len = header.len();
    while i + 3 < len {
        if header[i] == 0xFF && header[i + 1] == 0xD8 && header[i + 2] == 0xFF {
            let start = i;
            let mut j = i + 3;
            while j + 1 < len {
                if header[j] == 0xFF && header[j + 1] == 0xD9 {
                    let end = j + 2;
                    let size = end - start;
                    if size >= 2_048 {
                        return Some(&header[start..end]);
                    }
                    i = end;
                    break;
                }
                j += 1;
            }
            if j + 1 >= len {
                break;
            }
        } else {
            i += 1;
        }
    }
    None
}

/// Extract the largest embedded JPEG preview from a RAW photo (CR2/NEF/ARW/DNG/RAF/etc.).
fn extract_largest_embedded_jpeg(bytes: &[u8]) -> Option<&[u8]> {
    let mut best: Option<&[u8]> = None;
    let mut i = 0;
    let len = bytes.len();
    if len < 4 {
        return None;
    }

    while i + 3 < len {
        if bytes[i] == 0xFF && bytes[i + 1] == 0xD8 && bytes[i + 2] == 0xFF {
            let start = i;
            let mut j = i + 3;
            while j + 1 < len {
                if bytes[j] == 0xFF && bytes[j + 1] == 0xD9 {
                    let end = j + 2;
                    let size = end - start;
                    if size >= 16_384 && best.map(|b| size > b.len()).unwrap_or(true) {
                        best = Some(&bytes[start..end]);
                    }
                    i = end;
                    break;
                }
                j += 1;
            }
            if j + 1 >= len {
                break;
            }
        } else {
            i += 1;
        }
    }

    best
}

/// Apply EXIF orientation transform on an RGB or RGBA buffer (mirrored cases
/// 2/4/5/7 and the baked-rotation helper; pure rotations stay on the GPU).
fn apply_orientation(w: u32, h: u32, pixels: Pix, orientation: u32) -> (u32, u32, Pix) {
    let bpp = pixels.bpp();
    let is_rgb = matches!(pixels, Pix::Rgb(_));
    let uw = w as usize;
    let uh = h as usize;
    let src = pixels.bytes();
    let mut out = vec![0u8; src.len()];
    let mut swap = false;

    let copy = |src_idx: usize, dst_idx: usize, out: &mut [u8]| {
        let s = src_idx * bpp;
        let d = dst_idx * bpp;
        out[d..d + bpp].copy_from_slice(&src[s..s + bpp]);
    };

    match orientation {
        2 => {
            // Mirror horizontally.
            for y in 0..uh {
                for x in 0..uw {
                    copy(y * uw + x, y * uw + (uw - 1 - x), &mut out);
                }
            }
        }
        3 => {
            for y in 0..uh {
                for x in 0..uw {
                    copy(y * uw + x, (uh - 1 - y) * uw + (uw - 1 - x), &mut out);
                }
            }
        }
        4 => {
            // Mirror vertically.
            for y in 0..uh {
                for x in 0..uw {
                    copy(y * uw + x, (uh - 1 - y) * uw + x, &mut out);
                }
            }
        }
        5 => {
            // Transpose (mirror + rotate 270°): dims swap.
            for x in 0..uh {
                for y in 0..uw {
                    copy(x * uw + y, y * uh + x, &mut out);
                }
            }
            swap = true;
        }
        6 => {
            for y in 0..uh {
                for x in 0..uw {
                    copy(y * uw + x, x * uh + (uh - 1 - y), &mut out);
                }
            }
            swap = true;
        }
        7 => {
            // Transverse (mirror + rotate 90°): dims swap.
            for x in 0..uh {
                for y in 0..uw {
                    copy((uh - 1 - x) * uw + (uw - 1 - y), y * uh + x, &mut out);
                }
            }
            swap = true;
        }
        8 => {
            for y in 0..uh {
                for x in 0..uw {
                    copy(y * uw + x, (uw - 1 - x) * uh + y, &mut out);
                }
            }
            swap = true;
        }
        _ => return (w, h, pixels),
    }

    let out_pix = if is_rgb { Pix::Rgb(out) } else { Pix::Rgba(out) };
    if swap {
        (h, w, out_pix)
    } else {
        (w, h, out_pix)
    }
}

/// SIMD-accelerated downscale for RGB or RGBA buffers using `fast_image_resize`.
/// A buffer already within `max_dim` is returned untouched (no copy).
fn resize_pix_fast(
    src_w: u32,
    src_h: u32,
    pixels: Pix,
    max_dim: u32,
    filter: FilterType,
) -> (u32, u32, Pix) {
    if src_w <= max_dim && src_h <= max_dim {
        return (src_w, src_h, pixels);
    }

    let is_rgb = matches!(pixels, Pix::Rgb(_));
    let pixel_type = if is_rgb { PixelType::U8x3 } else { PixelType::U8x4 };
    let empty = || {
        if is_rgb {
            Pix::Rgb(Vec::new())
        } else {
            Pix::Rgba(Vec::new())
        }
    };

    let scale = (max_dim as f32 / src_w as f32).min(max_dim as f32 / src_h as f32);
    let dst_w = ((src_w as f32 * scale).round() as u32).max(1);
    let dst_h = ((src_h as f32 * scale).round() as u32).max(1);

    let Ok(src_img) = FirImage::from_vec_u8(src_w, src_h, pixels.into_bytes(), pixel_type) else {
        return (src_w, src_h, empty());
    };
    let mut dst_img = FirImage::new(dst_w, dst_h, pixel_type);
    let mut resizer = Resizer::new();
    let opts = ResizeOptions::new().resize_alg(fast_image_resize::ResizeAlg::Convolution(filter));

    if resizer.resize(&src_img, &mut dst_img, &opts).is_ok() {
        let out = dst_img.into_vec();
        let pix = if is_rgb { Pix::Rgb(out) } else { Pix::Rgba(out) };
        (dst_w, dst_h, pix)
    } else {
        let out = src_img.into_vec();
        (src_w, src_h, if is_rgb { Pix::Rgb(out) } else { Pix::Rgba(out) })
    }
}

/// SIMD-accelerated RGBA downscale using `fast_image_resize`.
#[allow(dead_code)]
pub fn resize_rgba_fast(
    src_w: u32,
    src_h: u32,
    src_pixels: Vec<u8>,
    max_dim: u32,
    filter: FilterType,
) -> (u32, u32, Vec<u8>) {
    let (w, h, pix) = resize_pix_fast(src_w, src_h, Pix::Rgba(src_pixels), max_dim, filter);
    (w, h, pix.into_bytes())
}

/// Map a decoded buffer to its displayed geometry:
/// - pure rotations (3/6/8) become `gpu_rot` (zero-copy draw-time rotation)
/// - mirrors (2/4/5/7, rare) are baked into the (already small) buffer
/// - `orig_*` keeps the native displayed size, used for caption / 1:1 zoom
///   even when the decoded buffer is a scaled rung (e.g. 2048 from a 4096 photo).
fn orient_decoded(
    width: u32,
    height: u32,
    pixels: Pix,
    native_w: u32,
    native_h: u32,
    orientation: u32,
) -> RawDecoded {
    let swaps = matches!(orientation, 5..=8);
    let (orig_width, orig_height) = if swaps {
        (native_h, native_w)
    } else {
        (native_w, native_h)
    };

    let (gpu_rot, width, height, pixels) = match orientation {
        3 => (2, width, height, pixels),
        6 => (1, width, height, pixels),
        8 => (3, width, height, pixels),
        2 | 4 | 5 | 7 => {
            let (ow, oh, px) = apply_orientation(width, height, pixels, orientation);
            (0, ow, oh, px)
        }
        _ => (0, width, height, pixels),
    };

    RawDecoded {
        orig_width,
        orig_height,
        width,
        height,
        gpu_rot,
        pixels,
    }
}

fn bake_gpu_rotation(w: u32, h: u32, pixels: Pix, gpu_rot: u8) -> (u32, u32, Pix) {
    if gpu_rot == 0 {
        return (w, h, pixels);
    }
    let orientation = match gpu_rot {
        1 => 6,
        2 => 3,
        _ => 8,
    };
    apply_orientation(w, h, pixels, orientation)
}

/// Decode any supported still image to RGB/RGBA bytes bounded to `max_dim` on
/// its longest edge (the shared pipeline behind previews and thumbnail
/// fallbacks). `max_dim == u32::MAX` means "native resolution, no downscale".
fn decode_pix(path: &Path, max_dim: u32) -> Result<RawDecoded, String> {
    // HEIF/HEIC/AVIF: Windows WIC codec (full frame; orientation not applied).
    if is_heif_extension(path) {
        let (w, h, px) = decode_via_wic(path)?;
        let (fw, fh, pix) =
            resize_pix_fast(w, h, Pix::Rgba(px), max_dim, FilterType::Bilinear);
        return Ok(orient_decoded(fw, fh, pix, w, h, 1));
    }

    // JPEG: WIC DCT-scaled decode — produces only the needed rung's pixels
    // (never a native-resolution buffer) and is ~2.4x faster for previews and
    // ~2.6x faster for thumbnail fallbacks, with a fraction of the peak RAM.
    if is_jpeg_extension(path) {
        if let Ok(s) = decode_jpeg_scaled_wic(path, max_dim) {
            // The codec returns the smallest DCT rung at or above the request.
            // Only resample when that rung is more than 25% over target (e.g.
            // 4096 for a 2560 request → 2048 is chosen inside WIC already, or
            // a 4096 rung on a 4K display is kept as-is: native sharpness, no
            // extra full-size resize pass).
            let long = s.width.max(s.height);
            let (fw, fh, pix) = if long > max_dim.saturating_mul(5) / 4 {
                resize_pix_fast(s.width, s.height, s.pixels, max_dim, FilterType::Bilinear)
            } else {
                (s.width, s.height, s.pixels)
            };
            let orientation = read_exif_orientation_file(path);
            return Ok(orient_decoded(
                fw,
                fh,
                pix,
                s.native_w,
                s.native_h,
                orientation,
            ));
        }
        // Fall through to the generic path below if WIC declined the file.
    }

    // RAW: whole-file scan for the largest embedded JPEG preview (much faster
    // and smaller than decoding raw sensor data, which we don't support).
    if is_raw_extension(path) {
        let bytes = std::fs::read(path).map_err(|e| format!("Read failed: {}", e))?;
        let orientation = read_exif_orientation_header(&bytes);
        let (w, h, pix) = if let Some(jpeg) = extract_largest_embedded_jpeg(&bytes) {
            decode_jpeg_fast(jpeg)
                .map(|(w, h, px)| (w, h, Pix::Rgb(px)))
                .or_else(|_| decode_with_image_crate(jpeg))?
        } else {
            decode_with_image_crate(&bytes)?
        };
        drop(bytes);
        let (fw, fh, pix) = resize_pix_fast(w, h, pix, max_dim, FilterType::Bilinear);
        return Ok(orient_decoded(fw, fh, pix, w, h, orientation));
    }

    // Everything else (PNG, WebP, BMP, GIF, TIFF, …) and the JPEG fallback:
    // stream from the file through the `image` crate (no whole-file byte Vec).
    let orientation = read_exif_orientation_file(path);
    if let Ok((w, h, pix)) = decode_with_image_crate_path(path) {
        let (fw, fh, pix) = resize_pix_fast(w, h, pix, max_dim, FilterType::Bilinear);
        return Ok(orient_decoded(fw, fh, pix, w, h, orientation));
    }

    // Last resort: whole-file read (rare/unsupported container with an
    // embedded JPEG preview).
    let bytes = std::fs::read(path).map_err(|e| format!("Read failed: {}", e))?;
    let orientation = read_exif_orientation_header(&bytes);
    let (w, h, pix) = if is_jpeg_extension(path) {
        decode_jpeg_fast(&bytes)
            .map(|(w, h, px)| (w, h, Pix::Rgb(px)))
            .or_else(|_| decode_with_image_crate(&bytes))?
    } else {
        decode_with_image_crate(&bytes).or_else(|_| {
            extract_largest_embedded_jpeg(&bytes)
                .ok_or_else(|| "Unsupported image format (no embedded preview found)".to_string())
                .and_then(|jpeg| {
                    decode_jpeg_fast(jpeg).map(|(w, h, px)| (w, h, Pix::Rgb(px)))
                })
        })?
    };
    drop(bytes);
    let (fw, fh, pix) = resize_pix_fast(w, h, pix, max_dim, FilterType::Bilinear);
    Ok(orient_decoded(fw, fh, pix, w, h, orientation))
}

/// Ultra-fast thumbnail decoder for the bottom filmstrip panel.
/// Reads ONLY the first 256 KB for JPEG/RAW to extract the embedded EXIF
/// thumbnail (0.5 ms per 50 MB photo!). When no embedded preview exists it
/// falls back to `decode_pix`, which for JPEG uses the WIC scaled-decode path
/// (yielding a small DCT rung instead of the full frame).
/// Returns opaque RGBA bytes.
pub fn decode_thumbnail_fast(path: &Path, max_dim: u32) -> Option<(u32, u32, Vec<u8>)> {
    if is_jpeg_extension(path) || is_raw_extension(path) {
        if let Ok(file) = File::open(path) {
            // 256 KB header catches phone EXIF thumbs; read_to_end loops
            // internally — a single read() may legally return short.
            let mut header = Vec::with_capacity(262_144);
            file.take(262_144).read_to_end(&mut header).ok()?;
            let orientation = read_exif_orientation_header(&header);
            if let Some(thumb_jpeg) = extract_exif_thumb_from_header(&header) {
                if let Ok((w, h, px)) = decode_jpeg_fast(thumb_jpeg) {
                    drop(header);
                    let (ow, oh, pix) = apply_orientation(w, h, Pix::Rgb(px), orientation);
                    let (fw, fh, pix) =
                        resize_pix_fast(ow, oh, pix, max_dim, FilterType::Bilinear);
                    let out = pix.into_rgba();
                    if !out.is_empty() {
                        return Some((fw, fh, out));
                    }
                }
            }
        }
    }

    let raw = decode_pix(path, max_dim).ok()?;
    if raw.pixels.is_empty() {
        return None;
    }
    // Filmstrip thumbnails are drawn upright, so bake any pending GPU rotation.
    let (w, h, pix) = bake_gpu_rotation(raw.width, raw.height, raw.pixels, raw.gpu_rot);
    Some((w, h, pix.into_rgba()))
}

/// Convert the intermediate pixels into the final `ColorImage` — the only
/// place RGBA/RGB bytes become `Color32` (single pass, no extra RGBA copy).
fn finalize_decoded(raw: RawDecoded) -> DecodedImage {
    let pixels: Vec<Color32> = match raw.pixels {
        Pix::Rgb(bytes) => bytes
            .chunks_exact(3)
            .map(|c| Color32::from_rgb(c[0], c[1], c[2]))
            .collect(),
        Pix::Rgba(bytes) => bytes
            .chunks_exact(4)
            .map(|c| Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3]))
            .collect(),
    };
    DecodedImage {
        orig_width: raw.orig_width,
        orig_height: raw.orig_height,
        gpu_rot: raw.gpu_rot,
        image: Arc::new(ColorImage {
            size: [raw.width as usize, raw.height as usize],
            pixels,
        }),
    }
}

/// Decode an image file to a ready-to-upload `DecodedImage`, bounded to
/// `max_dim` on the longest edge (`u32::MAX` = native resolution). Compressed
/// bytes are never held in memory for JPEG (WIC path) or common formats
/// (streamed `image` path).
pub fn decode_image_file(path: &Path, max_dim: u32) -> Result<DecodedImage, String> {
    decode_pix(path, max_dim).map(finalize_decoded)
}

/// Convert a decoded `image` crate frame to RGB when opaque (zero-copy for
/// RGB8 sources) or RGBA when the source carries alpha.
fn dynamic_to_pix(dyn_img: image::DynamicImage) -> (u32, u32, Pix) {
    let has_alpha = dyn_img.color().has_alpha();
    if has_alpha {
        let rgba = dyn_img.into_rgba8();
        let (w, h) = (rgba.width(), rgba.height());
        (w, h, Pix::Rgba(rgba.into_raw()))
    } else {
        let rgb = dyn_img.into_rgb8();
        let (w, h) = (rgb.width(), rgb.height());
        (w, h, Pix::Rgb(rgb.into_raw()))
    }
}

fn decode_with_image_crate_path(path: &Path) -> Result<(u32, u32, Pix), String> {
    let reader = image::ImageReader::open(path)
        .map_err(|e| format!("Open failed: {}", e))?
        .with_guessed_format()
        .map_err(|e| format!("Format guess failed: {}", e))?;
    let dyn_img = reader
        .decode()
        .map_err(|e| format!("Decode failed: {}", e))?;
    Ok(dynamic_to_pix(dyn_img))
}

fn decode_with_image_crate(bytes: &[u8]) -> Result<(u32, u32, Pix), String> {
    let reader = BufReader::new(Cursor::new(bytes));
    let dyn_img = image::ImageReader::new(reader)
        .with_guessed_format()
        .map_err(|e| format!("Format guess failed: {}", e))?
        .decode()
        .map_err(|e| format!("Decode failed: {}", e))?;
    Ok(dynamic_to_pix(dyn_img))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    // Quadrant reference colors: top-left, top-right, bottom-left, bottom-right.
    const QCOLORS: [(u8, u8, u8); 4] = [
        (220, 30, 30),   // R
        (30, 180, 30),   // G
        (30, 60, 220),   // B
        (240, 210, 30),  // Y
    ];
    const QLETTERS: [char; 4] = ['R', 'G', 'B', 'Y'];

    fn quad_index(x: u32, y: u32, w: u32, h: u32) -> usize {
        (if y >= h / 2 { 2 } else { 0 }) + (if x >= w / 2 { 1 } else { 0 })
    }

    fn make_quad_rgb(w: u32, h: u32) -> image::RgbImage {
        image::RgbImage::from_fn(w, h, |x, y| {
            let (r, g, b) = QCOLORS[quad_index(x, y, w, h)];
            image::Rgb([r, g, b])
        })
    }

    fn exif_app1(orientation: u16) -> Vec<u8> {
        // Minimal little-endian TIFF with a single IFD0 Orientation entry.
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&orientation.to_le_bytes());
        tiff.extend_from_slice(&[0, 0]);
        tiff.extend_from_slice(&0u32.to_le_bytes());
        let mut app1 = Vec::new();
        app1.extend_from_slice(&[0xFF, 0xE1]);
        app1.extend_from_slice(&((2 + 6 + tiff.len()) as u16).to_be_bytes());
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(&tiff);
        app1
    }

    fn make_quad_jpeg(w: u32, h: u32, orientation: u16) -> Vec<u8> {
        let rgb = make_quad_rgb(w, h);
        let mut jpeg = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 95);
        enc.encode(rgb.as_raw(), w, h, image::ExtendedColorType::Rgb8)
            .unwrap();
        let mut out = Vec::new();
        out.extend_from_slice(&jpeg[..2]); // SOI
        out.extend_from_slice(&exif_app1(orientation));
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    fn temp_file_with_ext(name: &str, ext: &str, bytes: &[u8]) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "photust_test_{}_{}.{}",
            std::process::id(),
            name,
            ext
        ));
        std::fs::write(&p, bytes).unwrap();
        p
    }

    fn temp_file(name: &str, bytes: &[u8]) -> PathBuf {
        temp_file_with_ext(name, "jpg", bytes)
    }

    /// Apply `gpu_rot` (quarter-turns clockwise) to the stored pixels, giving
    /// exactly what the GPU draws on screen.
    fn displayed(img: &DecodedImage) -> (usize, usize, Vec<egui::Color32>) {
        let (sw, sh) = (img.image.size[0], img.image.size[1]);
        let src = &img.image.pixels;
        match img.gpu_rot % 4 {
            0 => (sw, sh, src.clone()),
            1 => {
                let (dw, dh) = (sh, sw);
                let mut out = vec![egui::Color32::BLACK; dw * dh];
                for dy in 0..dh {
                    for dx in 0..dw {
                        let sx = dy;
                        let sy = sh - 1 - dx;
                        out[dy * dw + dx] = src[sy * sw + sx];
                    }
                }
                (dw, dh, out)
            }
            2 => {
                let mut out = vec![egui::Color32::BLACK; sw * sh];
                for dy in 0..sh {
                    for dx in 0..sw {
                        out[dy * sw + dx] = src[(sh - 1 - dy) * sw + (sw - 1 - dx)];
                    }
                }
                (sw, sh, out)
            }
            _ => {
                let (dw, dh) = (sh, sw);
                let mut out = vec![egui::Color32::BLACK; dw * dh];
                for dy in 0..dh {
                    for dx in 0..dw {
                        let sx = sw - 1 - dy;
                        let sy = dx;
                        out[dy * dw + dx] = src[sy * sw + sx];
                    }
                }
                (dw, dh, out)
            }
        }
    }

    fn nearest_quadrant(c: egui::Color32) -> char {
        let mut best = (usize::MAX, '?');
        for (i, &(r, g, b)) in QCOLORS.iter().enumerate() {
            let d = (c.r() as i32 - r as i32).pow(2)
                + (c.g() as i32 - g as i32).pow(2)
                + (c.b() as i32 - b as i32).pow(2);
            if (d as usize) < best.0 {
                best = (d as usize, QLETTERS[i]);
            }
        }
        best.1
    }

    fn quadrants(dw: usize, dh: usize, px: &[egui::Color32]) -> String {
        let mut s = String::new();
        for &(fx, fy) in &[(0.25, 0.25), (0.75, 0.25), (0.25, 0.75), (0.75, 0.75)] {
            let x = (dw as f32 * fx) as usize;
            let y = (dh as f32 * fy) as usize;
            s.push(nearest_quadrant(px[y * dw + x]));
        }
        s
    }

    fn expected(o: u32) -> &'static str {
        match o {
            1 => "RGBY",
            2 => "GRYB",
            3 => "YBGR",
            4 => "BYRG",
            5 => "RBGY",
            6 => "BRYG",
            7 => "YGBR",
            8 => "GYRB",
            _ => unreachable!(),
        }
    }

    #[test]
    fn all_exif_orientations_render_upright() {
        for o in 1..=8u16 {
            let jpeg = make_quad_jpeg(320, 240, o);
            let path = temp_file(&format!("orient_{o}"), &jpeg);
            let img = decode_image_file(&path, 2560).unwrap_or_else(|e| panic!("o={o}: {e}"));
            let (dw, dh, px) = displayed(&img);
            let got = quadrants(dw, dh, &px);
            assert_eq!(got, expected(o as u32), "orientation {o} displayed wrong");

            // Displayed numbers must be square to the swapped orientations.
            let (ew, eh) = if o >= 5 { (240, 320) } else { (320, 240) };
            assert_eq!((dw, dh), (ew, eh), "orientation {o} dims");
            assert_eq!(
                (img.orig_width, img.orig_height),
                (ew as u32, eh as u32),
                "orientation {o} orig dims"
            );
            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn scaled_preview_path_is_used_and_correct() {
        // 1024x768 source asked for 512: WIC's DCT scaling must return a rung
        // smaller than native, never the full 1024x768 frame.
        let jpeg = make_quad_jpeg(1024, 768, 1);
        let path = temp_file("scaled_probe", &jpeg);
        let s = decode_jpeg_scaled_wic(&path, 512).expect("WIC scaled JPEG decode");
        assert_eq!((s.native_w, s.native_h), (1024, 768));
        assert!(
            s.width.max(s.height) < 1024,
            "expected a scaled rung, got {}x{}",
            s.width,
            s.height
        );
        assert!(
            matches!(s.pixels, Pix::Rgb(_)),
            "WIC JPEG rung should be RGB, not RGBA"
        );

        let img = decode_image_file(&path, 512).unwrap();
        let (dw, dh, px) = displayed(&img);
        assert!(dw.max(dh) <= 512 && dw.max(dh) >= 200, "dims {dw}x{dh}");
        assert_eq!(quadrants(dw, dh, &px), "RGBY");
        // orig_* keeps the true source dimensions for caption / 1:1 zoom.
        assert_eq!((img.orig_width, img.orig_height), (1024, 768));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn native_resolution_request_keeps_full_frame() {
        // `u32::MAX` is what the lazily-triggered "full resolution on zoom"
        // request uses: no downscale, native pixels, same displayed numbers.
        let jpeg = make_quad_jpeg(1024, 768, 6);
        let path = temp_file("native_o6", &jpeg);
        let img = decode_image_file(&path, u32::MAX).unwrap();
        assert_eq!(img.image.size, [1024, 768]);
        assert_eq!(img.gpu_rot, 1);
        assert_eq!((img.orig_width, img.orig_height), (768, 1024));
        let (dw, dh, px) = displayed(&img);
        assert_eq!((dw, dh), (768, 1024));
        assert_eq!(quadrants(dw, dh, &px), "BRYG");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn thumbnail_fallback_scales_and_bakes_orientation() {
        // No embedded EXIF thumbnail in this JPEG, so the fallback path runs.
        let jpeg = make_quad_jpeg(640, 480, 6);
        let path = temp_file("thumb_o6", &jpeg);
        let (w, h, px) = decode_thumbnail_fast(&path, 96).expect("thumbnail");
        assert!(w <= 96 && h <= 96, "thumb {w}x{h}");
        assert!(h > w, "orientation 6 thumbnail should be portrait, got {w}x{h}");
        let colors: Vec<egui::Color32> = px
            .chunks_exact(4)
            .map(|c| egui::Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3]))
            .collect();
        assert_eq!(quadrants(w as usize, h as usize, &colors), "BRYG");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn rgb_and_rgba_intermediates_orient_upright() {
        // Mirrors/rotations are applied to RGB and RGBA intermediates by the
        // same code; verify all 8 orientations for both layouts.
        let (w, h) = (64u32, 48u32);
        for o in 1..=8u32 {
            for with_alpha in [false, true] {
                let mut bytes = Vec::new();
                for y in 0..h {
                    for x in 0..w {
                        let (r, g, b) = QCOLORS[quad_index(x, y, w, h)];
                        if with_alpha {
                            bytes.extend_from_slice(&[r, g, b, 255]);
                        } else {
                            bytes.extend_from_slice(&[r, g, b]);
                        }
                    }
                }
                let pix = if with_alpha { Pix::Rgba(bytes) } else { Pix::Rgb(bytes) };
                let img = finalize_decoded(orient_decoded(w, h, pix, w, h, o));
                let (dw, dh, px) = displayed(&img);
                assert_eq!(
                    quadrants(dw, dh, &px),
                    expected(o),
                    "orientation {o} alpha={with_alpha}"
                );
                let (ew, eh) = if o >= 5 { (h as usize, w as usize) } else { (w as usize, h as usize) };
                assert_eq!((dw, dh), (ew, eh), "orientation {o} alpha={with_alpha} dims");
                assert_eq!((img.orig_width, img.orig_height), (ew as u32, eh as u32));
            }
        }
    }

    #[test]
    fn streamed_rgb_png_path_decodes_scales_and_thumbnails() {
        // Non-JPEG opaque formats stay RGB through resize and become Color32
        // in one pass; also exercises the thumbnails fallback for non-JPEG.
        use image::ImageEncoder;
        let rgb = make_quad_rgb(1024, 768);
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(rgb.as_raw(), 1024, 768, image::ExtendedColorType::Rgb8)
            .unwrap();
        let path = temp_file_with_ext("rgb_1024", "png", &png);

        let img = decode_image_file(&path, 512).unwrap();
        let (dw, dh, px) = displayed(&img);
        assert!(dw.max(dh) <= 512 && dw.max(dh) >= 200, "dims {dw}x{dh}");
        assert_eq!(quadrants(dw, dh, &px), "RGBY");
        assert_eq!((img.orig_width, img.orig_height), (1024, 768));

        let (tw, th, tp) = decode_thumbnail_fast(&path, 96).expect("png thumbnail");
        assert!(tw <= 96 && th <= 96, "thumb {tw}x{th}");
        assert_eq!(tp.len(), (tw * th * 4) as usize);
        let colors: Vec<egui::Color32> = tp
            .chunks_exact(4)
            .map(|c| egui::Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3]))
            .collect();
        assert_eq!(quadrants(tw as usize, th as usize, &colors), "RGBY");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn alpha_png_keeps_transparency() {
        // Sources with alpha keep the RGBA intermediate and premultiply once.
        let (w, h) = (64u32, 32u32);
        let rgba = image::RgbaImage::from_fn(w, h, |x, _| {
            if x < w / 2 {
                image::Rgba([220, 30, 30, 255])
            } else {
                image::Rgba([220, 30, 30, 0])
            }
        });
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(rgba)
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let path = temp_file_with_ext("alpha", "png", &png);
        let img = decode_image_file(&path, 2560).unwrap();
        assert_eq!(img.image.size, [w as usize, h as usize]);
        let row = (h as usize / 2) * w as usize;
        let left = img.image.pixels[row + 8];
        let right = img.image.pixels[row + w as usize - 8];
        assert_eq!((left.r(), left.g(), left.b(), left.a()), (220, 30, 30, 255));
        assert_eq!(right.a(), 0, "transparent half must stay transparent");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn zune_rgb_fallback_is_rgb_and_finalizes() {
        // The pure-Rust fallback decodes RGB (3 bytes/px), not RGBA.
        let jpeg = make_quad_jpeg(320, 240, 1);
        let (w, h, px) = decode_jpeg_fast(&jpeg).unwrap();
        assert_eq!((w, h, px.len()), (320, 240, 320 * 240 * 3));
        let img = finalize_decoded(orient_decoded(w, h, Pix::Rgb(px), w, h, 1));
        let (dw, dh, dpx) = displayed(&img);
        assert_eq!((dw, dh), (320, 240));
        assert_eq!(quadrants(dw, dh, &dpx), "RGBY");
    }
}
