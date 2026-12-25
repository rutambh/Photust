use std::collections::HashMap;
use std::num::NonZeroIsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{
    Align2, Color32, ColorImage, FontId, Id, Key, Pos2, Rect, Rounding, Sense, Shape, Stroke,
    TextureHandle, TextureOptions, Vec2,
};
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle,
    RawWindowHandle, Win32WindowHandle, WindowHandle, WindowsDisplayHandle,
};

use crate::cache::MediaCache;
use crate::decoder::DecodedImage;
use crate::scanner::{format_bytes, MediaEntry, MediaKind, ScanResult, ScanService};
use crate::update::UpdateChecker;
use crate::video::{format_time_ms, VideoPlayer};
use crate::watcher::FolderWatcher;

const MIN_ZOOM: f32 = 0.15;
const MAX_ZOOM: f32 = 16.0;
const THUMB_W: f32 = 58.0;
const THUMB_H: f32 = 36.0;
const THUMB_GAP: f32 = 2.0;
const MAX_THUMB_TEXTURES: usize = 120;

struct HwndParent(isize);

impl HasWindowHandle for HwndParent {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let nz = NonZeroIsize::new(self.0).ok_or(HandleError::Unavailable)?;
        let handle = Win32WindowHandle::new(nz);
        Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::Win32(handle)) })
    }
}

impl HasDisplayHandle for HwndParent {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Ok(unsafe {
            DisplayHandle::borrow_raw(RawDisplayHandle::Windows(WindowsDisplayHandle::new()))
        })
    }
}

pub struct PhotustApp {
    entries: Vec<MediaEntry>,
    current: usize,

    cache: MediaCache,
    current_tex: Option<TextureHandle>,
    /// EXIF quarter-turns (3/6/8) baked into `current_tex`'s stored pixels;
    /// applied by rotating the draw mesh instead of a CPU copy in the decoder.
    current_gpu_rot: u8,
    current_img_size: (u32, u32),
    /// Set once a native-resolution re-decode was requested for the current
    /// photo (zoom past the decoded rung) so it isn't queued every frame.
    fullres_requested: bool,
    current_load_err: Option<String>,
    loading_index: Option<usize>,
    /// Current photo index for which a neighbour prefetch plan was issued.
    prefetch_plan_for: Option<usize>,
    /// When the current photo last became visible; prefetch waits a short
    /// idle pause after this so rapid arrow-holding never starts prefetch work.
    ready_at: Instant,
    /// True while a lazy native-resolution decode is running; no prefetch then.
    native_pending: bool,
    /// Transient user-visible message (e.g. a failed Delete). Rendered as an
    /// overlay ABOVE the photo so a failure is never mistaken for "nothing
    /// happened" — earlier such errors were hidden behind the image.
    notice: Option<(String, std::time::Instant)>,

    // Captured darkened desktop backdrop (exact Picasa see-through look!)
    pending_backdrop: Option<(u32, u32, Vec<u8>)>,
    backdrop_tex: Option<TextureHandle>,

    // Bounded GPU thumbnail cache
    thumb_tex: HashMap<usize, TextureHandle>,

    // Video player (autoplays on open & arrow navigation; Space pauses/resumes)
    video: VideoPlayer,
    video_tex: Option<TextureHandle>,
    /// The `Arc<ColorImage>` last handed to egui for the video texture; kept so
    /// its pixel Vec can be reused in place once egui releases the old frame.
    video_img: Option<Arc<ColorImage>>,

    // View transform
    zoom: f32,
    pan: Vec2,
    rotation_steps: u8,
    is_one_to_one: bool,

    // UI state
    show_filmstrip: bool,
    hwnd_raw: isize,

    // Async folder scanning + live watcher + focus refresh
    scan: ScanService,
    scan_generation: u64,
    scanning: bool,
    scan_is_refresh: bool,
    refresh_pending: bool,
    folder_path: Option<PathBuf>,
    was_focused: bool,
    last_folder_change: Instant,
    watcher: FolderWatcher,
    /// A filesystem change was reported and still needs a refresh scan (kept
    /// true while a scan is already in flight so events are never lost).
    watch_dirty: bool,

    // Background update check (GitHub manifest, silently ignored on failure)
    updates: UpdateChecker,
    update_available: Option<String>,
}

impl PhotustApp {
    pub fn new(
        initial_target: Option<PathBuf>,
        backdrop: Option<(u32, u32, Vec<u8>)>,
    ) -> Self {
        let mut app = Self {
            entries: Vec::new(),
            current: 0,
            // Preview budget: adaptive to the screen's physical longest edge
            // (2560..=3840, updated each frame in `update`); 2560 is the
            // starting point so the first photo never needs a native 50 MB
            // frame on an ordinary display.
            cache: MediaCache::new(2560),
            current_tex: None,
            current_gpu_rot: 0,
            current_img_size: (0, 0),
            fullres_requested: false,
            current_load_err: None,
            loading_index: None,
            prefetch_plan_for: None,
            ready_at: Instant::now(),
            native_pending: false,
            notice: None,
            pending_backdrop: backdrop,
            backdrop_tex: None,
            thumb_tex: HashMap::new(),
            video: VideoPlayer::new(),
            video_tex: None,
            video_img: None,
            zoom: 1.0,
            pan: Vec2::ZERO,
            rotation_steps: 0,
            is_one_to_one: false,
            show_filmstrip: true,
            hwnd_raw: 0,
            scan: ScanService::new(),
            scan_generation: 0,
            scanning: false,
            scan_is_refresh: false,
            refresh_pending: false,
            folder_path: None,
            was_focused: false,
            last_folder_change: Instant::now(),
            watcher: FolderWatcher::new(),
            watch_dirty: false,
            updates: UpdateChecker::new(),
            update_available: None,
        };

        if let Some(target) = initial_target {
            app.open_target(target);
        } else if let Some(user_dirs) = directories::UserDirs::new() {
            if let Some(pics) = user_dirs.picture_dir() {
                if pics.exists() {
                    app.open_target(pics.to_path_buf());
                }
            }
        }

        app
    }

    fn open_target(&mut self, target: PathBuf) {
        // Directory used for the refresh-on-focus watcher substitute.
        self.folder_path = if target.is_dir() {
            Some(target.clone())
        } else if target.is_file() {
            target.parent().map(|p| p.to_path_buf())
        } else {
            None
        };

        self.video.stop();
        self.video.current_path = None;
        self.video_tex = None;
        self.video_img = None;
        // Watch the new folder for filesystem changes (live refresh while
        // focused); unwatch when there is no folder to watch.
        match &self.folder_path {
            Some(folder) => self.watcher.watch(folder),
            None => self.watcher.unwatch(),
        }
        self.watch_dirty = false;
        self.cache.clear_for_new_folder();
        self.prefetch_plan_for = None;
        self.native_pending = false;
        self.thumb_tex.clear();
        self.current_tex = None;
        self.current_gpu_rot = 0;
        self.current_img_size = (0, 0);
        self.fullres_requested = false;
        self.current_load_err = None;
        // Also reset here: an empty folder must not inherit a pending state
        // from the previous one (that kept the UI repainting every 16 ms).
        self.loading_index = None;
        self.notice = None;
        self.entries = Vec::new();
        self.current = 0;
        self.reset_view();

        // Scan on a worker thread: first paint is immediate even for huge or
        // slow (network/OneDrive) folders.
        self.scan_is_refresh = false;
        self.refresh_pending = false;
        self.scanning = true;
        self.scan_generation += 1;
        self.last_folder_change = Instant::now();
        self.scan.request(self.scan_generation, target);
    }

    /// Bump the scan generation so an in-flight refresh result is dropped
    /// (e.g. after a local delete, which the older scan didn't know about).
    fn cancel_pending_refresh(&mut self) {
        if self.refresh_pending {
            self.refresh_pending = false;
            self.scan_generation += 1;
        }
    }

    /// Drain completed background scans. Opening a folder replaces the list;
    /// refresh scans reconcile in place without flicker.
    fn poll_scan_results(&mut self) {
        while let Ok(res) = self.scan.rx.try_recv() {
            if res.generation != self.scan_generation {
                continue;
            }
            if self.scan_is_refresh {
                self.scan_is_refresh = false;
                self.refresh_pending = false;
                self.apply_refresh(res);
            } else {
                self.scanning = false;
                self.entries = res.entries;
                if self.entries.is_empty() {
                    self.current = 0;
                    continue;
                }
                self.current = res.initial_index.min(self.entries.len() - 1);
                self.reset_view();
                self.load_current();
            }
        }
    }

    fn apply_refresh(&mut self, res: ScanResult) {
        // Identical listing (the common case): keep every cache, texture and
        // playback untouched.
        if res.entries == self.entries {
            return;
        }
        let old_current = self.entries.get(self.current).cloned();
        let current_path = old_current.as_ref().map(|e| e.path.clone());
        self.cache.invalidate_indexes();
        self.prefetch_plan_for = None;
        self.native_pending = false;
        self.thumb_tex.clear();
        self.loading_index = None;
        self.current_load_err = None;
        self.entries = res.entries;

        if self.entries.is_empty() {
            self.video.stop();
            self.video.current_path = None;
            self.video_tex = None;
        self.video_img = None;
            self.current_tex = None;
            self.current_gpu_rot = 0;
            self.current_img_size = (0, 0);
            self.current = 0;
            self.reset_view();
            return;
        }

        if let Some(idx) = current_path.and_then(|p| self.entries.iter().position(|e| e.path == p)) {
            // The photo on screen still exists — keep it (anchored by path,
            // not by index, so inserted/deleted neighbours don't swap it).
            let entry = self.entries[idx].clone();
            let file_changed = old_current
                .as_ref()
                .map(|old| {
                    old.size_bytes != entry.size_bytes || old.modified_secs != entry.modified_secs
                })
                .unwrap_or(true);
            self.current = idx;
            match entry.kind {
                MediaKind::Image if file_changed || self.current_tex.is_none() => {
                    // Never keep stale pixels: either the file was replaced/
                    // edited, or it was still decoding when the refresh
                    // invalidated the queues. Decode it fresh.
                    self.current_tex = None;
                    self.current_gpu_rot = 0;
                    self.current_img_size = (0, 0);
                    self.fullres_requested = false;
                    self.reset_view();
                    self.loading_index = Some(idx);
                    self.cache.request_current(idx, &entry);
                }
                MediaKind::Image => {
                    self.loading_index = None;
                }
                MediaKind::Video => {
                    if file_changed
                        || self.video.current_path.as_deref() != Some(entry.path.as_path())
                    {
                        self.video.stop();
                        self.video_tex = None;
        self.video_img = None;
                        self.video.select_and_autoplay(&entry.path);
                    }
                    self.loading_index = None;
                }
            }
        } else {
            // The photo on screen was removed/renamed outside Photust: show
            // the item now occupying this position.
            self.current = self.current.min(self.entries.len() - 1);
            self.current_tex = None;
            self.video_tex = None;
        self.video_img = None;
            self.load_current();
        }
    }

    fn open_dialog(&mut self) {
        let mut dialog = rfd::FileDialog::new().add_filter(
            "Media Files",
            &[
                "jpg", "jpeg", "png", "webp", "bmp", "gif", "tif", "tiff", "cr2", "cr3",
                "nef", "arw", "dng", "heic", "heif", "heics", "heifs", "avif", "mp4", "mkv",
                "avi", "mov", "wmv", "webm", "m4v", "ts", "mts", "m2ts", "flv", "hevc", "h265",
                "265", "3gp", "3g2", "vob",
            ],
        );
        let parent = HwndParent(self.hwnd_raw);
        if self.hwnd_raw != 0 {
            dialog = dialog.set_parent(&parent);
        }
        if let Some(path) = dialog.pick_file() {
            self.open_target(path);
        }
    }

    fn reset_view(&mut self) {
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        self.rotation_steps = 0;
        self.is_one_to_one = false;
    }

    fn load_current(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        let idx = self.current;
        let entry = self.entries[idx].clone();
        self.reset_view();
        self.fullres_requested = false;
        self.current_load_err = None;
        self.prefetch_plan_for = None;
        self.native_pending = false;

        match entry.kind {
            MediaKind::Image => {
                self.video.stop();
                self.video_tex = None;
        self.video_img = None;
                self.current_tex = None;
                self.current_img_size = (0, 0);
                self.loading_index = Some(idx);
                self.current_gpu_rot = 0;
                self.cache.request_current(idx, &entry);
            }
            MediaKind::Video => {
                self.cache.clear_wanted_image();
                self.loading_index = None;
                self.current_tex = None;
                self.video_tex = None;
        self.video_img = None;
                self.video.select_and_autoplay(&entry.path);
            }
        }
    }

    fn navigate(&mut self, delta: isize, ctx: &egui::Context) {
        if self.entries.is_empty() {
            return;
        }
        let len = self.entries.len() as isize;
        let next = (self.current as isize + delta).rem_euclid(len) as usize;
        if next == self.current {
            return;
        }
        self.current = next;
        let entry = self.entries[next].clone();
        self.reset_view();
        self.fullres_requested = false;
        self.current_load_err = None;
        self.prefetch_plan_for = None;
        self.native_pending = false;
        // The old photo's neighbour plan may be prefetching the photo two
        // steps away; drop it (and any in-flight result) before navigating.
        self.cache.clear_prefetch();

        match entry.kind {
            MediaKind::Image => {
                self.video.stop();
                self.video_tex = None;
        self.video_img = None;
                if let Some(img) = self.cache.get_full(next) {
                    self.upload_current_texture(ctx, &img);
                    self.loading_index = None;
                } else {
                    // NEVER show the previous photo! Clear immediately so main preview
                    // ALWAYS matches the filmstrip selection (shows instant thumb if ready).
                    self.current_tex = None;
                    self.current_gpu_rot = 0;
                    self.current_img_size = (0, 0);
                    self.loading_index = Some(next);
                    self.cache.request_current(next, &entry);
                }
            }
            MediaKind::Video => {
                self.cache.clear_wanted_image();
                self.loading_index = None;
                self.current_tex = None;
                self.video_tex = None;
        self.video_img = None;
                self.video.select_and_autoplay(&entry.path);
            }
        }
    }

    /// After the current photo is visible and the user pauses briefly, ask
    /// the background prefetcher for its neighbours (next first, then prev)
    /// so pressing an arrow is an instant RAM-cache hit. Debounced by a short
    /// idle pause so holding an arrow key never starts prefetch work that
    /// competes with the main decoder.
    fn maybe_schedule_prefetch(&mut self, ctx: &egui::Context) {
        const PREFETCH_IDLE: Duration = Duration::from_millis(140);

        if self.entries.is_empty()
            || self.native_pending
            || self.current_tex.is_none()
            || self.entries[self.current].kind != MediaKind::Image
        {
            return;
        }
        if self.prefetch_plan_for == Some(self.current) {
            return;
        }
        // Let the visible filmstrip thumbnails finish first on a cold folder:
        // prefetching neighbours is invisible work and must not steal CPU/disk
        // from thumbnails the user is waiting to see.
        if self.cache.has_pending_thumbs() {
            ctx.request_repaint_after(Duration::from_millis(40));
            return;
        }
        let idle = self.ready_at.elapsed();
        if idle < PREFETCH_IDLE {
            ctx.request_repaint_after(PREFETCH_IDLE - idle);
            return;
        }
        let len = self.entries.len();
        self.prefetch_plan_for = Some(self.current);
        if len < 2 {
            self.cache.clear_prefetch();
            return;
        }
        let next = (self.current + 1) % len;
        let prev = (self.current + len - 1) % len;
        let mut want = vec![next];
        if prev != next {
            want.push(prev);
        }
        let neighbors: Vec<(usize, MediaEntry)> = want
            .into_iter()
            .filter_map(|i| self.entries.get(i).map(|e| (i, e.clone())))
            .collect();
        self.cache.plan_prefetch(&neighbors);
    }

    /// Delete the photo/video on screen.
    /// `permanent == false` (Delete key / trash button): Recycle Bin, like
    /// Explorer. `permanent == true` (Shift+Delete): erased for good.
    /// On success the next item (or previous, if the last was deleted) shows;
    /// when the folder becomes empty the empty state appears.
    fn delete_current(&mut self, permanent: bool) {
        let Some(entry) = self.entries.get(self.current).cloned() else {
            return;
        };
        // An in-flight refresh scanned before this delete; drop its result so
        // the deleted file cannot reappear in the list.
        self.cancel_pending_refresh();

        // Release any handle on the file first (video player especially) so
        // Windows lets us remove it, and cancel queued decodes of it.
        if self.video.current_path.as_deref() == Some(entry.path.as_path()) {
            self.video.stop();
            self.video.current_path = None;
        }
        self.cache.clear_wanted_image();

        let result = if permanent {
            crate::platform::delete_permanent(&entry.path)
        } else {
            crate::platform::recycle_file(&entry.path)
        };
        if let Err(e) = result {
            self.notice = Some((
                format!("Could not delete \"{}\" — {}", entry.file_name, e),
                std::time::Instant::now(),
            ));
            return;
        }
        self.notice = None;

        // Indexes shift after removal — every index-keyed map must go.
        self.thumb_tex.clear();
        self.cache.invalidate_indexes();
        self.prefetch_plan_for = None;
        self.native_pending = false;
        self.entries.remove(self.current);
        self.current_tex = None;
        self.video_tex = None;
        self.video_img = None;
        self.current_gpu_rot = 0;
        self.current_img_size = (0, 0);
        self.fullres_requested = false;
        self.current_load_err = None;
        self.loading_index = None;

        if self.entries.is_empty() {
            self.current = 0;
            return;
        }
        if self.current >= self.entries.len() {
            self.current = self.entries.len() - 1;
        }
        self.load_current();
    }

    fn upload_current_texture(&mut self, ctx: &egui::Context, img: &DecodedImage) {
        self.current_img_size = (img.orig_width, img.orig_height);
        self.current_gpu_rot = img.gpu_rot;
        self.ready_at = Instant::now();
        // Zero-copy upload: `DecodedImage` already holds its pixels as an
        // `Arc<ColorImage>`, which is exactly what egui's `ImageData::Color`
        // wants. Reuse the GL texture via `set` instead of allocating a new
        // one for every photo (keeps one TextureId alive, avoids texture
        // churn/fragmentation, and drops the extra full-size RGBA copy).
        let image = img.image.clone();
        if let Some(ref mut tex) = self.current_tex {
            tex.set(image, TextureOptions::LINEAR);
        } else {
            self.current_tex = Some(ctx.load_texture("current_photo", image, TextureOptions::LINEAR));
        }
    }

    fn close_now(&mut self, ctx: &egui::Context) {
        self.video.stop();
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn evict_far_thumbs(&mut self) {
        if self.thumb_tex.len() <= MAX_THUMB_TEXTURES {
            return;
        }
        let cur = self.current;
        let mut keys: Vec<(usize, usize)> = self
            .thumb_tex
            .keys()
            .map(|&k| (k.abs_diff(cur), k))
            .collect();
        keys.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        let drop_count = self.thumb_tex.len() - MAX_THUMB_TEXTURES;
        for (_, k) in keys.into_iter().take(drop_count) {
            self.thumb_tex.remove(&k);
            self.cache.mark_thumb_evicted(k);
        }
    }

    fn poll_background_results(&mut self, ctx: &egui::Context) {
        if let Some((bw, bh, pixels)) = self.pending_backdrop.take() {
            let color_img =
                ColorImage::from_rgba_unmultiplied([bw as usize, bh as usize], &pixels);
            self.backdrop_tex = Some(ctx.load_texture(
                "desktop_backdrop",
                color_img,
                TextureOptions::LINEAR,
            ));
        }

        self.video.poll_init();

        while let Ok(msg) = self.cache.full_rx.try_recv() {
            match msg.result {
                Ok(img) => {
                    // Path check drops decodes that finish after a folder switch:
                    // the index alone would alias onto an unrelated new photo.
                    let path_matches = self
                        .entries
                        .get(msg.index)
                        .map(|e| e.path == msg.path)
                        .unwrap_or(false);
                    if !path_matches {
                        continue;
                    }
                    let is_current = msg.index == self.current;
                    if msg.prefetch && !is_current {
                        // Only keep prefetch results for a current neighbour;
                        // anything else was superseded by navigation.
                        let len = self.entries.len();
                        let is_neighbor = len >= 2
                            && (msg.index == (self.current + 1) % len
                                || msg.index == (self.current + len - 1) % len);
                        if !is_neighbor {
                            continue;
                        }
                    }
                    let arc = self.cache.insert_full(msg.index, img);
                    if is_current {
                        self.upload_current_texture(ctx, &arc);
                        self.loading_index = None;
                        self.current_load_err = None;
                        self.native_pending = false;
                    }
                }
                Err(err) => {
                    // Path check too: a stale failure from the old folder must
                    // not mark an unrelated photo at the same index as broken.
                    let path_matches = self
                        .entries
                        .get(msg.index)
                        .map(|e| e.path == msg.path)
                        .unwrap_or(false);
                    if !path_matches {
                        continue;
                    }
                    if msg.prefetch {
                        // Remember the failure so the neighbour isn't retried
                        // on every prefetch plan; navigating there decodes it
                        // through the main worker and reports the error.
                        self.cache.mark_prefetch_failed(msg.index);
                        continue;
                    }
                    if msg.index == self.current {
                        self.current_load_err = Some(err);
                        self.loading_index = None;
                        self.native_pending = false;
                    }
                }
            }
        }

        if self.loading_index == Some(self.current) && self.current_tex.is_none() {
            if let Some(img) = self.cache.get_full(self.current) {
                self.upload_current_texture(ctx, &img);
                self.loading_index = None;
            }
        }

        let mut uploaded = 0;
        while uploaded < 48 {
            let Ok(thumb) = self.cache.thumb_rx.try_recv() else {
                break;
            };
            // Drop thumbs decoded for a previous folder (same index, old path).
            let path_matches = self
                .entries
                .get(thumb.index)
                .map(|e| e.path == thumb.path)
                .unwrap_or(false);
            if !path_matches {
                continue;
            }
            let color_img = ColorImage::from_rgba_unmultiplied(
                [thumb.width as usize, thumb.height as usize],
                &thumb.pixels,
            );
            let tex = ctx.load_texture(
                format!("thumb_{}", thumb.index),
                color_img,
                TextureOptions::LINEAR,
            );
            self.thumb_tex.insert(thumb.index, tex);
            uploaded += 1;
        }
        if uploaded > 0 {
            self.evict_far_thumbs();
        }

        if let Some((vw, vh, pixels)) = self.video.take_frame() {
            // Zero-copy handoff: libvlc wrote straight into this `Color32`
            // buffer, so no RGBA->premultiply conversion pass is needed.
            // Reuse the previous `Arc<ColorImage>`'s pixel Vec once egui has
            // dropped its reference (after the GPU upload) and give that old
            // Vec back to libvlc — steady state has no allocation per frame.
            let size = [vw as usize, vh as usize];
            let mut pixels = Some(pixels);
            let color_img = if let Some(mut arc) = self.video_img.take() {
                if arc.size == size {
                    if let Some(img) = Arc::get_mut(&mut arc) {
                        let old = std::mem::replace(&mut img.pixels, pixels.take().unwrap());
                        self.video.recycle_frame(old);
                        arc
                    } else {
                        Arc::new(ColorImage {
                            size,
                            pixels: pixels.take().unwrap(),
                        })
                    }
                } else {
                    Arc::new(ColorImage {
                        size,
                        pixels: pixels.take().unwrap(),
                    })
                }
            } else {
                Arc::new(ColorImage {
                    size,
                    pixels: pixels.take().unwrap(),
                })
            };
            if let Some(ref mut tex) = self.video_tex {
                tex.set(color_img.clone(), TextureOptions::LINEAR);
            } else {
                self.video_tex = Some(ctx.load_texture(
                    "video_frame",
                    color_img.clone(),
                    TextureOptions::LINEAR,
                ));
            }
            self.video_img = Some(color_img);
        }
    }

    fn capture_hwnd_once(&mut self, frame: &eframe::Frame) {
        if self.hwnd_raw != 0 {
            return;
        }
        if let Ok(wh) = frame.window_handle() {
            if let RawWindowHandle::Win32(h) = wh.as_raw() {
                self.hwnd_raw = h.hwnd.get();
            }
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context, viewport_rect: Rect) {
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if let Some(file) = dropped.into_iter().next() {
            if let Some(path) = file.path {
                self.open_target(path);
            }
        }

        let (esc, left, right, up, down, space, key_r, key_f, key_o, scroll_y, pointer_pos) =
            ctx.input(|i| {
                (
                    i.key_pressed(Key::Escape),
                    i.key_pressed(Key::ArrowLeft),
                    i.key_pressed(Key::ArrowRight),
                    i.key_pressed(Key::ArrowUp),
                    i.key_pressed(Key::ArrowDown),
                    i.key_pressed(Key::Space),
                    i.key_pressed(Key::R),
                    i.key_pressed(Key::F),
                    i.key_pressed(Key::O),
                    i.smooth_scroll_delta.y,
                    i.pointer.hover_pos(),
                )
            });

        if esc {
            self.close_now(ctx);
            return;
        }
        // Delete key: read modifiers from the raw key *event*, not end-of-frame
        // state — if Shift is released in the same frame batch, frame-level
        // modifiers wrongly read "no shift" and Shift+Delete would recycle
        // instead of erasing permanently.
        let delete_pressed = ctx.input(|i| {
            i.events
                .iter()
                .find_map(|e| match e {
                    egui::Event::Key {
                        key: Key::Delete,
                        pressed: true,
                        modifiers,
                        ..
                    } => Some(modifiers.shift),
                    _ => None,
                })
                // Fallback if no per-event record: frame-level key state.
                .or_else(|| {
                    if i.key_pressed(Key::Delete) {
                        Some(i.modifiers.shift)
                    } else {
                        None
                    }
                })
        });
        if let Some(shift) = delete_pressed {
            self.delete_current(shift);
            return;
        }
        if left {
            self.navigate(-1, ctx);
        }
        if right {
            self.navigate(1, ctx);
        }
        if key_r {
            self.rotation_steps = (self.rotation_steps + 1) % 4;
        }
        if key_f {
            self.show_filmstrip = !self.show_filmstrip;
        }
        if key_o {
            self.open_dialog();
        }
        if space {
            if let Some(entry) = self.entries.get(self.current) {
                if entry.kind == MediaKind::Video {
                    self.video.toggle_play_pause();
                } else {
                    self.toggle_one_to_one(viewport_rect);
                }
            }
        }
        if up {
            self.zoom_by(1.2, None, viewport_rect);
        }
        if down {
            self.zoom_by(1.0 / 1.2, None, viewport_rect);
        }
        if scroll_y.abs() > 0.1 {
            let factor = (1.003_f32).powf(scroll_y).clamp(0.75, 1.35);
            self.zoom_by(factor, pointer_pos, viewport_rect);
        }
    }

    fn zoom_by(&mut self, factor: f32, anchor: Option<Pos2>, viewport: Rect) {
        let old_zoom = self.zoom;
        let new_zoom = (old_zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        if (new_zoom - old_zoom).abs() < 1e-4 {
            return;
        }
        if let Some(pos) = anchor {
            let center = viewport.center() + self.pan;
            let rel = pos - center;
            let ratio = new_zoom / old_zoom;
            self.pan -= rel * (ratio - 1.0);
        }
        self.zoom = new_zoom;
        self.is_one_to_one = false;
        if self.zoom <= 1.01 && self.zoom >= 0.99 {
            self.pan = Vec2::ZERO;
        }
    }

    fn toggle_one_to_one(&mut self, viewport: Rect) {
        if self.is_one_to_one || self.zoom > 1.05 {
            self.zoom = 1.0;
            self.pan = Vec2::ZERO;
            self.is_one_to_one = false;
        } else if self.current_img_size.0 > 0 && self.current_img_size.1 > 0 {
            let fit = fit_size(
                self.current_img_size.0 as f32,
                self.current_img_size.1 as f32,
                viewport.width() * 0.98,
                viewport.height() * 0.98,
            );
            self.zoom = (self.current_img_size.0 as f32 / fit.x).clamp(1.0, MAX_ZOOM);
            self.pan = Vec2::ZERO;
            self.is_one_to_one = true;
        }
    }
}

impl eframe::App for PhotustApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.05, 0.05, 0.06, 1.0]
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.capture_hwnd_once(frame);
        let screen_rect = ctx.screen_rect();

        // Adaptive preview budget: the current screen's longest edge in
        // *physical* pixels, clamped to 2560..=3840. A 1080p or 1440p display
        // keeps the fast 2048 rung (≈13 MB); a 4K display asks for 3840 and
        // gets the native 4096 rung for 12 MP photos (sharp 1:1), while 5K/8K
        // panels never push per-frame RAM past a 3840-wide buffer.
        let phys_long = (screen_rect.width().max(screen_rect.height()) * ctx.pixels_per_point())
            .round() as u32;
        self.cache.set_max_dim(phys_long.clamp(2560, 3840));

        self.poll_scan_results();
        self.poll_background_results(ctx);

        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
        // Live folder watching: the watcher thread reports filesystem changes
        // (already debounced ~350 ms). A single refresh scan runs once nothing
        // else is scanning; events arriving mid-scan are kept in `watch_dirty`
        // and picked up as soon as the current scan finishes. Regaining focus
        // still triggers a scan as a fallback for network shares, which don't
        // reliably deliver change notifications.
        let any_watch_event = self.watcher.changed_rx.try_iter().count() > 0;
        if any_watch_event {
            self.watch_dirty = true;
        }
        let watched_change_ready = self.watch_dirty
            && self.last_folder_change.elapsed() > Duration::from_millis(250);
        let focus_refresh = focused
            && !self.was_focused
            && self.last_folder_change.elapsed() > Duration::from_millis(1500);
        if (watched_change_ready || focus_refresh) && !self.scanning && !self.refresh_pending {
            if let Some(folder) = self.folder_path.clone() {
                self.watch_dirty = false;
                self.scan_generation += 1;
                self.scan_is_refresh = true;
                self.refresh_pending = true;
                self.scan.request(self.scan_generation, folder);
            }
        }
        self.was_focused = focused;

        // One-shot update check result (silently ignored when offline).
        if self.update_available.is_none() {
            self.update_available = self.updates.poll();
        }

        // Live folder refresh: when a refresh scan is due, wake the UI until
        // its result/notice has been handled.
        if self.scanning || self.refresh_pending {
            ctx.request_repaint_after(Duration::from_millis(16));
        }

        // CRITICAL FIX: Keep waking up until BOTH the sharp full-res photo AND all visible
        // thumbnails have arrived! Otherwise egui sleeps and leaves blurry preview / grey boxes.
        if self.loading_index.is_some() || self.cache.has_pending_thumbs() {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }

        if self.video.is_playing || (self.video.pending_autoplay && self.video.is_initializing()) {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }

        // Compact Picasa bottom layout: caption (20px) + thin filmstrip (42px) + slim toolbar (36px)
        let bottom_reserve = if self.show_filmstrip && !self.entries.is_empty() {
            98.0
        } else {
            58.0
        };
        let stage_rect = Rect::from_min_max(
            Pos2::new(screen_rect.left() + 8.0, screen_rect.top() + 8.0),
            Pos2::new(screen_rect.right() - 8.0, screen_rect.bottom() - bottom_reserve),
        );

        self.handle_shortcuts(ctx, stage_rect);
        self.maybe_schedule_prefetch(ctx);

        // Draw captured darkened desktop backdrop (exact Picasa see-through look!)
        let bg_painter = ctx.layer_painter(egui::LayerId::background());
        if let Some(ref btex) = self.backdrop_tex {
            bg_painter.image(
                btex.id(),
                screen_rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        } else {
            bg_painter.rect_filled(screen_rect, Rounding::ZERO, Color32::from_rgb(14, 15, 18));
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none())
            .show(ctx, |ui| {
                // Subtle top-right close X (just like Picasa!)
                self.draw_corner_close(ui, screen_rect, ctx);

                if self.entries.is_empty() {
                    self.draw_empty_state(ui, stage_rect);
                } else {
                    match self.entries[self.current].kind {
                        MediaKind::Image => self.draw_image_stage(ui, stage_rect, ctx),
                        MediaKind::Video => self.draw_video_stage(ui, stage_rect),
                    }
                    // Centered caption right below photo (exact Picasa style!)
                    self.draw_caption(ui, screen_rect, bottom_reserve);
                }

                // Slim edge-to-edge filmstrip + classic Picasa vector toolbar
                self.draw_bottom_chrome(ui, screen_rect, ctx);
                self.draw_notices(ui, screen_rect, ctx);
                self.draw_update_hint(ui, screen_rect);

                // Small unobtrusive version tag (bottom-left): makes it
                // obvious when a stale installed copy is being launched.
                ui.painter().text(
                    Pos2::new(screen_rect.left() + 12.0, screen_rect.bottom() - 10.0),
                    Align2::LEFT_CENTER,
                    concat!("Photust v", env!("CARGO_PKG_VERSION")),
                    FontId::proportional(10.0),
                    Color32::from_rgba_unmultiplied(220, 228, 240, 110),
                );
            });
    }
}

impl PhotustApp {
    fn draw_corner_close(&mut self, ui: &mut egui::Ui, screen_rect: Rect, ctx: &egui::Context) {
        let r = Rect::from_min_size(
            Pos2::new(screen_rect.right() - 34.0, screen_rect.top() + 8.0),
            Vec2::new(26.0, 26.0),
        );
        let resp = ui.interact(r, Id::new("corner_close_btn"), Sense::click());
        let col = if resp.hovered() {
            ui.painter()
                .rect_filled(r, Rounding::same(4.0), Color32::from_rgba_unmultiplied(220, 60, 60, 210));
            Color32::WHITE
        } else {
            Color32::from_rgba_unmultiplied(230, 235, 240, 145)
        };
        draw_cross_icon(ui.painter(), r.center(), 5.5, Stroke::new(1.6_f32, col));
        if resp.clicked() {
            self.close_now(ctx);
        }
    }

    fn draw_caption(&self, ui: &mut egui::Ui, screen_rect: Rect, bottom_reserve: f32) {
        if let Some(entry) = self.entries.get(self.current) {
            let text = if entry.kind == MediaKind::Image && self.current_img_size.0 > 0 {
                format!(
                    "{} ({} × {})",
                    entry.file_name, self.current_img_size.0, self.current_img_size.1
                )
            } else {
                format!("{} ({})", entry.file_name, format_bytes(entry.size_bytes))
            };
            let y = screen_rect.bottom() - bottom_reserve + 10.0;
            // Subtle shadow for crisp legibility over any desktop background
            ui.painter().text(
                Pos2::new(screen_rect.center().x + 1.0, y + 1.0),
                Align2::CENTER_CENTER,
                &text,
                FontId::proportional(11.5),
                Color32::from_rgba_unmultiplied(0, 0, 0, 220),
            );
            ui.painter().text(
                Pos2::new(screen_rect.center().x, y),
                Align2::CENTER_CENTER,
                &text,
                FontId::proportional(11.5),
                Color32::from_rgb(235, 238, 244),
            );
        }
    }

    fn draw_empty_state(&mut self, ui: &mut egui::Ui, stage: Rect) {
        let center = stage.center();
        let card = Rect::from_center_size(center, Vec2::new(380.0, 170.0));
        ui.painter().rect_filled(
            card,
            Rounding::same(10.0),
            Color32::from_rgba_unmultiplied(20, 22, 26, 225),
        );
        ui.painter().rect_stroke(
            card,
            Rounding::same(10.0),
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 45)),
        );
        ui.painter().text(
            center - Vec2::new(0.0, 28.0),
            Align2::CENTER_CENTER,
            "Photust",
            FontId::proportional(24.0),
            Color32::from_rgb(245, 248, 255),
        );
        ui.painter().text(
            center + Vec2::new(0.0, 4.0),
            Align2::CENTER_CENTER,
            if self.scanning {
                "Loading folder…"
            } else {
                "Drop a photo, video, or folder here"
            },
            FontId::proportional(13.0),
            Color32::from_rgb(190, 200, 215),
        );

        let btn_rect = Rect::from_center_size(center + Vec2::new(0.0, 46.0), Vec2::new(140.0, 32.0));
        let resp = ui.interact(btn_rect, Id::new("empty_open_btn"), Sense::click());
        let bg = if resp.hovered() {
            Color32::from_rgb(70, 138, 250)
        } else {
            Color32::from_rgb(48, 112, 220)
        };
        ui.painter().rect_filled(btn_rect, Rounding::same(6.0), bg);
        ui.painter().text(
            btn_rect.center(),
            Align2::CENTER_CENTER,
            "Open File…",
            FontId::proportional(13.0),
            Color32::WHITE,
        );
        if resp.clicked() {
            self.open_dialog();
        }
    }

    fn draw_image_stage(&mut self, ui: &mut egui::Ui, stage: Rect, ctx: &egui::Context) {
        let stage_resp = ui.interact(stage, Id::new("photo_stage"), Sense::click_and_drag());

        if stage_resp.dragged() && self.zoom > 1.01 {
            self.pan += stage_resp.drag_delta();
        }
        if stage_resp.double_clicked() {
            self.toggle_one_to_one(stage);
        }

        // Show full-res texture if ready; otherwise INSTANTLY show this exact photo's
        // filmstrip thumbnail so main preview ALWAYS matches the bottom selection (0 ms lag)!
        let active_tex = self
            .current_tex
            .as_ref()
            .or_else(|| self.thumb_tex.get(&self.current));

        if let Some(tex) = active_tex {
            let tex_sz = tex.size_vec2();
            // EXIF rotation (stored pixels) + user rotation (R key), combined.
            // The filmstrip-thumbnail placeholder is already baked upright, so
            // its EXIF term is 0 — it only applies to the full-res texture.
            let exif_rot = if self.current_tex.is_some() {
                self.current_gpu_rot
            } else {
                0
            };
            let effective_steps = (self.rotation_steps + exif_rot) % 4;
            let rotated = effective_steps % 2 == 1;
            let (disp_w, disp_h) = if rotated {
                (tex_sz.y, tex_sz.x)
            } else {
                (tex_sz.x, tex_sz.y)
            };

            // Maximize photo size just like Picasa!
            let base_fit = fit_size(
                disp_w,
                disp_h,
                stage.width() * 0.985,
                stage.height() * 0.985,
            );
            let final_size = base_fit * self.zoom;
            let center = stage.center() + self.pan;

            let draw_w = if rotated { final_size.y } else { final_size.x };
            let draw_h = if rotated { final_size.x } else { final_size.y };
            let rect = Rect::from_center_size(center, Vec2::new(draw_w, draw_h));

            // Click outside photo closes instantly (classic Picasa)
            if stage_resp.clicked() && self.zoom <= 1.02 {
                if let Some(pos) = stage_resp.interact_pointer_pos() {
                    if !rect.contains(pos) {
                        self.close_now(ctx);
                        return;
                    }
                }
            }

            // Crisp soft drop shadow behind photo
            ui.painter().rect_filled(
                rect.expand(4.0).translate(Vec2::new(0.0, 2.0)),
                Rounding::same(1.0),
                Color32::from_rgba_unmultiplied(0, 0, 0, 145),
            );

            let angle = (effective_steps as f32) * std::f32::consts::FRAC_PI_2;
            let mut mesh = egui::Mesh::with_texture(tex.id());
            let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
            mesh.add_rect_with_uv(rect, uv, Color32::WHITE);
            if effective_steps != 0 {
                let rot = egui::emath::Rot2::from_angle(angle);
                for v in &mut mesh.vertices {
                    v.pos = center + rot * (v.pos - center);
                }
            }
            ui.painter().add(mesh);

            if (self.zoom - 1.0).abs() > 0.03 {
                let b_rect = Rect::from_center_size(
                    Pos2::new(stage.right() - 42.0, stage.top() + 46.0),
                    Vec2::new(56.0, 22.0),
                );
                ui.painter().rect_filled(
                    b_rect,
                    Rounding::same(4.0),
                    Color32::from_rgba_unmultiplied(15, 17, 22, 200),
                );
                ui.painter().text(
                    b_rect.center(),
                    Align2::CENTER_CENTER,
                    format!("{:.0}%", self.zoom * 100.0),
                    FontId::proportional(11.0),
                    Color32::WHITE,
                );
            }

            // Lazy full-resolution decode: when the photo is drawn larger (in
            // physical pixels) than the decoded buffer — zoomed in, 1:1, or a
            // 2048 rung shown full-width on a small screen — ask once for the
            // native-resolution frame. It replaces the cached preview in place,
            // so zoom and pan stay exactly where they are.
            if self.current_tex.is_some()
                && !self.fullres_requested
                && self.loading_index.is_none()
            {
                let shown_long_px = final_size.x.max(final_size.y) * ctx.pixels_per_point();
                let have_long = disp_w.max(disp_h);
                let orig_long = self.current_img_size.0.max(self.current_img_size.1);
                if have_long + 1.0 < orig_long as f32
                    && shown_long_px > have_long * 1.05
                {
                    self.fullres_requested = true;
                    self.native_pending = true;
                    self.prefetch_plan_for = None;
                    self.cache.clear_prefetch();
                    if let Some(entry) = self.entries.get(self.current) {
                        self.cache.request_native(self.current, entry);
                    }
                }
            }
        } else if self.current_load_err.is_none() {
            ctx.request_repaint();
        }
    }

    /// Small top-right pill shown once the background check finds a newer
    /// version on `main`; clicking opens the releases page in the browser.
    fn draw_update_hint(&mut self, ui: &mut egui::Ui, screen_rect: Rect) {
        let Some(ver) = self.update_available.clone() else {
            return;
        };
        let text = format!("Update v{ver} — open releases");
        let galley = ui.painter().layout_no_wrap(
            text,
            FontId::proportional(11.0),
            Color32::from_rgb(215, 232, 255),
        );
        let pad = Vec2::new(9.0, 5.0);
        let size = galley.size() + pad * 2.0;
        // Sits left of the top-right close button, clear of the photo caption
        // notices (top center) and the bottom chrome.
        let rect = Rect::from_min_size(
            Pos2::new(
                (screen_rect.right() - 44.0 - size.x).max(screen_rect.left() + 8.0),
                screen_rect.top() + 8.0,
            ),
            size,
        );
        let resp = ui.interact(rect, Id::new("update_hint"), Sense::click());
        let bg = if resp.hovered() {
            Color32::from_rgba_unmultiplied(46, 104, 190, 230)
        } else {
            Color32::from_rgba_unmultiplied(28, 62, 118, 215)
        };
        ui.painter().rect_filled(rect, Rounding::same(4.0), bg);
        ui.painter().rect_stroke(
            rect,
            Rounding::same(4.0),
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(150, 195, 255, 90)),
        );
        ui.painter()
            .galley(rect.min + pad, galley, Color32::WHITE);
        if resp.clicked() {
            let _ = std::process::Command::new("cmd")
                .args([
                    "/c",
                    "start",
                    "",
                    "https://github.com/rutambh/Photust/releases",
                ])
                .spawn();
        }
    }

    /// Overlay toasts above the photo so errors (failed delete, undecodable
    /// file) are always visible — even while a texture is on screen.
    fn draw_notices(&mut self, ui: &mut egui::Ui, screen_rect: Rect, ctx: &egui::Context) {
        let now = std::time::Instant::now();
        if let Some((_, t)) = &self.notice {
            if now.duration_since(*t).as_secs_f32() > 6.0 {
                self.notice = None;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(200));
            }
        }
        let text = if let Some((msg, _)) = &self.notice {
            Some(msg.clone())
        } else {
            self.current_load_err
                .as_ref()
                .map(|err| format!("Could not decode image — {}", err))
        };
        let Some(text) = text else { return };
        let galley = ui.painter().layout(
            text,
            FontId::proportional(12.5),
            Color32::from_rgb(255, 225, 225),
            520.0,
        );
        let pad = Vec2::new(14.0, 8.0);
        let rect = Rect::from_center_size(
            Pos2::new(screen_rect.center().x, screen_rect.top() + 46.0),
            galley.size() + pad * 2.0,
        );
        ui.painter().rect_filled(
            rect,
            Rounding::same(6.0),
            Color32::from_rgba_unmultiplied(110, 26, 26, 235),
        );
        ui.painter().rect_stroke(
            rect,
            Rounding::same(6.0),
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 60)),
        );
        ui.painter().galley(rect.center() - galley.size() * 0.5, galley, Color32::WHITE);
    }

    fn draw_video_stage(&mut self, ui: &mut egui::Ui, stage: Rect) {
        let box_size = fit_size(16.0, 9.0, stage.width() * 0.94, stage.height() * 0.94);
        let rect = Rect::from_center_size(stage.center(), box_size);

        ui.painter().rect_filled(
            rect.expand(4.0),
            Rounding::same(3.0),
            Color32::from_rgba_unmultiplied(0, 0, 0, 150),
        );
        ui.painter().rect_filled(rect, Rounding::ZERO, Color32::from_rgb(8, 10, 14));

        if let Some(ref tex) = self.video_tex {
            ui.painter().image(
                tex.id(),
                rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        } else if self.video.is_unavailable() {
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                "VLC was not found.\nInstall VLC to play video here, or press Space / click to open in your default player.",
                FontId::proportional(13.5),
                Color32::from_rgb(210, 220, 235),
            );
        } else {
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                "Starting video…",
                FontId::proportional(13.5),
                Color32::from_rgb(210, 220, 235),
            );
        }

        let click_resp = ui.interact(rect, Id::new("video_surface_click"), Sense::click());
        if click_resp.clicked() {
            self.video.toggle_play_pause();
        }

        if self.video.started && !self.video.is_playing {
            let center = rect.center();
            ui.painter().circle_filled(
                center,
                32.0,
                Color32::from_rgba_unmultiplied(15, 18, 24, 195),
            );
            draw_play_icon(ui.painter(), center + Vec2::new(2.0, 0.0), 11.0, Color32::WHITE);
        }

        if self.video.started && self.video.is_available() {
            let bar_rect = Rect::from_min_max(
                Pos2::new(rect.left() + 12.0, rect.bottom() - 30.0),
                Pos2::new(rect.right() - 12.0, rect.bottom() - 8.0),
            );
            ui.painter().rect_filled(
                bar_rect,
                Rounding::same(4.0),
                Color32::from_rgba_unmultiplied(12, 14, 18, 200),
            );

            let time_text = format!(
                "{} / {}",
                format_time_ms(self.video.time_ms()),
                format_time_ms(self.video.length_ms())
            );
            ui.painter().text(
                Pos2::new(bar_rect.left() + 10.0, bar_rect.center().y),
                Align2::LEFT_CENTER,
                time_text,
                FontId::proportional(11.0),
                Color32::from_rgb(235, 240, 248),
            );

            let mute_rect = Rect::from_center_size(
                Pos2::new(bar_rect.right() - 24.0, bar_rect.center().y),
                Vec2::new(34.0, 18.0),
            );
            let mute_resp = ui.interact(mute_rect, Id::new("video_mute_btn"), Sense::click());
            ui.painter().text(
                mute_rect.center(),
                Align2::CENTER_CENTER,
                if self.video.muted { "MUTE" } else { "VOL" },
                FontId::proportional(9.5),
                Color32::from_rgb(225, 232, 245),
            );
            if mute_resp.clicked() {
                self.video.toggle_mute();
            }

            let track_rect = Rect::from_min_max(
                Pos2::new(bar_rect.left() + 98.0, bar_rect.center().y - 2.5),
                Pos2::new(bar_rect.right() - 48.0, bar_rect.center().y + 2.5),
            );
            ui.painter().rect_filled(
                track_rect,
                Rounding::same(2.0),
                Color32::from_rgba_unmultiplied(255, 255, 255, 60),
            );
            let pos = self.video.position();
            let fill_x = track_rect.left() + track_rect.width() * pos;
            ui.painter().rect_filled(
                Rect::from_min_max(track_rect.min, Pos2::new(fill_x, track_rect.max.y)),
                Rounding::same(2.0),
                Color32::from_rgb(220, 230, 245),
            );
            ui.painter()
                .circle_filled(Pos2::new(fill_x, track_rect.center().y), 4.5, Color32::WHITE);

            let scrub_resp = ui.interact(
                track_rect.expand(8.0),
                Id::new("video_scrub"),
                Sense::click_and_drag(),
            );
            if scrub_resp.clicked() || scrub_resp.dragged() {
                if let Some(p) = scrub_resp.interact_pointer_pos() {
                    let frac = ((p.x - track_rect.left()) / track_rect.width()).clamp(0.0, 1.0);
                    self.video.set_position(frac);
                }
            }
        }
    }

    fn draw_bottom_chrome(&mut self, ui: &mut egui::Ui, screen_rect: Rect, ctx: &egui::Context) {
        // Classic Picasa slim horizontal filmstrip (dimmed neighbors, bright active photo)
        if self.show_filmstrip && !self.entries.is_empty() {
            let strip_h = THUMB_H + 4.0;
            let strip_margin = 160.0_f32.min(screen_rect.width() * 0.12);
            let strip_rect = Rect::from_min_max(
                Pos2::new(
                    screen_rect.left() + strip_margin,
                    screen_rect.bottom() - 36.0 - strip_h,
                ),
                Pos2::new(
                    screen_rect.right() - strip_margin,
                    screen_rect.bottom() - 36.0,
                ),
            );

            // Subtle dark translucent backing directly behind thumbnails
            ui.painter().rect_filled(
                strip_rect,
                Rounding::same(2.0),
                Color32::from_rgba_unmultiplied(0, 0, 0, 115),
            );

            let slot_w = THUMB_W + THUMB_GAP;
            let visible_count = ((strip_rect.width() - 4.0) / slot_w).floor() as usize;
            let half = visible_count / 2;
            let total = self.entries.len();

            let start = self.current.saturating_sub(half);
            let end = (start + visible_count).min(total);
            let start = end.saturating_sub(visible_count);

            let drawn_w = (end - start) as f32 * slot_w - THUMB_GAP;
            let x0 = strip_rect.center().x - drawn_w * 0.5;
            let cy = strip_rect.center().y;

            // Queue missing thumbnails nearest-to-current FIRST (current photo,
            // then ±1, ±2…) so the active slot and its immediate neighbours
            // fill before the far edges of the strip.
            let mut missing: Vec<(usize, usize)> = (start..end)
                .filter(|&i| {
                    self.entries[i].kind == MediaKind::Image && !self.thumb_tex.contains_key(&i)
                })
                .map(|i| (i.abs_diff(self.current), i))
                .collect();
            missing.sort_unstable();
            for (_, i) in missing {
                self.cache.request_thumb(i, &self.entries[i]);
            }

            let mut clicked_idx = None;
            for i in start..end {
                let x = x0 + (i - start) as f32 * slot_w;
                let r = Rect::from_min_size(
                    Pos2::new(x, cy - THUMB_H * 0.5),
                    Vec2::new(THUMB_W, THUMB_H),
                );

                let is_cur = i == self.current;
                if let Some(tex) = self.thumb_tex.get(&i) {
                    let tint = if is_cur {
                        Color32::WHITE
                    } else {
                        Color32::from_rgba_unmultiplied(150, 150, 150, 130)
                    };
                    ui.painter().image(
                        tex.id(),
                        r,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        tint,
                    );
                } else {
                    ui.painter().rect_filled(
                        r,
                        Rounding::ZERO,
                        Color32::from_rgba_unmultiplied(30, 32, 36, 150),
                    );
                    if self.entries[i].kind == MediaKind::Video {
                        draw_play_icon(
                            ui.painter(),
                            r.center(),
                            6.0,
                            Color32::from_rgba_unmultiplied(210, 220, 235, 190),
                        );
                    }
                }

                if is_cur {
                    ui.painter().rect_stroke(
                        r,
                        Rounding::ZERO,
                        Stroke::new(1.5_f32, Color32::WHITE),
                    );
                }

                let resp = ui.interact(r, Id::new(("thumb_item", i)), Sense::click());
                if resp.clicked() {
                    clicked_idx = Some(i);
                }
            }

            if let Some(target_idx) = clicked_idx {
                let delta = target_idx as isize - self.current as isize;
                self.navigate(delta, ctx);
            }
        }

        // Classic Picasa compact metallic/glass toolbar with crisp VECTOR icons (zero missing glyphs!)
        let bar_w = 444.0_f32;
        let bar_h = 28.0_f32;
        let bar_rect = Rect::from_center_size(
            Pos2::new(screen_rect.center().x, screen_rect.bottom() - 18.0),
            Vec2::new(bar_w, bar_h),
        );

        ui.painter().rect_filled(
            bar_rect,
            Rounding::same(4.0),
            Color32::from_rgba_unmultiplied(46, 48, 52, 235),
        );
        ui.painter().rect_stroke(
            bar_rect,
            Rounding::same(4.0),
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 38)),
        );

        let cy = bar_rect.center().y;
        let is_video = self
            .entries
            .get(self.current)
            .map(|e| e.kind == MediaKind::Video)
            .unwrap_or(false);

        let icon_fg = Color32::from_rgb(232, 235, 240);

        // Zoom out (−)
        let r_zout = Rect::from_center_size(Pos2::new(bar_rect.left() + 20.0, cy), Vec2::new(26.0, 22.0));
        if bar_hit(ui, r_zout, "tb_zout") {
            self.zoom_by(1.0 / 1.25, None, screen_rect);
        }
        ui.painter().line_segment(
            [r_zout.center() + Vec2::new(-5.0, 0.0), r_zout.center() + Vec2::new(5.0, 0.0)],
            Stroke::new(1.8_f32, icon_fg),
        );

        // Zoom in (+)
        let r_zin = Rect::from_center_size(Pos2::new(bar_rect.left() + 48.0, cy), Vec2::new(26.0, 22.0));
        if bar_hit(ui, r_zin, "tb_zin") {
            self.zoom_by(1.25, None, screen_rect);
        }
        ui.painter().line_segment(
            [r_zin.center() + Vec2::new(-5.0, 0.0), r_zin.center() + Vec2::new(5.0, 0.0)],
            Stroke::new(1.8_f32, icon_fg),
        );
        ui.painter().line_segment(
            [r_zin.center() + Vec2::new(0.0, -5.0), r_zin.center() + Vec2::new(0.0, 5.0)],
            Stroke::new(1.8_f32, icon_fg),
        );

        // 1:1 / Fit
        let r_fit = Rect::from_center_size(Pos2::new(bar_rect.left() + 82.0, cy), Vec2::new(34.0, 22.0));
        if bar_hit(ui, r_fit, "tb_fit") {
            self.toggle_one_to_one(screen_rect);
        }
        ui.painter().text(
            r_fit.center(),
            Align2::CENTER_CENTER,
            if self.is_one_to_one || self.zoom > 1.05 { "Fit" } else { "1:1" },
            FontId::proportional(11.0),
            icon_fg,
        );

        // Open button
        let r_open = Rect::from_center_size(Pos2::new(bar_rect.left() + 124.0, cy), Vec2::new(44.0, 22.0));
        if bar_hit(ui, r_open, "tb_open") {
            self.open_dialog();
        }
        ui.painter().text(
            r_open.center(),
            Align2::CENTER_CENTER,
            "Open",
            FontId::proportional(11.0),
            icon_fg,
        );

        // Center Picasa navigation cluster: ◀ (BIG PLAY/PAUSE) ▶
        let cx = bar_rect.center().x + 4.0;
        let r_prev = Rect::from_center_size(Pos2::new(cx - 28.0, cy), Vec2::new(24.0, 22.0));
        if bar_hit(ui, r_prev, "tb_prev") {
            self.navigate(-1, ctx);
        }
        draw_left_arrow_icon(ui.painter(), r_prev.center(), 5.5, icon_fg);

        let r_mid = Rect::from_center_size(Pos2::new(cx, cy), Vec2::new(28.0, 28.0));
        let mid_resp = ui.interact(r_mid, Id::new("tb_mid"), Sense::click());
        let circle_col = if mid_resp.hovered() {
            Color32::from_rgb(245, 248, 255)
        } else {
            Color32::from_rgb(218, 222, 228)
        };
        ui.painter().circle_filled(r_mid.center(), 15.0, Color32::from_rgb(28, 30, 34));
        ui.painter().circle_filled(r_mid.center(), 13.0, circle_col);
        if is_video && self.video.is_playing {
            draw_pause_icon(ui.painter(), r_mid.center(), 5.5, Color32::from_rgb(28, 32, 38));
        } else {
            draw_play_icon(ui.painter(), r_mid.center() + Vec2::new(1.5, 0.0), 6.0, Color32::from_rgb(28, 32, 38));
        }
        if mid_resp.clicked() {
            if is_video {
                self.video.toggle_play_pause();
            } else {
                self.navigate(1, ctx);
            }
        }

        let r_next = Rect::from_center_size(Pos2::new(cx + 28.0, cy), Vec2::new(24.0, 22.0));
        if bar_hit(ui, r_next, "tb_next") {
            self.navigate(1, ctx);
        }
        draw_right_arrow_icon(ui.painter(), r_next.center(), 5.5, icon_fg);

        // Rotate CW vector icon
        let r_rot = Rect::from_center_size(Pos2::new(bar_rect.right() - 150.0, cy), Vec2::new(28.0, 22.0));
        if bar_hit(ui, r_rot, "tb_rot") {
            self.rotation_steps = (self.rotation_steps + 1) % 4;
        }
        draw_rotate_icon(ui.painter(), r_rot.center(), 5.5, icon_fg);

        // Filmstrip toggle
        let r_strip = Rect::from_center_size(Pos2::new(bar_rect.right() - 106.0, cy), Vec2::new(42.0, 22.0));
        if bar_hit(ui, r_strip, "tb_strip") {
            self.show_filmstrip = !self.show_filmstrip;
        }
        ui.painter().text(
            r_strip.center(),
            Align2::CENTER_CENTER,
            "Strip",
            FontId::proportional(11.0),
            if self.show_filmstrip {
                Color32::from_rgb(130, 195, 255)
            } else {
                Color32::from_rgb(175, 180, 190)
            },
        );

        // Delete (to Recycle Bin, like Explorer's Delete key)
        let r_del = Rect::from_center_size(Pos2::new(bar_rect.right() - 58.0, cy), Vec2::new(28.0, 22.0));
        let del_resp = ui.interact(r_del, Id::new("tb_delete"), Sense::click());
        let del_fg = if del_resp.hovered() {
            ui.painter().rect_filled(
                r_del,
                Rounding::same(3.0),
                Color32::from_rgba_unmultiplied(220, 60, 60, 110),
            );
            Color32::from_rgb(255, 120, 120)
        } else {
            icon_fg
        };
        let del_resp = del_resp.on_hover_text("Delete — send to Recycle Bin (Shift+Delete: permanent)");
        draw_trash_icon(ui.painter(), r_del.center(), 5.5, Stroke::new(1.5_f32, del_fg));
        if del_resp.clicked() && !self.entries.is_empty() {
            self.delete_current(false);
        }

        // Close X vector icon
        let r_close = Rect::from_center_size(Pos2::new(bar_rect.right() - 22.0, cy), Vec2::new(26.0, 22.0));
        if bar_hit(ui, r_close, "tb_close") {
            self.close_now(ctx);
        }
        draw_cross_icon(ui.painter(), r_close.center(), 4.5, Stroke::new(1.6_f32, icon_fg));
    }
}

fn bar_hit(ui: &mut egui::Ui, rect: Rect, id: &str) -> bool {
    let resp = ui.interact(rect, Id::new(id), Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(
            rect,
            Rounding::same(3.0),
            Color32::from_rgba_unmultiplied(255, 255, 255, 28),
        );
    }
    resp.clicked()
}

fn draw_play_icon(p: &egui::Painter, c: Pos2, r: f32, col: Color32) {
    let pts = vec![
        c + Vec2::new(-r * 0.7, -r),
        c + Vec2::new(r, 0.0),
        c + Vec2::new(-r * 0.7, r),
    ];
    p.add(Shape::convex_polygon(pts, col, Stroke::NONE));
}

fn draw_pause_icon(p: &egui::Painter, c: Pos2, r: f32, col: Color32) {
    let w = r * 0.45;
    p.rect_filled(Rect::from_center_size(c + Vec2::new(-r * 0.48, 0.0), Vec2::new(w, r * 1.9)), Rounding::ZERO, col);
    p.rect_filled(Rect::from_center_size(c + Vec2::new(r * 0.48, 0.0), Vec2::new(w, r * 1.9)), Rounding::ZERO, col);
}

fn draw_left_arrow_icon(p: &egui::Painter, c: Pos2, r: f32, col: Color32) {
    let pts = vec![
        c + Vec2::new(r * 0.7, -r),
        c + Vec2::new(-r * 0.7, 0.0),
        c + Vec2::new(r * 0.7, r),
    ];
    p.add(Shape::convex_polygon(pts, col, Stroke::NONE));
}

fn draw_right_arrow_icon(p: &egui::Painter, c: Pos2, r: f32, col: Color32) {
    let pts = vec![
        c + Vec2::new(-r * 0.7, -r),
        c + Vec2::new(r * 0.7, 0.0),
        c + Vec2::new(-r * 0.7, r),
    ];
    p.add(Shape::convex_polygon(pts, col, Stroke::NONE));
}

fn draw_trash_icon(p: &egui::Painter, c: Pos2, r: f32, stroke: Stroke) {
    // Lid + handle
    p.line_segment([c + Vec2::new(-r, -r * 0.75), c + Vec2::new(r, -r * 0.75)], stroke);
    p.line_segment([c + Vec2::new(-r * 0.35, -r * 0.75), c + Vec2::new(-r * 0.35, -r * 1.05)], stroke);
    p.line_segment([c + Vec2::new(r * 0.35, -r * 0.75), c + Vec2::new(r * 0.35, -r * 1.05)], stroke);
    p.line_segment([c + Vec2::new(-r * 0.35, -r * 1.05), c + Vec2::new(r * 0.35, -r * 1.05)], stroke);
    // Body (slightly tapered can)
    p.line_segment([c + Vec2::new(-r * 0.7, -r * 0.45), c + Vec2::new(-r * 0.5, r)], stroke);
    p.line_segment([c + Vec2::new(r * 0.7, -r * 0.45), c + Vec2::new(r * 0.5, r)], stroke);
    p.line_segment([c + Vec2::new(-r * 0.5, r), c + Vec2::new(r * 0.5, r)], stroke);
    // Inner slats
    for x in [-0.28_f32, 0.0, 0.28] {
        p.line_segment(
            [c + Vec2::new(r * x, -r * 0.15), c + Vec2::new(r * x * 0.8, r * 0.7)],
            stroke,
        );
    }
}

fn draw_cross_icon(p: &egui::Painter, c: Pos2, r: f32, stroke: Stroke) {
    p.line_segment([c + Vec2::new(-r, -r), c + Vec2::new(r, r)], stroke);
    p.line_segment([c + Vec2::new(-r, r), c + Vec2::new(r, -r)], stroke);
}

fn draw_rotate_icon(p: &egui::Painter, c: Pos2, r: f32, col: Color32) {
    let segs = 14;
    let start = -0.3_f32;
    let end = std::f32::consts::TAU * 0.78;
    let pts: Vec<Pos2> = (0..=segs)
        .map(|i| {
            let a = start + (end - start) * (i as f32 / segs as f32);
            c + Vec2::new(a.cos() * r, a.sin() * r)
        })
        .collect();
    p.add(Shape::line(pts, Stroke::new(1.5_f32, col)));
    // Arrow head at the end
    let tip = c + Vec2::new(end.cos() * r, end.sin() * r);
    p.add(Shape::convex_polygon(
        vec![
            tip + Vec2::new(3.5, -1.0),
            tip + Vec2::new(-2.0, -3.5),
            tip + Vec2::new(-1.5, 3.0),
        ],
        col,
        Stroke::NONE,
    ));
}

fn fit_size(src_w: f32, src_h: f32, max_w: f32, max_h: f32) -> Vec2 {
    if src_w <= 0.0 || src_h <= 0.0 || max_w <= 0.0 || max_h <= 0.0 {
        return Vec2::ZERO;
    }
    let scale = (max_w / src_w).min(max_h / src_h);
    Vec2::new(src_w * scale, src_h * scale)
}
