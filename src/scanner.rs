use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::thread;

use crossbeam_channel::{unbounded, Receiver, Sender};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaEntry {
    pub path: PathBuf,
    pub file_name: String,
    pub kind: MediaKind,
    pub size_bytes: u64,
    pub modified_secs: u64,
}

pub fn classify_extension(ext: &str) -> Option<MediaKind> {
    match ext.to_ascii_lowercase().as_str() {
        // Common & high-res image formats
        "jpg" | "jpeg" | "jpe" | "jfif" | "png" | "webp" | "bmp" | "gif" | "tif" | "tiff"
        | "ico" | "qoi" | "tga" | "ppm" | "pgm" | "pbm" | "pnm"
        // RAW (fast embedded preview extraction) + HEIF-family (Windows WIC)
        | "cr2" | "cr3" | "nef" | "arw" | "dng" | "orf" | "rw2" | "raf" | "pef" | "srw"
        | "heic" | "heif" | "heics" | "heifs" | "avif" | "avifs" => Some(MediaKind::Image),

        // Majority of video formats (played via libvlc when Space/Play is pressed).
        // HEVC/H.265 is a codec, not a container: it normally lives inside
        // .mp4/.mkv/.mov/.3gp above (libvlc + hardware decode handles it).
        // The raw elementary-stream extensions are listed too so bare
        // .hevc/.h265/.265 files open as video instead of being ignored.
        "mp4" | "m4v" | "mkv" | "avi" | "mov" | "wmv" | "webm" | "flv" | "ts" | "mts"
        | "m2ts" | "mpg" | "mpeg" | "3gp" | "3g2" | "ogv" | "vob" | "asf" | "rmvb" | "divx"
        | "hevc" | "h265" | "265" => Some(MediaKind::Video),
        _ => None,
    }
}

pub fn is_raw_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "cr2" | "cr3" | "nef" | "arw" | "dng" | "orf" | "rw2" | "raf" | "pef" | "srw"
            )
        })
        .unwrap_or(false)
}

pub fn is_jpeg_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "jpe" | "jfif"
            )
        })
        .unwrap_or(false)
}

/// Background directory scanner: `scan_target` on a worker thread so the UI
/// thread never blocks on slow folders (network shares, huge OneDrive dirs).
/// Requests carry a generation; stale pending requests are skipped and stale
/// results are discarded, so rapid folder changes stay latest-wins.
pub struct ScanService {
    tx: Sender<(u64, PathBuf)>,
    pub rx: Receiver<ScanResult>,
    latest: Arc<AtomicU64>,
}

pub struct ScanResult {
    pub generation: u64,
    pub entries: Vec<MediaEntry>,
    pub initial_index: usize,
}

impl ScanService {
    pub fn new() -> Self {
        let (tx, req_rx) = unbounded::<(u64, PathBuf)>();
        let (res_tx, rx) = unbounded::<ScanResult>();
        let latest = Arc::new(AtomicU64::new(0));
        let latest_worker = latest.clone();
        thread::spawn(move || {
            while let Ok((generation, target)) = req_rx.recv() {
                if generation != latest_worker.load(AtomicOrdering::Acquire) {
                    continue;
                }
                let (entries, initial_index) = scan_target(&target);
                // Drop the result if a newer request superseded this scan
                // while it was running.
                if generation == latest_worker.load(AtomicOrdering::Acquire) {
                    let _ = res_tx.send(ScanResult {
                        generation,
                        entries,
                        initial_index,
                    });
                }
            }
        });
        Self { tx, rx, latest }
    }

    pub fn request(&self, generation: u64, target: PathBuf) {
        self.latest.store(generation, AtomicOrdering::Release);
        let _ = self.tx.send((generation, target));
    }
}

/// Fast single-pass directory scan for 10K+ files.
/// Returns `(entries, initial_index)`.
pub fn scan_target(target: &Path) -> (Vec<MediaEntry>, usize) {
    let (dir, selected_path) = if target.is_dir() {
        (target.to_path_buf(), None)
    } else if target.is_file() {
        let parent = target.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
        (parent, Some(target.to_path_buf()))
    } else {
        return (Vec::new(), 0);
    };

    let mut entries = Vec::with_capacity(2048);

    if let Ok(read_dir) = fs::read_dir(&dir) {
        for item in read_dir.flatten() {
            let path = item.path();
            // Avoid expensive extra stat calls when file_type is already available
            let is_file = item
                .file_type()
                .map(|ft| ft.is_file() || ft.is_symlink())
                .unwrap_or(false);
            if !is_file {
                continue;
            }
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            let Some(kind) = classify_extension(ext) else {
                continue;
            };
            let file_name = item.file_name().to_string_lossy().into_owned();
            let meta = item.metadata().ok();
            let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let modified_secs = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);

            entries.push(MediaEntry {
                path,
                file_name,
                kind,
                size_bytes,
                modified_secs,
            });
        }
    }

    // Natural sort (Explorer-style: IMG_2 before IMG_10)
    entries.sort_unstable_by(|a, b| natural_cmp(&a.file_name, &b.file_name));

    let initial_index = if let Some(sel) = selected_path {
        let sel_lower = sel.to_string_lossy().to_ascii_lowercase();
        entries
            .iter()
            .position(|e| e.path.to_string_lossy().to_ascii_lowercase() == sel_lower)
            .unwrap_or(0)
    } else {
        0
    };

    (entries, initial_index)
}

/// Zero-allocation natural string comparator (case-insensitive ASCII + numeric chunks).
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let mut i = 0;
    let mut j = 0;

    while i < ab.len() && j < bb.len() {
        let ca = ab[i];
        let cb = bb[j];

        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            // Skip leading zeros while tracking them for tie-break
            let i_start = i;
            let j_start = j;
            while i < ab.len() && ab[i] == b'0' {
                i += 1;
            }
            while j < bb.len() && bb[j] == b'0' {
                j += 1;
            }
            let i_num_start = i;
            let j_num_start = j;
            while i < ab.len() && ab[i].is_ascii_digit() {
                i += 1;
            }
            while j < bb.len() && bb[j].is_ascii_digit() {
                j += 1;
            }

            let len_a = i - i_num_start;
            let len_b = j - j_num_start;
            match len_a.cmp(&len_b) {
                Ordering::Equal => {
                    match ab[i_num_start..i].cmp(&bb[j_num_start..j]) {
                        Ordering::Equal => {
                            let zeros_a = i_num_start - i_start;
                            let zeros_b = j_num_start - j_start;
                            if zeros_a != zeros_b {
                                return zeros_a.cmp(&zeros_b);
                            }
                        }
                        other => return other,
                    }
                }
                other => return other,
            }
        } else {
            let la = ca.to_ascii_lowercase();
            let lb = cb.to_ascii_lowercase();
            if la != lb {
                return la.cmp(&lb);
            }
            i += 1;
            j += 1;
        }
    }

    ab.len().cmp(&bb.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_sort_orders_numbers_numerically() {
        let mut names = vec!["IMG_10.jpg", "img_2.jpg", "IMG_1.jpg", "IMG_02.jpg", "b.jpg"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            names,
            vec!["b.jpg", "IMG_1.jpg", "img_2.jpg", "IMG_02.jpg", "IMG_10.jpg"]
        );
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}
