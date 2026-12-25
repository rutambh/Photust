# Photust

A super-fast, lightweight Picasa-style photo & video viewer for Windows, written in Rust.

Photust opens photos **instantly** and uses very little memory while you flip through a
folder — no library import, no database, no waiting. Double-click a picture (or a whole
folder) and start browsing with the arrow keys.

![Photust viewer](assets/photust.ico)

## Quick start — no installation needed

1. Download **`photust.exe`** from this repo (it sits in the root) or from the
   [Releases](../../releases) page.
2. Double-click it. That's it — it's fully portable, nothing to install.

> Video playback uses [VLC](https://www.videolan.org/vlc/)'s engine (`libvlc`) if you have
> VLC installed. Without VLC, photos still work perfectly and videos open in your default
> video player. You can also drop a VLC folder next to `photust.exe`
> (`photust.exe`, `VLC\libvlc.dll`, `VLC\plugins\…`) to make the portable copy play video anywhere.

## Install (recommended)

For desktop/start-menu shortcuts and Windows “Open with” / Default Apps registration,
run the friendly setup wizard:

```powershell
powershell -ExecutionPolicy Bypass -File .\installer\Photust-Setup.ps1
```

The wizard offers three choices:

- **Install** — per-user install to `%LOCALAPPDATA%\Programs\Photust`, with shortcuts,
  file associations and an entry in *Settings → Apps*, so you can uninstall from there.
- **Portable** — copies `photust.exe` to a folder you choose. No registry uninstall entry;
  delete the folder to remove it.
- **Uninstall** — removes the installed copy and its registrations.

Prefer the command line? The underlying script is `installer\install-photust.ps1`
(`-Uninstall`, `-OpenDefaultApps`, `-DestinationDir`, `-Portable`, … switches available),
and the wizard also accepts silent switches (`-SilentInstall`, `-SilentPortable`,
`-SilentUninstall`).

After installing, open **Settings → Apps → Default apps** once and pick Photust for the
photo/video types you care about — Windows requires that one manual step.

## HEIC / HEIF photos

HEIF/HEIC (and AVIF where available) stills are decoded through Windows' own imaging
codec (WIC), the same stack Explorer uses. For those files Windows needs Microsoft's free
store extensions:

- **HEIF Image Extensions** (required for `.heic` / `.heif`)
- **HEVC Video Extensions** (required when the HEIF image is HEVC-coded, and for HEVC video fallback)

Everything else — JPEG, PNG, WebP, BMP, GIF, TIFF, RAW previews (CR2/NEF/ARW/DNG/…),
and video including **HEVC/H.265** in MP4/MKV/MOV/3GP containers (hardware-accelerated
through VLC when present) — works out of the box.

## Controls

| Input | Action |
|---|---|
| `←` / `→` | Previous / next photo or video |
| `Delete` or trash button (bottom bar) | Send current photo/video to the **Recycle Bin** (recoverable, like Explorer) |
| `Shift+Delete` | Delete permanently (no Recycle Bin) |
| Click a thumbnail in the bottom strip | Jump to that photo |
| Click the photo | Close (Picasa-style) |
| Double-click / `Space` | Toggle fit ↔ 1:1 actual pixels |
| Scroll wheel, `↑` / `↓` | Zoom in / out |
| Drag (when zoomed) | Pan |
| `R` | Rotate 90° |
| `F` | Show / hide the filmstrip |
| Video: click / `Space` | Play / pause |
| `Esc` or button `×` | Close |

Drop a photo, video or folder onto the window anytime to open it.

## Supported formats

- **Images:** JPEG, PNG, WebP, BMP, GIF, TIFF, ICO, QOI, TGA, PNM, CR2/CR3, NEF, ARW,
  DNG, ORF, RW2, RAF, PEF, SRW, HEIC/HEIF, AVIF
- **Video:** MP4, MKV, AVI, MOV, WMV, WebM, FLV, TS/MTS/M2TS, MPG/MPEG, 3GP/3G2, OGV,
  VOB, ASF, RMVB, DIVX, and raw HEVC (`.hevc` / `.h265` / `.265`) — via VLC when installed.

## Build from source

```powershell
cargo build --release
copy target\release\photust.exe .\photust.exe   # portable exe in the repo root
```

Requires a stable Rust toolchain (`rustup`). The release binary embeds the icon
(`assets\photust.rc`) and is a single self-contained exe for photos
(video needs VLC, system or bundled next to the exe).

## How it stays fast and light

- **DCT-scaled JPEG decoding via Windows WIC**: JPEG previews and thumbnail fallbacks are
  decoded directly at a 1/2, 1/4 or 1/8 rung instead of full resolution and then resized
  — roughly 2–2.5× faster and a fraction of the peak memory (no native-resolution buffer).
  When the next rung is more than 1.25× the requested target, the rung below is used if it
  is still at least 65% of the target: on a 3440 px ultrawide a 64 MP photo decodes the
  2320 px rung directly instead of decoding 4640 px and resampling it down.
- **Low-priority neighbour prefetch**: after the current photo is visible (and visible
  filmstrip thumbnails have finished), a separate below-normal-priority thread decodes
  the next and previous photos into the RAM cache, so pressing an arrow is an instant
  cache hit. The 140 ms idle pause means rapid arrow presses never start prefetch work,
  and a prefetch can never delay the photo the user actually navigated to.
- Decoding is **latest-wins**: rapid arrow presses never queue stale photos and never
  decode skipped ones. One decoder thread serves the photo on screen; thumbnail workers
  wait while the main photo decodes, so the filmstrip can't starve it.
- **Zero-copy texture upload**: decoded pixels are already an `Arc<ColorImage>`; the GPU
  texture is reused (`TextureHandle::set`) between photos instead of being recreated.
- EXIF orientation is applied **after** downscaling (and pure rotations are done by the
  GPU at draw time) — portrait phone photos avoid a second full-size pixel copy.
- Thumbnails use embedded EXIF previews when present, an on-disk cache otherwise
  (bounded), and only the filmstrip's visible thumbnails are decoded; the worker pool
  scales with CPU cores (2–6 workers) so cold huge-photo folders fill quickly.
- **Folder scanning runs on a worker thread**, so the first frame is immediate even for
  huge or slow folders. A built-in watcher (`FindFirstChangeNotificationW`) refreshes the
  list live — even while the window stays focused — and regaining focus still rescans as
  a fallback; the current photo stays anchored by path.
- EXIF orientation is applied **after** downscaling (and pure rotations are done by the
  GPU at draw time) — portrait phone photos avoid a second full-size pixel copy.
- **Adaptive preview resolution**: the preview budget follows the screen's physical
  longest edge (2560–3840 px): 1080p/1440p keep the fast 2048 rung, 4K keeps the native
  4096 rung for 12 MP photos. Zooming past the decoded rung lazily re-decodes at native
  resolution in place, so zoom/pan is untouched.
- Opaque non-JPEG paths (PNG/WebP/BMP/GIF/TIFF, RAW embedded previews, zune fallback)
  keep a 3-byte RGB intermediate through orientation and SIMD resize, widening only when
  written to the final texture — no full-size RGBA intermediate. Alpha images keep RGBA.
- Thumbnails use embedded EXIF previews when present, an on-disk cache otherwise
  (bounded), and only the filmstrip's visible thumbnails are decoded; the worker pool
  scales with CPU cores (2–6 workers) so cold huge-photo folders fill quickly.
- Video frames are handed off without copying (`Color32` buffer swap returned to libVLC
  after upload) and the upload buffer is reused frame to frame.
- A background update check (WinHTTP, silent on failure) shows a small "Update vX" hint
  when `main` carries a newer version; clicking opens the releases page.
- At most three full-size preview frames are kept in RAM (current + one neighbour on each
  side); prefetched frames wait in the bounded LRU so Next/Prev are instant after a pause.
- The version is shown bottom-left, so it's obvious which build is running.

## Project layout

```
photust.exe                  portable binary (repo root)
src/
  main.rs                    entry point, window setup
  app.rs                     UI, navigation, filmstrip, shortcuts, delete
  platform.rs                Recycle Bin / permanent delete (Windows shell)
  cache.rs                   latest-wins decode queues + thumbnail cache
  decoder.rs                 JPEG/HEIF/RAW decode pipelines, EXIF orientation, resize
  wic.rs                     Windows WIC: DCT-scaled JPEG + HEIF/HEIC/AVIF
  scanner.rs                 async folder scanning, natural sort, format classification
  watcher.rs                 live folder change notifications (Win32)
  update.rs                  background version check (WinHTTP)
  video.rs                   optional libVLC playback (system or bundled VLC)
  win_blur.rs                Picasa-style darkened desktop backdrop
assets/                      icon + Windows resource file
installer/
  Photust-Setup.ps1          friendly setup wizard (install / portable / uninstall)
  install-photust.ps1        underlying installer used by the wizard
.github/workflows/           CI release build
```

## License

MIT — see [LICENSE](LICENSE).
