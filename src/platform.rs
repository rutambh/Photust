//! Small Windows platform helpers (file operations).

/// Send `path` to the Recycle Bin, exactly like pressing Delete in Explorer
/// (recoverable, no confirmation dialog). Returns Err(message) on failure,
/// e.g. when another program still has the file open.
#[cfg(windows)]
pub fn recycle_file(path: &std::path::Path) -> Result<(), String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStrExt;

    #[repr(C)]
    struct ShFileOpStructW {
        hwnd: isize,
        wfunc: u32,
        pfrom: *const u16,
        pto: *const u16,
        fflags: u16,
        faborted: i32, // BOOL
        hname_mappings: *mut std::ffi::c_void,
        lpsz_progress_title: *const u16,
    }

    const FO_DELETE: u32 = 3;
    const FOF_SILENT: u16 = 0x0004;
    const FOF_NOCONFIRMATION: u16 = 0x0010;
    const FOF_ALLOWUNDO: u16 = 0x0040;

    #[link(name = "shell32")]
    extern "system" {
        fn SHFileOperationW(op: *mut ShFileOpStructW) -> i32;
    }

    // SHFileOperation wants a double-null-terminated wide path list.
    let mut wide: Vec<u16> = OsString::from(path.as_os_str())
        .encode_wide()
        .collect();
    wide.push(0);
    wide.push(0);

    let mut op = ShFileOpStructW {
        hwnd: 0,
        wfunc: FO_DELETE,
        pfrom: wide.as_ptr(),
        pto: std::ptr::null(),
        fflags: FOF_SILENT | FOF_NOCONFIRMATION | FOF_ALLOWUNDO,
        faborted: 0,
        hname_mappings: std::ptr::null_mut(),
        lpsz_progress_title: std::ptr::null(),
    };

    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc == 0 && op.faborted == 0 {
        Ok(())
    } else if rc == 0 {
        Err("operation cancelled".to_string())
    } else {
        Err(format!("Windows error {}", rc))
    }
}

/// Non-Windows fallback: permanent delete (no Recycle Bin concept used here).
#[cfg(not(windows))]
pub fn recycle_file(path: &std::path::Path) -> Result<(), String> {
    std::fs::remove_file(path).map_err(|e| e.to_string())
}

pub fn delete_permanent(path: &std::path::Path) -> Result<(), String> {
    std::fs::remove_file(path).map_err(|e| e.to_string())
}
