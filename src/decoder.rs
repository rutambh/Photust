use std::fs::File;
use std::io::{BufReader, Cursor, Read};
use std::path::Path;

use fast_image_resize::images::Image as FirImage;
use fast_image_resize::{FilterType, PixelType, ResizeOptions, Resizer};
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::heif_wic::{decode_via_wic, is_heif_extension};
use crate::scanner::{is_jpeg_extension, is_raw_extension};

/// Decoded RGBA image ready for GPU texture upload.
pub struct DecodedImage {
    /// Stored pixel dimensions (after downscale, before any GPU rotation).
    pub width: u32,
    pub height: u32,
    /// Displayed original dimensions (EXIF orientation applied to the numbers).
    pub orig_width: u32,
    pub orig_height: u32,
    /// Quarter-turns clockwise still to apply at draw time (EXIF 3/6/8).
    /// Rotation is done by the GPU mesh in the viewer instead of a second
    /// full-frame CPU copy here — that copy cost ~50 MB and tens of ms on
    /// every portrait phone photo (the common EXIF-6 case).
    pub gpu_rot: u8,
    pub pixels: Vec<u8>, // RGBA8
}

/// Read EXIF orientation tag (1..=8) quickly from file header.
fn read_exif_orientation(bytes: &[u8]) -> u32 {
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

/// Fast SIMD JPEG decode using zune-jpeg.
fn decode_jpeg_fast(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut decoder = JpegDecoder::new_with_options(bytes, options);
    let pixels = decoder.decode().map_err(|e| format!("zune-jpeg: {:?}", e))?;
    let info = decoder.info().ok_or_else(|| "Missing JPEG info".to_string())?;
    Ok((info.width as u32, info.height as u32, pixels))
}

/// Extract an embedded EXIF JPEG thumbnail from the first bytes of a JPEG/RAW file.
/// For 50MB+ 8K camera photos, this decodes a crisp filmstrip preview in < 0.5 ms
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

/// Apply EXIF orientation transform directly on RGBA8 buffer.
fn apply_orientation(mut w: u32, mut h: u32, pixels: Vec<u8>, orientation: u32) -> (u32, u32, Vec<u8>) {
    let uw = w as usize;
    let uh = h as usize;
    match orientation {
        2 => {
            let mut out = vec![0u8; pixels.len()];
            for y in 0..uh {
                for x in 0..uw {
                    let src = (y * uw + x) * 4;
                    let dst = (y * uw + (uw - 1 - x)) * 4;
                    out[dst..dst + 4].copy_from_slice(&pixels[src..src + 4]);
                }
            }
            (w, h, out)
        }
        3 => {
            let mut out = vec![0u8; pixels.len()];
            for y in 0..uh {
                for x in 0..uw {
                    let src = (y * uw + x) * 4;
                    let dst = ((uh - 1 - y) * uw + (uw - 1 - x)) * 4;
                    out[dst..dst + 4].copy_from_slice(&pixels[src..src + 4]);
                }
            }
            (w, h, out)
        }
        4 => {
            // Mirror vertically.
            let mut out = vec![0u8; pixels.len()];
            for y in 0..uh {
                let src_row = (uh - 1 - y) * uw;
                let dst_row = y * uw;
                for x in 0..uw {
                    let src = (src_row + x) * 4;
                    let dst = (dst_row + x) * 4;
                    out[dst..dst + 4].copy_from_slice(&pixels[src..src + 4]);
                }
            }
            (w, h, out)
        }
        5 => {
            // Transpose (mirror + rotate 270°): dims swap.
            let mut out = vec![0u8; pixels.len()];
            for x in 0..uh {
                // x = destination column (= source row)
                for y in 0..uw {
                    // y = destination row (= source column)
                    let src = (x * uw + y) * 4;
                    let dst = (y * uh + x) * 4;
                    out[dst..dst + 4].copy_from_slice(&pixels[src..src + 4]);
                }
            }
            std::mem::swap(&mut w, &mut h);
            (w, h, out)
        }
        6 => {
            let mut out = vec![0u8; pixels.len()];
            for y in 0..uh {
                for x in 0..uw {
                    let src = (y * uw + x) * 4;
                    let dst = (x * uh + (uh - 1 - y)) * 4;
                    out[dst..dst + 4].copy_from_slice(&pixels[src..src + 4]);
                }
            }
            std::mem::swap(&mut w, &mut h);
            (w, h, out)
        }
        7 => {
            // Transverse (mirror + rotate 90°): dims swap.
            let mut out = vec![0u8; pixels.len()];
            for x in 0..uh {
                for y in 0..uw {
                    let src = ((uh - 1 - x) * uw + (uw - 1 - y)) * 4;
                    let dst = (y * uh + x) * 4;
                    out[dst..dst + 4].copy_from_slice(&pixels[src..src + 4]);
                }
            }
            std::mem::swap(&mut w, &mut h);
            (w, h, out)
        }
        8 => {
            let mut out = vec![0u8; pixels.len()];
            for y in 0..uh {
                for x in 0..uw {
                    let src = (y * uw + x) * 4;
                    let dst = ((uw - 1 - x) * uh + y) * 4;
                    out[dst..dst + 4].copy_from_slice(&pixels[src..src + 4]);
                }
            }
            std::mem::swap(&mut w, &mut h);
            (w, h, out)
        }
        _ => (w, h, pixels),
    }
}

/// SIMD-accelerated downscale using `fast_image_resize`.
pub fn resize_rgba_fast(
    src_w: u32,
    src_h: u32,
    src_pixels: Vec<u8>,
    max_dim: u32,
    filter: FilterType,
) -> (u32, u32, Vec<u8>) {
    if src_w <= max_dim && src_h <= max_dim {
        return (src_w, src_h, src_pixels);
    }

    let scale = (max_dim as f32 / src_w as f32).min(max_dim as f32 / src_h as f32);
    let dst_w = ((src_w as f32 * scale).round() as u32).max(1);
    let dst_h = ((src_h as f32 * scale).round() as u32).max(1);

    let Ok(src_img) = FirImage::from_vec_u8(src_w, src_h, src_pixels, PixelType::U8x4) else {
        return (src_w, src_h, Vec::new());
    };
    let mut dst_img = FirImage::new(dst_w, dst_h, PixelType::U8x4);
    let mut resizer = Resizer::new();
    let opts = ResizeOptions::new().resize_alg(fast_image_resize::ResizeAlg::Convolution(filter));

    if resizer.resize(&src_img, &mut dst_img, &opts).is_ok() {
        (dst_w, dst_h, dst_img.into_vec())
    } else {
        (src_w, src_h, src_img.into_vec())
    }
}

/// Ultra-fast thumbnail decoder for the bottom filmstrip panel.
/// Reads ONLY the first 128 KB for JPEG/RAW to extract the embedded EXIF thumbnail
/// (0.5 ms per 50MB photo!), avoiding full 8K decodes and keeping RAM tiny.
pub fn decode_thumbnail_fast(path: &Path, max_dim: u32) -> Option<(u32, u32, Vec<u8>)> {
    if is_jpeg_extension(path) || is_raw_extension(path) {
        if let Ok(file) = File::open(path) {
            // 256 KB header catches more phone EXIF thumbs! read_to_end loops
            // internally — a single read() may legally return short.
            let mut header = Vec::with_capacity(262_144);
            file.take(262_144).read_to_end(&mut header).ok()?;
            let orientation = read_exif_orientation(&header);
            if let Some(thumb_jpeg) = extract_exif_thumb_from_header(&header) {
                if let Ok((w, h, px)) = decode_jpeg_fast(thumb_jpeg) {
                    drop(header);
                    let (ow, oh, px) = apply_orientation(w, h, px, orientation);
                    let (fw, fh, out) = resize_rgba_fast(ow, oh, px, max_dim, FilterType::Bilinear);
                    if !out.is_empty() {
                        return Some((fw, fh, out));
                    }
                }
            }
        }
    }

    // Fallback when no embedded EXIF thumbnail exists — cap straight to thumbnail size!
    // decode_image_file downscales before orienting, so this peak is one native
    // decode buffer (no 50 MB orientation copy) and the bake below runs on the
    // tiny thumbnail buffer.
    let img = decode_image_file(path, max_dim).ok()?;
    if img.pixels.is_empty() {
        None
    } else if img.gpu_rot != 0 {
        let orientation = match img.gpu_rot {
            1 => 6,
            2 => 3,
            _ => 8,
        };
        let (ow, oh, px) = apply_orientation(img.width, img.height, img.pixels, orientation);
        Some((ow, oh, px))
    } else {
        Some((img.width, img.height, img.pixels))
    }
}

/// Decode an image file to RGBA8, bounded to `max_dim` on its longest edge so
/// 8K/16K/50MB+ photos fit effortlessly in RAM/GPU texture memory.
pub fn decode_image_file(path: &Path, max_dim: u32) -> Result<DecodedImage, String> {
    // HEIF/HEIC/AVIF: decode through Windows WIC (no JPEG bytes to read here,
    // and no EXIF orientation item the jpeg-oriented parser could read —
    // WIC returns frame pixels as stored).
    if is_heif_extension(path) {
        let (w, h, pixels) = decode_via_wic(path)?;
        let (fw, fh, final_pixels) =
            resize_rgba_fast(w, h, pixels, max_dim, FilterType::Bilinear);
        return Ok(DecodedImage {
            width: fw,
            height: fh,
            orig_width: w,
            orig_height: h,
            gpu_rot: 0,
            pixels: final_pixels,
        });
    }

    let mut file = File::open(path).map_err(|e| format!("Open failed: {}", e))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| format!("Read failed: {}", e))?;

    let orientation = read_exif_orientation(&bytes);

    let (w, h, pixels) = if is_jpeg_extension(path) {
        decode_jpeg_fast(&bytes).or_else(|_| decode_with_image_crate(&bytes))?
    } else if is_raw_extension(path) {
        if let Some(jpeg) = extract_largest_embedded_jpeg(&bytes) {
            decode_jpeg_fast(jpeg).or_else(|_| decode_with_image_crate(jpeg))?
        } else {
            decode_with_image_crate(&bytes)?
        }
    } else {
        decode_with_image_crate(&bytes).or_else(|_| {
            extract_largest_embedded_jpeg(&bytes)
                .ok_or_else(|| "Unsupported image format (no embedded preview found)".to_string())
                .and_then(decode_jpeg_fast)
        })?
    };
    // Free compressed file buffer immediately before resize to minimize peak RAM!
    drop(bytes);

    // Downscale FIRST (in stored orientation), then orient the small buffer.
    // Previously orientation ran on the native 12 MP buffer: a second ~50 MB
    // allocation plus a scalar pixel loop, on every decode, for both the main
    // preview and every fallback thumbnail (issue: blurry lag + memory spikes).
    let (fw, fh, pixels) = resize_rgba_fast(w, h, pixels, max_dim, FilterType::Bilinear);

    // Displayed original dimensions (native size with orientation applied).
    let swaps = matches!(orientation, 5..=8);
    let (orig_w, orig_h) = if swaps { (h, w) } else { (w, h) };

    // Pure rotations (3/6/8) are left for the GPU mesh at draw time — zero copy.
    // Mirrors (2/4/5/7, rare) are baked now, but only on the downscaled buffer.
    let (gpu_rot, fw, fh, pixels) = match orientation {
        3 => (2, fw, fh, pixels),
        6 => (1, fw, fh, pixels),
        8 => (3, fw, fh, pixels),
        2 | 4 | 5 | 7 => {
            let (ow, oh, px) = apply_orientation(fw, fh, pixels, orientation);
            (0, ow, oh, px)
        }
        _ => (0, fw, fh, pixels),
    };

    Ok(DecodedImage {
        width: fw,
        height: fh,
        orig_width: orig_w,
        orig_height: orig_h,
        gpu_rot,
        pixels,
    })
}

fn decode_with_image_crate(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let reader = BufReader::new(Cursor::new(bytes));
    let dyn_img = image::ImageReader::new(reader)
        .with_guessed_format()
        .map_err(|e| format!("Format guess failed: {}", e))?
        .decode()
        .map_err(|e| format!("Decode failed: {}", e))?;
    let rgba = dyn_img.to_rgba8();
    Ok((rgba.width(), rgba.height(), rgba.into_raw()))
}
