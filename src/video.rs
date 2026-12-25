//! Fast built-in video player powered by dynamically loaded `libvlc.dll`.
//! - Initializes VLC in the background so app startup & switching are fast.
//! - Uses hardware decoding (`--avcodec-hw=any`) and low file caching for snappy start.
//! - Autoplays when a video is opened directly or reached with Left/Right arrows.
//! - Press `Space` or click to pause/resume.

use std::ffi::{c_char, c_int, c_void, CString};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

use crossbeam_channel::{bounded, Receiver};
use egui::Color32;
use libloading::Library;

const VIDEO_MAX_W: u32 = 960;
const VIDEO_MAX_H: u32 = 540;

#[allow(non_camel_case_types)]
type libvlc_instance_t = c_void;
#[allow(non_camel_case_types)]
type libvlc_media_t = c_void;
#[allow(non_camel_case_types)]
type libvlc_media_player_t = c_void;
#[allow(non_camel_case_types)]
type libvlc_time_t = i64;

#[allow(non_camel_case_types)]
type libvlc_video_lock_cb =
    unsafe extern "C" fn(opaque: *mut c_void, planes: *mut *mut c_void) -> *mut c_void;
#[allow(non_camel_case_types)]
type libvlc_video_unlock_cb =
    unsafe extern "C" fn(opaque: *mut c_void, picture: *mut c_void, planes: *const *mut c_void);
#[allow(non_camel_case_types)]
type libvlc_video_display_cb = unsafe extern "C" fn(opaque: *mut c_void, picture: *mut c_void);

struct SharedFrame {
    width: u32,
    height: u32,
    /// Rotating buffers: `front` is what libvlc writes into (under its lock),
    /// `spare` are recycled upload buffers. Swapping `front` with a spare in
    /// `take_frame` hands the filled frame to the UI without copying megabytes.
    buffers: Mutex<FrameBuffers>,
    dirty: AtomicBool,
}

struct FrameBuffers {
    front: Vec<Color32>,
    spare: Vec<Vec<Color32>>,
}

impl FrameBuffers {
    fn frame_len(&self) -> usize {
        self.front.len()
    }
}

// VLC hands us RGBA bytes; `Color32` is `#[repr(transparent)]` over
// `[u8; 4]` in premultiplied RGBA, which equals RGBA when alpha is 255
// (video has no alpha), so the same buffer can be uploaded as-is.
const _: () = assert!(std::mem::size_of::<Color32>() == 4);

unsafe extern "C" fn vlc_lock_cb(opaque: *mut c_void, planes: *mut *mut c_void) -> *mut c_void {
    let shared = &*(opaque as *const SharedFrame);
    let mut guard = shared.buffers.lock().unwrap();
    *planes = guard.front.as_mut_ptr() as *mut c_void;
    let boxed = Box::new(guard);
    Box::into_raw(boxed) as *mut c_void
}

unsafe extern "C" fn vlc_unlock_cb(
    opaque: *mut c_void,
    picture: *mut c_void,
    _planes: *const *mut c_void,
) {
    if !picture.is_null() {
        let _guard: Box<std::sync::MutexGuard<'_, FrameBuffers>> =
            Box::from_raw(picture as *mut std::sync::MutexGuard<'_, FrameBuffers>);
        drop(_guard);
    }
    let shared = &*(opaque as *const SharedFrame);
    shared.dirty.store(true, Ordering::Release);
}

unsafe extern "C" fn vlc_display_cb(_opaque: *mut c_void, _picture: *mut c_void) {}

struct VlcApi {
    _lib: Library,
    libvlc_new: unsafe extern "C" fn(argc: c_int, argv: *const *const c_char) -> *mut libvlc_instance_t,
    libvlc_release: unsafe extern "C" fn(instance: *mut libvlc_instance_t),
    libvlc_media_new_path:
        unsafe extern "C" fn(instance: *mut libvlc_instance_t, path: *const c_char) -> *mut libvlc_media_t,
    libvlc_media_release: unsafe extern "C" fn(media: *mut libvlc_media_t),
    libvlc_media_player_new_from_media:
        unsafe extern "C" fn(media: *mut libvlc_media_t) -> *mut libvlc_media_player_t,
    libvlc_media_player_release: unsafe extern "C" fn(player: *mut libvlc_media_player_t),
    libvlc_media_player_play: unsafe extern "C" fn(player: *mut libvlc_media_player_t) -> c_int,
    libvlc_media_player_pause: unsafe extern "C" fn(player: *mut libvlc_media_player_t),
    libvlc_media_player_stop: unsafe extern "C" fn(player: *mut libvlc_media_player_t),
    libvlc_media_player_is_playing: unsafe extern "C" fn(player: *mut libvlc_media_player_t) -> c_int,
    libvlc_media_player_get_time:
        unsafe extern "C" fn(player: *mut libvlc_media_player_t) -> libvlc_time_t,
    libvlc_media_player_get_length:
        unsafe extern "C" fn(player: *mut libvlc_media_player_t) -> libvlc_time_t,
    libvlc_media_player_get_position: unsafe extern "C" fn(player: *mut libvlc_media_player_t) -> f32,
    libvlc_media_player_set_position:
        unsafe extern "C" fn(player: *mut libvlc_media_player_t, pos: f32),
    libvlc_audio_set_volume:
        unsafe extern "C" fn(player: *mut libvlc_media_player_t, volume: c_int) -> c_int,
    libvlc_video_set_callbacks: unsafe extern "C" fn(
        player: *mut libvlc_media_player_t,
        lock: libvlc_video_lock_cb,
        unlock: libvlc_video_unlock_cb,
        display: libvlc_video_display_cb,
        opaque: *mut c_void,
    ),
    libvlc_video_set_format: unsafe extern "C" fn(
        player: *mut libvlc_media_player_t,
        chroma: *const c_char,
        width: u32,
        height: u32,
        pitch: u32,
    ),
}

// Safe because we only transfer the initialized VLC instance once to the main UI thread.
unsafe impl Send for VlcApi {}

struct VlcInitPayload {
    api: VlcApi,
    instance: usize, // pointer stored as usize for Send
}

impl VlcApi {
    fn try_load() -> Option<VlcInitPayload> {
        // Search order: a VLC folder bundled next to photust.exe first
        // (portable mode: <exe dir>\libvlc.dll or <exe dir>\VLC\libvlc.dll
        // with its plugins\ subfolder), then a system VLC install, then PATH.
        let mut dirs: Vec<PathBuf> = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                dirs.push(dir.to_path_buf());
                dirs.push(dir.join("VLC"));
                dirs.push(dir.join("vlc"));
            }
        }
        dirs.push(PathBuf::from(r"C:\Program Files\VideoLAN\VLC"));
        dirs.push(PathBuf::from(r"C:\Program Files (x86)\VideoLAN\VLC"));

        let mut loaded = None;
        for dir in &dirs {
            let dll = dir.join("libvlc.dll");
            if !dll.exists() {
                continue;
            }
            if let Some(p_str) = dir.to_str() {
                let cur = std::env::var("PATH").unwrap_or_default();
                if !cur.contains(p_str) {
                    std::env::set_var("PATH", format!("{};{}", p_str, cur));
                }
            }
            let plugins = dir.join("plugins");
            if plugins.exists() {
                std::env::set_var("VLC_PLUGIN_PATH", plugins);
            }
            if let Ok(lib) = unsafe { Library::new(&dll) } {
                loaded = Some(lib);
                break;
            }
        }
        if loaded.is_none() {
            if let Ok(lib) = unsafe { Library::new("libvlc.dll") } {
                loaded = Some(lib);
            }
        }

        let lib = loaded?;
        let api = unsafe {
            Self {
                libvlc_new: *lib.get(b"libvlc_new\0").ok()?,
                libvlc_release: *lib.get(b"libvlc_release\0").ok()?,
                libvlc_media_new_path: *lib.get(b"libvlc_media_new_path\0").ok()?,
                libvlc_media_release: *lib.get(b"libvlc_media_release\0").ok()?,
                libvlc_media_player_new_from_media: *lib
                    .get(b"libvlc_media_player_new_from_media\0")
                    .ok()?,
                libvlc_media_player_release: *lib.get(b"libvlc_media_player_release\0").ok()?,
                libvlc_media_player_play: *lib.get(b"libvlc_media_player_play\0").ok()?,
                libvlc_media_player_pause: *lib.get(b"libvlc_media_player_pause\0").ok()?,
                libvlc_media_player_stop: *lib.get(b"libvlc_media_player_stop\0").ok()?,
                libvlc_media_player_is_playing: *lib
                    .get(b"libvlc_media_player_is_playing\0")
                    .ok()?,
                libvlc_media_player_get_time: *lib.get(b"libvlc_media_player_get_time\0").ok()?,
                libvlc_media_player_get_length: *lib
                    .get(b"libvlc_media_player_get_length\0")
                    .ok()?,
                libvlc_media_player_get_position: *lib
                    .get(b"libvlc_media_player_get_position\0")
                    .ok()?,
                libvlc_media_player_set_position: *lib
                    .get(b"libvlc_media_player_set_position\0")
                    .ok()?,
                libvlc_audio_set_volume: *lib.get(b"libvlc_audio_set_volume\0").ok()?,
                libvlc_video_set_callbacks: *lib.get(b"libvlc_video_set_callbacks\0").ok()?,
                libvlc_video_set_format: *lib.get(b"libvlc_video_set_format\0").ok()?,
                _lib: lib,
            }
        };

        let args = [
            CString::new("--no-video-title-show").unwrap(),
            CString::new("--quiet").unwrap(),
            CString::new("--no-osd").unwrap(),
            CString::new("--avcodec-hw=any").unwrap(),
            CString::new("--file-caching=120").unwrap(),
            CString::new("--drop-late-frames").unwrap(),
            CString::new("--skip-frames").unwrap(),
            CString::new("--no-sub-autodetect-file").unwrap(),
            CString::new("--no-audio-time-stretch").unwrap(),
        ];
        let ptrs: Vec<*const c_char> = args.iter().map(|s| s.as_ptr()).collect();
        let instance = unsafe { (api.libvlc_new)(ptrs.len() as c_int, ptrs.as_ptr()) };
        if instance.is_null() {
            return None;
        }
        Some(VlcInitPayload {
            api,
            instance: instance as usize,
        })
    }
}

pub struct VideoPlayer {
    init_rx: Option<Receiver<Option<VlcInitPayload>>>,
    init_failed: bool,
    api: Option<VlcApi>,
    instance: *mut libvlc_instance_t,
    player: *mut libvlc_media_player_t,
    shared: Arc<SharedFrame>,
    pub current_path: Option<PathBuf>,
    pub pending_autoplay: bool,
    pub started: bool,
    pub is_playing: bool,
    pub volume: i32,
    pub muted: bool,
}

impl VideoPlayer {
    pub fn new() -> Self {
        let (tx, rx) = bounded::<Option<VlcInitPayload>>(1);
        std::thread::spawn(move || {
            let _ = tx.send(VlcApi::try_load());
        });

        let frame_len = (VIDEO_MAX_W * VIDEO_MAX_H) as usize;
        let shared = Arc::new(SharedFrame {
            width: VIDEO_MAX_W,
            height: VIDEO_MAX_H,
            buffers: Mutex::new(FrameBuffers {
                front: vec![Color32::TRANSPARENT; frame_len],
                spare: Vec::new(),
            }),
            dirty: AtomicBool::new(false),
        });

        Self {
            init_rx: Some(rx),
            init_failed: false,
            api: None,
            instance: ptr::null_mut(),
            player: ptr::null_mut(),
            shared,
            current_path: None,
            pending_autoplay: false,
            started: false,
            is_playing: false,
            volume: 85,
            muted: false,
        }
    }

    pub fn poll_init(&mut self) {
        if let Some(ref rx) = self.init_rx {
            if let Ok(result) = rx.try_recv() {
                self.init_rx = None;
                match result {
                    Some(payload) => {
                        self.api = Some(payload.api);
                        self.instance = payload.instance as *mut libvlc_instance_t;
                    }
                    None => {
                        self.init_failed = true;
                    }
                }
            }
        }
        // Start pending autoplay immediately once VLC finishes initializing!
        if self.pending_autoplay && self.is_available() {
            if let Some(path) = self.current_path.clone() {
                self.pending_autoplay = false;
                self.start_playback(&path);
            }
        }
    }

    pub fn is_available(&self) -> bool {
        self.api.is_some() && !self.instance.is_null()
    }

    pub fn is_initializing(&self) -> bool {
        self.init_rx.is_some() && !self.init_failed
    }

    /// True when libvlc could not be loaded at all (e.g. VLC not installed).
    pub fn is_unavailable(&self) -> bool {
        self.init_failed
    }

    /// Select a video and immediately AUTOPLAY it.
    pub fn select_and_autoplay(&mut self, path: &Path) {
        if self.current_path.as_deref() == Some(path) && self.started {
            return;
        }
        self.stop();
        self.current_path = Some(path.to_path_buf());
        if self.is_available() {
            self.pending_autoplay = false;
            self.start_playback(path);
        } else if self.is_initializing() {
            // Will start automatically the millisecond background init finishes
            self.pending_autoplay = true;
        }
    }

    pub fn toggle_play_pause(&mut self) {
        let Some(ref path) = self.current_path.clone() else {
            return;
        };
        if !self.is_available() {
            if self.init_failed {
                let _ = std::process::Command::new("cmd")
                    .args(["/c", "start", "", &path.to_string_lossy()])
                    .spawn();
            }
            return;
        }
        if !self.started || self.player.is_null() {
            self.start_playback(path);
        } else if let Some(ref vlc) = self.api {
            unsafe {
                (vlc.libvlc_media_player_pause)(self.player);
            }
            self.is_playing = !self.is_playing;
        }
    }

    fn start_playback(&mut self, path: &Path) {
        if self.api.is_none() || self.instance.is_null() {
            return;
        }
        self.release_player();

        let Some(ref vlc) = self.api else {
            return;
        };

        let path_str = path.to_string_lossy().into_owned();
        let Ok(c_path) = CString::new(path_str) else {
            return;
        };

        unsafe {
            let media = (vlc.libvlc_media_new_path)(self.instance, c_path.as_ptr());
            if media.is_null() {
                return;
            }
            let player = (vlc.libvlc_media_player_new_from_media)(media);
            (vlc.libvlc_media_release)(media);
            if player.is_null() {
                return;
            }

            let chroma = CString::new("RGBA").unwrap();
            let opaque = Arc::as_ptr(&self.shared) as *mut c_void;
            (vlc.libvlc_video_set_callbacks)(
                player,
                vlc_lock_cb,
                vlc_unlock_cb,
                vlc_display_cb,
                opaque,
            );
            (vlc.libvlc_video_set_format)(
                player,
                chroma.as_ptr(),
                VIDEO_MAX_W,
                VIDEO_MAX_H,
                VIDEO_MAX_W * 4,
            );
            let vol = if self.muted { 0 } else { self.volume };
            (vlc.libvlc_audio_set_volume)(player, vol);
            (vlc.libvlc_media_player_play)(player);

            self.player = player;
            self.started = true;
            self.is_playing = true;
        }
    }

    pub fn stop(&mut self) {
        self.pending_autoplay = false;
        self.release_player();
        self.started = false;
        self.is_playing = false;
        self.shared.dirty.store(false, Ordering::Release);
    }

    fn release_player(&mut self) {
        if !self.player.is_null() {
            if let Some(ref vlc) = self.api {
                unsafe {
                    (vlc.libvlc_media_player_stop)(self.player);
                    (vlc.libvlc_media_player_release)(self.player);
                }
            }
            self.player = ptr::null_mut();
        }
    }

    /// Take the newest frame without copying it: the filled buffer is swapped
    /// with a recycled (or fresh) one that libvlc keeps writing into. Hand the
    /// old pixel buffer back through `recycle_frame` after uploading so the
    /// steady state does zero allocations and zero copies.
    pub fn take_frame(&mut self) -> Option<(u32, u32, Vec<Color32>)> {
        if !self.started || self.player.is_null() {
            return None;
        }
        if let Some(ref vlc) = self.api {
            let playing = unsafe { (vlc.libvlc_media_player_is_playing)(self.player) } != 0;
            if self.is_playing && !playing && self.position() > 0.99 {
                self.is_playing = false;
            }
        }
        if self.shared.dirty.swap(false, Ordering::AcqRel) {
            let mut guard = self.shared.buffers.lock().unwrap();
            let len = guard.frame_len();
            let spare = guard
                .spare
                .pop()
                .unwrap_or_else(|| vec![Color32::TRANSPARENT; len]);
            let filled = std::mem::replace(&mut guard.front, spare);
            drop(guard);
            return Some((self.shared.width, self.shared.height, filled));
        }
        None
    }

    /// Return an uploaded frame buffer to the player for reuse by libvlc.
    pub fn recycle_frame(&self, pixels: Vec<Color32>) {
        let Ok(mut guard) = self.shared.buffers.lock() else {
            return;
        };
        let len = guard.frame_len();
        // Keep a small pool so a frame still held by egui never stalls VLC.
        if pixels.len() == len && guard.spare.len() < 3 {
            guard.spare.push(pixels);
        }
    }

    pub fn position(&self) -> f32 {
        if self.player.is_null() {
            return 0.0;
        }
        if let Some(ref vlc) = self.api {
            return unsafe { (vlc.libvlc_media_player_get_position)(self.player) }.clamp(0.0, 1.0);
        }
        0.0
    }

    pub fn set_position(&self, pos: f32) {
        if self.player.is_null() {
            return;
        }
        if let Some(ref vlc) = self.api {
            unsafe {
                (vlc.libvlc_media_player_set_position)(self.player, pos.clamp(0.0, 1.0));
            }
        }
    }

    pub fn time_ms(&self) -> i64 {
        if self.player.is_null() {
            return 0;
        }
        if let Some(ref vlc) = self.api {
            return unsafe { (vlc.libvlc_media_player_get_time)(self.player) }.max(0);
        }
        0
    }

    pub fn length_ms(&self) -> i64 {
        if self.player.is_null() {
            return 0;
        }
        if let Some(ref vlc) = self.api {
            return unsafe { (vlc.libvlc_media_player_get_length)(self.player) }.max(0);
        }
        0
    }

    pub fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        if !self.player.is_null() {
            if let Some(ref vlc) = self.api {
                let vol = if self.muted { 0 } else { self.volume };
                unsafe {
                    (vlc.libvlc_audio_set_volume)(self.player, vol);
                }
            }
        }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.stop();
        if !self.instance.is_null() {
            if let Some(ref vlc) = self.api {
                unsafe {
                    (vlc.libvlc_release)(self.instance);
                }
            }
            self.instance = ptr::null_mut();
        }
    }
}

pub fn format_time_ms(ms: i64) -> String {
    let total_secs = (ms / 1000).max(0);
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{}:{:02}:{:02}", hours, mins, secs)
    } else {
        format!("{:02}:{:02}", mins, secs)
    }
}
