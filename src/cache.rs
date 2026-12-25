use std::fs;
use std::hash::{Hash, Hasher};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use ahash::AHasher;
use crossbeam_channel::{bounded, Receiver, Sender};
use lru::LruCache;

use crate::decoder::{decode_image_file, decode_thumbnail_fast, DecodedImage};
use crate::scanner::{MediaEntry, MediaKind};

const THUMB_MAX_DIM: u32 = 96;

pub struct FullImageResult {
    pub index: usize,
    pub path: PathBuf,
    pub result: Result<DecodedImage, String>,
}

pub struct ThumbResult {
    pub index: usize,
    /// Echoed so the UI can drop results from a previous folder (index alone
    /// collides after a folder switch and would show the wrong thumbnail).
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

struct FullJob {
    index: usize,
    path: PathBuf,
    max_dim: u32,
}

/// Latest-wins single slot so rapid arrow presses NEVER queue stale work:
/// a new press overwrites the pending job before the one worker picks it up.
/// There is deliberately NO ±1 full-res prefetch anymore — with the cheaper
/// decoder, prefetch only stole CPU from the photo actually on screen and
/// held extra ~20 MB frames in RAM during navigation.
struct FullQueue {
    current: Mutex<Option<FullJob>>,
    cv: Condvar,
    /// Updated atomically on every arrow press so stale work is discarded.
    wanted_index: AtomicUsize,
    /// True while the worker is inside a decode. Thumb workers wait on this
    /// so a cold filmstrip burst can't starve the main preview's latency.
    decoding: std::sync::atomic::AtomicBool,
}

impl FullQueue {
    fn new() -> Self {
        Self {
            current: Mutex::new(None),
            cv: Condvar::new(),
            wanted_index: AtomicUsize::new(usize::MAX),
            decoding: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn set_current(&self, job: FullJob) {
        self.wanted_index.store(job.index, Ordering::Release);
        *self.current.lock().unwrap() = Some(job);
        self.cv.notify_all();
    }

    fn clear(&self) {
        self.wanted_index.store(usize::MAX, Ordering::Release);
        *self.current.lock().unwrap() = None;
    }

    fn pop_next(&self) -> FullJob {
        let mut cur = self.current.lock().unwrap();
        loop {
            if let Some(job) = cur.take() {
                return job;
            }
            cur = self.cv.wait(cur).unwrap();
        }
    }

    fn is_decoding(&self) -> bool {
        self.decoding.load(Ordering::Acquire)
    }
}

enum ThumbRequest {
    Load { index: usize, entry: MediaEntry },
}

pub struct MediaCache {
    full_ram: LruCache<usize, Arc<DecodedImage>>,
    full_queue: Arc<FullQueue>,
    pub full_rx: Receiver<FullImageResult>,
    thumb_tx: Sender<ThumbRequest>,
    pub thumb_rx: Receiver<ThumbResult>,
    in_flight_thumb: ahash::AHashSet<usize>,
    pending_thumbs: Arc<AtomicUsize>,
    max_tex_dim: u32,
}

impl MediaCache {
    pub fn new(max_tex_dim: u32) -> Self {
        let thumb_cache_dir = directories::ProjectDirs::from("com", "photust", "Photust")
            .map(|d| d.cache_dir().join("thumbs"));
        if let Some(ref dir) = thumb_cache_dir {
            let _ = fs::create_dir_all(dir);
            // Bound the on-disk thumbnail cache (audit fix: it grew forever).
            // Runs on its own thread so startup never waits on it.
            let prune_dir = dir.clone();
            std::thread::spawn(move || {
                const MAX_CACHED_THUMBS: usize = 2000;
                let Ok(rd) = fs::read_dir(&prune_dir) else {
                    return;
                };
                let mut files: Vec<(std::time::SystemTime, PathBuf)> = rd
                    .flatten()
                    .filter_map(|e| {
                        let t = e.metadata().ok()?.modified().ok()?;
                        Some((t, e.path()))
                    })
                    .collect();
                if files.len() <= MAX_CACHED_THUMBS {
                    return;
                }
                files.sort_by_key(|(t, _)| *t);
                for (_, p) in files.iter().take(files.len() - MAX_CACHED_THUMBS) {
                    let _ = fs::remove_file(p);
                }
            });
        }

        let full_queue = Arc::new(FullQueue::new());
        let (full_res_tx, full_rx) = bounded::<FullImageResult>(16);

        // Exactly ONE full-image decoder worker. Parallel workers only help
        // throughput, but during rapid navigation they just decode photos the
        // user already skipped past (each in-flight decode is uncancellable and
        // delays the current photo). One worker + latest-wins slot means the
        // worst case after any press is finishing the decode already running.
        {
            let q = full_queue.clone();
            let tx = full_res_tx.clone();
            std::thread::spawn(move || loop {
                let job = q.pop_next();
                // Drop stale jobs BEFORE spending CPU/disk decoding them!
                if job.index != q.wanted_index.load(Ordering::Acquire) {
                    continue;
                }
                q.decoding.store(true, Ordering::Release);
                let result = decode_image_file(&job.path, job.max_dim);
                q.decoding.store(false, Ordering::Release);

                // Only deliver if this is still the photo on screen.
                if job.index == q.wanted_index.load(Ordering::Acquire) {
                    let _ = tx.send(FullImageResult {
                        index: job.index,
                        path: job.path,
                        result,
                    });
                }
            });
        }

        let (thumb_tx, thumb_worker_rx) = bounded::<ThumbRequest>(256);
        let (thumb_res_tx, thumb_rx) = bounded::<ThumbResult>(256);
        let dir_clone = thumb_cache_dir.clone();

        // Filmstrip throughput matters on a cold folder, but each fallback
        // decode peaks at one native frame — scale workers with cores, cap 4.
        // Workers also wait while the main preview is decoding (see above).
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let num_thumb_workers = (cores / 2).clamp(2, 4);
        let pending_thumbs = Arc::new(AtomicUsize::new(0));
        for _ in 0..num_thumb_workers {
            let rx = thumb_worker_rx.clone();
            let tx = thumb_res_tx.clone();
            let cache_dir = dir_clone.clone();
            let pending = pending_thumbs.clone();
            let queue = full_queue.clone();
            std::thread::spawn(move || {
                while let Ok(ThumbRequest::Load { index, entry }) = rx.recv() {
                    if entry.kind == MediaKind::Image {
                        while queue.is_decoding() {
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                        if let Some((w, h, pixels)) =
                            load_or_build_thumb(&entry, cache_dir.as_deref())
                        {
                            let _ = tx.send(ThumbResult {
                                index,
                                path: entry.path.clone(),
                                width: w,
                                height: h,
                                pixels,
                            });
                        }
                    }
                    pending.fetch_sub(1, Ordering::AcqRel);
                }
            });
        }

        Self {
            // Current + previous photo only. A third frame (~20 MB at 2560px)
            // bought nothing once neighbor prefetch went away, and A→B→A
            // navigation stays instant with capacity 2.
            full_ram: LruCache::new(NonZeroUsize::new(2).unwrap()),
            full_queue,
            full_rx,
            thumb_tx,
            thumb_rx,
            in_flight_thumb: ahash::AHashSet::new(),
            pending_thumbs,
            max_tex_dim,
        }
    }

    pub fn get_full(&mut self, index: usize) -> Option<Arc<DecodedImage>> {
        self.full_ram.get(&index).cloned()
    }

    pub fn insert_full(&mut self, index: usize, img: DecodedImage) -> Arc<DecodedImage> {
        let arc = Arc::new(img);
        self.full_ram.put(index, arc.clone());
        arc
    }

    /// Immediately prioritize `index` and discard any previously queued stale photo.
    pub fn request_current(&mut self, index: usize, entry: &MediaEntry) {
        if entry.kind != MediaKind::Image {
            return;
        }
        self.full_queue.wanted_index.store(index, Ordering::Release);
        if self.full_ram.contains(&index) {
            return;
        }
        self.full_queue.set_current(FullJob {
            index,
            path: entry.path.clone(),
            max_dim: self.max_tex_dim,
        });
    }

    /// Re-decode `index` at its native resolution (lazy full-res on zoom).
    /// Used when the screen-space preview is upscaled past the decoded rung:
    /// the worker replaces the cached preview frame in place under the same
    /// index, so pan/zoom state is untouched when the result arrives.
    pub fn request_native(&mut self, index: usize, entry: &MediaEntry) {
        if entry.kind != MediaKind::Image {
            return;
        }
        self.full_queue.wanted_index.store(index, Ordering::Release);
        self.full_queue.set_current(FullJob {
            index,
            path: entry.path.clone(),
            max_dim: u32::MAX,
        });
    }

    /// Adaptive preview budget: longest edge in physical screen pixels
    /// (clamped by the caller). Takes effect for subsequent decodes; frames
    /// already in the LRU keep their current resolution.
    pub fn set_max_dim(&mut self, dim: u32) {
        self.max_tex_dim = dim;
    }

    /// Notify decoder that user switched to a video so stale image decodes stop immediately.
    pub fn clear_wanted_image(&self) {
        self.full_queue.clear();
    }

    pub fn request_thumb(&mut self, index: usize, entry: &MediaEntry) {
        if entry.kind != MediaKind::Image || self.in_flight_thumb.contains(&index) {
            return;
        }
        if self
            .thumb_tx
            .try_send(ThumbRequest::Load {
                index,
                entry: entry.clone(),
            })
            .is_ok()
        {
            self.in_flight_thumb.insert(index);
            self.pending_thumbs.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub fn has_pending_thumbs(&self) -> bool {
        self.pending_thumbs.load(Ordering::Acquire) > 0
    }

    pub fn mark_thumb_evicted(&mut self, index: usize) {
        self.in_flight_thumb.remove(&index);
    }

    pub fn clear_for_new_folder(&mut self) {
        self.full_ram.clear();
        self.full_queue.clear();
        self.in_flight_thumb.clear();
    }

    /// After an entry is removed from the list, every index-keyed map is stale
    /// (indexes shift). Drop RAM frames and thumb bookkeeping; thumbnails for
    /// the shifted entries reload quickly from the on-disk cache, and any
    /// in-flight results are path-checked by the caller before use.
    pub fn invalidate_indexes(&mut self) {
        self.full_ram.clear();
        self.full_queue.clear();
        self.in_flight_thumb.clear();
    }
}

fn thumb_cache_key(entry: &MediaEntry) -> String {
    let mut hasher = AHasher::default();
    entry.path.to_string_lossy().hash(&mut hasher);
    entry.size_bytes.hash(&mut hasher);
    entry.modified_secs.hash(&mut hasher);
    format!("{:016x}.phth", hasher.finish())
}

fn load_or_build_thumb(entry: &MediaEntry, cache_dir: Option<&Path>) -> Option<(u32, u32, Vec<u8>)> {
    let cache_path = cache_dir.map(|d| d.join(thumb_cache_key(entry)));
    if let Some(ref p) = cache_path {
        if let Ok(bytes) = fs::read(p) {
            if bytes.len() >= 8 {
                let w = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                let h = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
                let expected = 8 + (w as usize) * (h as usize) * 4;
                if bytes.len() == expected && w > 0 && h > 0 && w <= 160 && h <= 160 {
                    return Some((w, h, bytes[8..].to_vec()));
                }
            }
        }
    }

    let (w, h, pixels) = decode_thumbnail_fast(&entry.path, THUMB_MAX_DIM)?;

    if let Some(ref p) = cache_path {
        let mut out = Vec::with_capacity(8 + pixels.len());
        out.extend_from_slice(&w.to_le_bytes());
        out.extend_from_slice(&h.to_le_bytes());
        out.extend_from_slice(&pixels);
        let _ = fs::write(p, out);
    }

    Some((w, h, pixels))
}
