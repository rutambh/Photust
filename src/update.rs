//! Lightweight update check.
//!
//! Photust is distributed as a portable exe, so a copy can sit in a folder
//! (or an install directory) for months. On startup a background thread asks
//! GitHub for the `version` field of `Cargo.toml` on the `main` branch — one
//! tiny HTTPS GET via WinHTTP (system proxy aware, hard timeouts, every
//! failure silent) — and the UI shows a small "Update available" hint when
//! the published version is newer than this build.
//!
//! Why `Cargo.toml` rather than the Releases API: releases on this repo are
//! optional and usually empty, while `main`'s manifest always carries the
//! latest version (it is bumped in the same commit as the code). The request
//! carries no user data beyond a plain `Photust-UpdateCheck` user agent.

use std::thread;

use crossbeam_channel::{bounded, Receiver};

/// Raw manifest on the main branch (single source of truth for the version).
pub const MANIFEST_HOST: &str = "raw.githubusercontent.com";
pub const MANIFEST_PATH: &str = "/rutambh/Photust/main/Cargo.toml";

const MAX_BODY_BYTES: usize = 64 * 1024;

pub struct UpdateChecker {
    rx: Receiver<String>,
}

impl UpdateChecker {
    /// Spawns the one-shot background check; never blocks the caller.
    pub fn new() -> Self {
        let (tx, rx) = bounded::<String>(1);
        let _ = thread::Builder::new()
            .name("photust-update-check".into())
            .spawn(move || {
                if let Some(version) = check_for_update(env!("CARGO_PKG_VERSION")) {
                    let _ = tx.send(version);
                }
            });
        Self { rx }
    }

    /// The newer published version, once (and if) the check finds one.
    pub fn poll(&self) -> Option<String> {
        self.rx.try_recv().ok()
    }
}

/// Returns the published version when it is newer than `current`.
fn check_for_update(current: &str) -> Option<String> {
    let body = fetch_manifest()?;
    let published = manifest_version(&body)?;
    is_newer(&published, current).then_some(published)
}

/// Parse `version = "x.y.z"` from the `[package]` section of a manifest.
fn manifest_version(text: &str) -> Option<String> {
    let mut in_package = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(section) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            in_package = section.trim() == "package";
            continue;
        }
        if !in_package {
            continue;
        }
        let Some(rest) = line.strip_prefix("version") else {
            continue;
        };
        let Some(value) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let Some(value) = value.trim().strip_prefix('"') else {
            continue;
        };
        if let Some(v) = value.split('"').next() {
            let v = v.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let s = s.trim();
    let s = s.strip_prefix('v').or_else(|| s.strip_prefix('V')).unwrap_or(s);
    // Pre-release / build metadata does not change the numeric core.
    let core = s.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// True when `candidate` is a strictly newer `major.minor.patch` than `current`.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(c), Some(cur)) => c > cur,
        _ => false,
    }
}

#[cfg(windows)]
fn fetch_manifest() -> Option<String> {
    use std::ffi::c_void;

    use windows::core::PCWSTR;
    use windows::Win32::Networking::WinHttp::{
        WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
        WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
        WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
        INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
        WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_SECURE,
        WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS,
        WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    };

    /// Closes any WinHTTP handle (session, connect, request) on drop.
    struct Handle(*mut c_void);
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let agent = wide("Photust-UpdateCheck");
    let host = wide(MANIFEST_HOST);
    let verb = wide("GET");
    let path = wide(MANIFEST_PATH);
    let policy = WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS.to_le_bytes();

    unsafe {
        // Automatic proxy detection (falls back to Win8.1's default proxy
        // when WinHttpOpen rejects the automatic mode).
        let mut session = WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            session = WinHttpOpen(
                PCWSTR(agent.as_ptr()),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            );
        }
        if session.is_null() {
            return None;
        }
        let session = Handle(session);
        let _ = WinHttpSetTimeouts(session.0, 3_000, 3_000, 3_000, 4_000);
        // Follow redirects (raw.githubusercontent.com may answer 301).
        let _ = WinHttpSetOption(
            Some(session.0 as *const c_void),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&policy),
        );

        let connect = WinHttpConnect(
            session.0,
            PCWSTR(host.as_ptr()),
            INTERNET_DEFAULT_HTTPS_PORT,
            0,
        );
        if connect.is_null() {
            return None;
        }
        let connect = Handle(connect);

        let request = WinHttpOpenRequest(
            connect.0,
            PCWSTR(verb.as_ptr()),
            PCWSTR(path.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if request.is_null() {
            return None;
        }
        let request = Handle(request);

        WinHttpSendRequest(request.0, None, None, 0, 0, 0).ok()?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).ok()?;

        let mut status = 0u32;
        let mut len = std::mem::size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut c_void),
            &mut len,
            std::ptr::null_mut(),
        )
        .ok()?;
        if status != 200 {
            return None;
        }

        let mut body: Vec<u8> = Vec::with_capacity(2048);
        loop {
            let mut available = 0u32;
            if WinHttpQueryDataAvailable(request.0, &mut available).is_err() || available == 0 {
                break;
            }
            let want = available.min((MAX_BODY_BYTES - body.len()) as u32);
            let mut chunk = vec![0u8; want as usize];
            let mut read = 0u32;
            if WinHttpReadData(
                request.0,
                chunk.as_mut_ptr() as *mut c_void,
                want,
                &mut read,
            )
            .is_err()
                || read == 0
            {
                break;
            }
            chunk.truncate(read as usize);
            body.extend_from_slice(&chunk);
            if body.len() >= MAX_BODY_BYTES {
                break;
            }
        }
        if body.len() >= MAX_BODY_BYTES {
            return None;
        }
        String::from_utf8(body).ok()
    }
}

#[cfg(not(windows))]
fn fetch_manifest() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_version_reads_only_the_package_section() {
        let toml = r#"
# comment
[package]
name = "photust"
version = "0.4.0"
edition = "2021"

[dependencies]
serde = { version = "1.0.200" }
foo = "9.9.9"
"#;
        assert_eq!(manifest_version(toml).as_deref(), Some("0.4.0"));
        assert_eq!(manifest_version("[dependencies]\nversion = \"1.2.3\"\n"), None);
        assert_eq!(manifest_version("[package]\nname = \"x\"\n"), None);
        assert_eq!(
            manifest_version("[package]\nversion=\"0.10.2\"\n"),
            Some("0.10.2".to_string())
        );
    }

    #[test]
    #[ignore = "network: hits raw.githubusercontent.com"]
    fn live_manifest_fetch_smoke() {
        let body = fetch_manifest().expect("WinHTTP GET of Cargo.toml");
        assert!(
            manifest_version(&body).is_some(),
            "manifest should carry a version, got {} bytes",
            body.len()
        );
    }

    #[test]
    fn version_comparison_is_numeric_and_lenient() {
        assert!(is_newer("0.4.0", "0.3.3"));
        assert!(is_newer("v0.4.0", "0.3.3"));
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(is_newer("0.4.0-rc1", "0.3.3"));
        assert!(!is_newer("0.3.3", "0.3.3"));
        assert!(!is_newer("0.3.2", "0.3.3"));
        assert!(!is_newer("0.3.3-rc1", "0.3.3"));
        assert!(!is_newer("not-a-version", "0.3.3"));
        assert!(!is_newer("0.4.0", "garbage"));
        assert!(!is_newer("1.2.3.4", "0.3.3"));
    }
}
