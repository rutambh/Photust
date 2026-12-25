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
    /// True when produced by the low-priority neighbour prefetcher.
    pub prefetch: bool,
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
/// Only the photo actually navigated to runs here; neighbour prefetching has
/// its own lower-priority thread (see `PrefetchQueue`).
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

    fn is_wanted(&self, index: usize) -> bool {
        self.wanted_index.load(Ordering::Acquire) == index
    }
}

struct PrefetchState {
    /// Pending neighbour jobs in priority order (next photo, previous photo),
    /// each tagged with the plan generation it belongs to.
    jobs: std::collections::VecDeque<(u64, FullJob)>,
    /// Bumped whenever the current photo or folder changes, so a decode that
    /// was already in flight is dropped instead of polluting the LRU.
    generation: u64,
}

/// Latest-wins queue for the background neighbour prefetcher. Decoding runs
/// on its own low-priority thread, so a prefetch can NEVER delay the photo the
/// user actually navigated to (the main decoder is a separate thread).
struct PrefetchQueue {
    state: Mutex<PrefetchState>,
    cv: Condvar,
    decoding: std::sync::atomic::AtomicBool,
}

impl PrefetchQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(PrefetchState {
                jobs: std::collections::VecDeque::new(),
                generation: 0,
            }),
            cv: Condvar::new(),
            decoding: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Replace the pending prefetch plan with `jobs` (priority order) and
    /// invalidate any prefetch already decoding under the previous plan.
    fn plan(&self, jobs: Vec<FullJob>) {
        let mut st = self.state.lock().unwrap();
        st.generation = st.generation.wrapping_add(1);
        let generation = st.generation;
        st.jobs.clear();
        st.jobs.extend(jobs.into_iter().map(|job| (generation, job)));
        drop(st);
        self.cv.notify_all();
    }

    /// Drop pending jobs and reject any prefetch currently decoding.
    fn clear(&self) {
        let mut st = self.state.lock().unwrap();
        st.generation = st.generation.wrapping_add(1);
        st.jobs.clear();
        drop(st);
    }

    fn pop_next(&self) -> (u64, FullJob) {
        let mut st = self.state.lock().unwrap();
        loop {
            if let Some(item) = st.jobs.pop_front() {
                return item;
            }
            st = self.cv.wait(st).unwrap();
        }
    }

    fn is_current_generation(&self, generation: u64) -> bool {
        self.state.lock().unwrap().generation == generation
    }
}

enum ThumbRequest {
    Load { index: usize, entry: MediaEntry },
}

pub struct MediaCache {
    full_ram: LruCache<usize, Arc<DecodedImage>>,
    full_queue: Arc<FullQueue>,
    prefetch: Arc<PrefetchQueue>,
    /// Neighbour indexes whose prefetch failed in this folder session, so a
    /// broken file is not re-decoded on every plan. Cleared when indexes shift.
    prefetch_failed: ahash::AHashSet<usize>,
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
                        prefetch: false,
                    });
                }
            });
        }

        // Low-priority neighbour prefetch thread: decodes the next/previous
        // photos while the user pauses on the current one, so pressing an
        // arrow is an instant RAM-cache hit. It is a separate thread from the
        // main decoder, so navigation never queues behind a prefetch.
        let prefetch = Arc::new(PrefetchQueue::new());
        {
            let pq = prefetch.clone();
            let tx = full_res_tx.clone();
            let q = full_queue.clone();
            std::thread::Builder::new()
                .name("photust-prefetch".into())
                .spawn(move || {
                    #[cfg(windows)]
                    unsafe {
                        use windows::Win32::System::Threading::{
                            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                        };
                        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                    }
                    loop {
                        let (generation, job) = pq.pop_next();
                        // A newer plan superseded this job while it waited.
                        if !pq.is_current_generation(generation) {
                            continue;
                        }
                        // The main decoder is already on this photo; its own
                        // result will fill the cache.
                        if q.is_wanted(job.index) {
                            continue;
                        }
                        pq.decoding.store(true, Ordering::Release);
                        let result = decode_image_file(&job.path, job.max_dim);
                        pq.decoding.store(false, Ordering::Release);
                        // Deliver if the plan is still current, or if the user
                        // navigated to this very photo while it was decoding
                        // (the result is then a valid faster answer).
                        if pq.is_current_generation(generation) || q.is_wanted(job.index) {
                            let _ = tx.send(FullImageResult {
                                index: job.index,
                                path: job.path,
                                result,
                                prefetch: true,
                            });
                        }
                    }
                })
                .ok();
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
        let num_thumb_workers = (cores * 3 / 4).clamp(2, 6);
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
            // Current + one neighbour on each side. With 2320 px previews a
            // 64 MP photo is ~16 MB per frame, so this stays ~48 MB worst case
            // while making Next and Prev instant after a short idle pause.
            full_ram: LruCache::new(NonZeroUsize::new(3).unwrap()),
            full_queue,
            prefetch,
            prefetch_failed: ahash::AHashSet::new(),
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
        // A real (non-cached) navigation supersedes any neighbour prefetch.
        self.prefetch.clear();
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

    /// Queue neighbour photos (`next`, then `prev`, in that call order) to be
    /// decoded in the background at preview resolution. Cached, non-image and
    /// previously failed entries are skipped; an older plan is invalidated.
    pub fn plan_prefetch(&mut self, neighbors: &[(usize, MediaEntry)]) {
        let mut jobs = Vec::new();
        for (index, entry) in neighbors {
            if entry.kind != MediaKind::Image
                || self.prefetch_failed.contains(index)
                || self.full_ram.contains(index)
            {
                continue;
            }
            jobs.push(FullJob {
                index: *index,
                path: entry.path.clone(),
                max_dim: self.max_tex_dim,
            });
        }
        self.prefetch.plan(jobs);
    }

    pub fn clear_prefetch(&mut self) {
        self.prefetch.clear();
    }

    pub fn mark_prefetch_failed(&mut self, index: usize) {
        self.prefetch_failed.insert(index);
    }

    /// Re-decode `index` at its native resolution (lazy full-res on zoom).
    /// Used when the screen-space preview is upscaled past the decoded rung:
    /// the worker replaces the cached preview frame in place under the same
    /// index, so pan/zoom state is untouched when the result arrives.
    pub fn request_native(&mut self, index: usize, entry: &MediaEntry) {
        if entry.kind != MediaKind::Image {
            return;
        }
        self.prefetch.clear();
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
        self.prefetch.clear();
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
        self.prefetch.clear();
        self.prefetch_failed.clear();
        self.in_flight_thumb.clear();
    }

    /// After an entry is removed from the list, every index-keyed map is stale
    /// (indexes shift). Drop RAM frames and thumb bookkeeping; thumbnails for
    /// the shifted entries reload quickly from the on-disk cache, and any
    /// in-flight results are path-checked by the caller before use.
    pub fn invalidate_indexes(&mut self) {
        self.full_ram.clear();
        self.full_queue.clear();
        self.prefetch.clear();
        self.prefetch_failed.clear();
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

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_jpeg_entry(name: &str, px: u32) -> MediaEntry {
        let path = std::env::temp_dir().join(format!(
            "photust_cache_test_{}_{}.jpg",
            std::process::id(),
            name
        ));
        let img = image::RgbImage::from_pixel(px, px, image::Rgb([40, 120, 200]));
        let mut jpeg = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80);
        enc.encode(img.as_raw(), px, px, image::ExtendedColorType::Rgb8)
            .unwrap();
        std::fs::write(&path, &jpeg).unwrap();
        MediaEntry {
            path,
            file_name: format!("{name}.jpg"),
            kind: MediaKind::Image,
            size_bytes: jpeg.len() as u64,
            modified_secs: 0,
        }
    }

    #[test]
    fn prefetch_delivers_neighbors_in_priority_order() {
        let n1 = tiny_jpeg_entry("n1", 32);
        let n2 = tiny_jpeg_entry("n2", 48);
        let plan = vec![(7usize, n1.clone()), (8usize, n2.clone())];
        let mut cache = MediaCache::new(256);
        cache.plan_prefetch(&plan);

        let mut got = Vec::new();
        for _ in 0..2 {
            let msg = cache
                .full_rx
                .recv_timeout(std::time::Duration::from_secs(20))
                .expect("prefetch result");
            assert!(msg.prefetch);
            assert!(msg.result.is_ok());
            got.push((msg.index, msg.path.clone()));
        }
        assert_eq!(
            got,
            vec![(7, n1.path.clone()), (8, n2.path.clone())],
            "next photo is prefetched before the previous one"
        );

        // Cached entries are skipped by later plans.
        for (i, p) in got.iter() {
            let img = crate::decoder::decode_image_file(p, 256).unwrap();
            cache.insert_full(*i, img);
        }
        let t = std::time::Instant::now();
        cache.plan_prefetch(&plan);
        assert!(cache
            .full_rx
            .recv_timeout(std::time::Duration::from_millis(250))
            .is_err());
        assert!(t.elapsed().as_millis() < 2000);

        let _ = std::fs::remove_file(&n1.path);
        let _ = std::fs::remove_file(&n2.path);
    }
}
