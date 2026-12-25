//! HEIF/HEIC (and AVIF where Windows provides it) decoding through the
//! Windows Imaging Component (WIC).
//!
//! There is no pure-Rust HEVC intra-frame decoder we can ship, so still images
//! in HEIF containers are handed to Windows' own codec stack — the same one
//! Explorer/File Explorer thumbnails use. On Windows 10/11 this requires
//! Microsoft's free "HEIF Image Extensions" (and for HEVC-coded images the
//! "HEVC Video Extensions"); when the codec is absent we return a clear,
//! actionable error instead of a generic decode failure.

#[cfg(windows)]
pub fn decode_via_wic(path: &std::path::Path) -> Result<(u32, u32, Vec<u8>), String> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::GENERIC_READ;
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory2, GUID_WICPixelFormat32bppRGBA, IWICImagingFactory,
        WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};

    let err = |what: &str, e: windows::core::Error| {
        format!(
            "{what} failed ({e}). For HEIF/HEIC, install Microsoft's free \
             \"HEIF Image Extensions\" (and \"HEVC Video Extensions\") from the Microsoft Store."
        )
    };

    // Worker threads are long-lived; initializing COM once per thread with a
    // balanced CoUninitialize is unnecessary and a mismatched init mode from
    // another library must not fail the decode — ignore the HRESULT.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    let factory: IWICImagingFactory = unsafe { CoCreateInstance(&CLSID_WICImagingFactory2, None, CLSCTX_INPROC_SERVER) }
        .map_err(|e| err("Creating WIC factory", e))?;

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

#[cfg(not(windows))]
pub fn decode_via_wic(_path: &std::path::Path) -> Result<(u32, u32, Vec<u8>), String> {
    Err("HEIF decoding is only supported on Windows".to_string())
}

/// True for HEIF-family still-image extensions decoded via WIC.
pub fn is_heif_extension(path: &std::path::Path) -> bool {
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
