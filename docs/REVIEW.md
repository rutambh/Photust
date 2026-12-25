# Photust — End-to-End Review (v0.3.3)

Scope: whole app, stack, data flow, memory and speed budgets, remaining risks and a
prioritised improvement roadmap. Primary goals: **fastest image loading** and
**minimal memory consumption**.

---

## 1. Architecture at a glance

```
main.rs
  ├─ win_blur::capture_screen_rgba()      one desktop grab at startup (backdrop)
  ├─ decoder::resize_rgba_fast(...,1920)  cap backdrop memory
  └─ eframe/egui window ── PhotustApp (app.rs, UI thread)
        │  ScanService (scanner.rs)  worker thread: directory listing + natural sort
        │                            latest-wins by generation; refresh on window focus
        │  load_current() / navigate()
        ├─ MediaCache (cache.rs)
        │     ├─ FullQueue ── 1 decoder thread ──▶ full_rx ──▶ reused GPU texture ("current_photo")
        │     │      latest-wins slot; no neighbor prefetch
        │     └─ 2–4 thumb workers ──▶ thumb_rx ──▶ GPU thumb textures (cap 120)
        │            embedded EXIF preview first, else WIC scaled decode
        │            on-disk cache (bounded to 2000 files)
        ├─ VideoPlayer (video.rs)  libvlc loaded lazily in background thread; optional
        └─ draw: backdrop → photo stage → caption → filmstrip → toolbar → notices → version
```

Threads: UI (egui + GL), 1 folder scanner, 1 full-image decoder, 2–4 thumbnail workers,
1 one-shot VLC init, plus VLC's own threads. Cross-thread communication uses channels;
results are generation- or path-verified before use so stale work after a folder switch or
delete cannot alias onto the wrong photo.

### Tech stack

| Layer | Choice | Assessment |
|---|---|---|
| Language / build | Rust 2021, `opt-level=3`, thin LTO, 1 codegen unit, stripped | 7.5 MB single exe; excellent fit for speed + memory goals |
| GUI | `eframe` / `egui` 0.29, `glow` (OpenGL) | Very fast to iterate; immediate mode redraws only on demand; no retained widget tree (low RAM). Native menus/dialogs not included (custom-drawn toolbar). |
| JPEG | Windows WIC DCT-scaled decode, `zune-jpeg` / `image` fallback | Scaled rung decode for previews and thumbnail fallbacks; pure-Rust fallback if WIC declines a file |
| Other stills | `image` 0.25 | Correctness fallback; streamed from file |
| Resize | `fast_image_resize` 5 (convolution bilinear) | SIMD, good quality/speed for downscale |
| EXIF | `kamadak-exif` | Orientation only; first 256 KB read |
| HEIF/HEIC/AVIF | Windows WIC (`windows` 0.58, `src/wic.rs`) | Uses OS codecs (needs Store *HEIF*/*HEVC* extensions); zero binary bloat |
| Video | `libvlc` via `libloading`, optional | Hardware decode, keeps exe tiny; not bundled (portable-friendly) |
| Thumbnails | embedded EXIF JPEG previews + bounded disk cache (`%LOCALAPPDATA%\photust\cache\thumbs`) | Sub-ms warm path; fallback uses WIC scaled decode |
| Installer | PowerShell wizard + Windows Shell registry | Install / portable / uninstall; no MSI/NSIS dependency |
| CI | GitHub Actions (`windows-latest`) | Runs unit tests, builds + attaches portable exe/zip to releases |

---

## 2. What changed

**Navigation speed / memory (0.3.0)**

- Downscale **before** EXIF orientation; pure rotations (3/6/8) done by GPU mesh.
  Removed a full-size CPU copy (~50 MB, tens of ms) on every portrait phone photo.
- Single latest-wins decoder thread instead of 2 workers + ±1 full-res neighbour
  prefetch (prefetch stole CPU from the on-screen photo and held extra ~20 MB frames).
- Thumb workers wait while the main decode is running (main preview never starved);
  worker count scales with cores (2–4); thumbs ordered by distance from current.
- RAM LRU reduced to 2 full frames (current + previous).
- Disk thumb cache bounded (2000 files, pruned in background).

**Delete + robustness (0.3.1 / 0.3.2)**

- `Delete` / trash button → Recycle Bin (`SHFileOperationW`, `FOF_ALLOWUNDO`);
  `Shift+Delete` → permanent. Uses per-event modifiers (frame-level modifier state
  read "no shift" when Shift released in the same frame).
- **Why it appeared broken:** shortcuts launched the *installed* copy from
  `%LOCALAPPDATA%\Programs\Photust` (old build). Root exe was new; installed copy
  was not. Re-running the installer refreshed it — same hashes, Delete verified.
- Failed deletes/decodes now show a red toast **above** the photo. Previously the
  error text only rendered when no texture existed, so a failure looked like
  "nothing happened".
- Stale async errors are path-checked like results (no cross-folder aliasing).
- `open_target` resets `loading_index` (empty folder previously kept repainting at
  60 Hz). Mirrored EXIF orientations 4/5/7 implemented. "VLC not found" message.
- Backdrop capped at 1920 px longest edge (~33 MB → ~8 MB on 4K).

**Tier 1 improvements (0.3.3)**

- **Scaled JPEG decode via WIC** (`src/wic.rs`): `IWICBitmapSourceTransform` produces
  a DCT-scaled rung (1/1, 1/2, 1/4, 1/8) directly — no native-resolution buffer.
  - Preview target 2560 on a 12 MP (4096×3072) photo: picks the 2048×1536 rung.
  - Thumbnail target 96: picks the 512×384 rung, then downscales to 96.
  - The Windows JPEG codec answers a 32bppRGBA request with **24bppBGR**; the
    converter handles 24/32-bit RGB/BGR/RGBA/BGRA/PBGRA explicitly (a unit test
    caught this before release — silent channel/stride corruption otherwise).
  - Any WIC failure falls back to the previous `image`/zune path.
- **Zero-copy texture reuse**: `DecodedImage` carries `Arc<ColorImage>`; the UI calls
  `TextureHandle::set` on the existing `current_photo` texture instead of creating a
  new GL texture and converting RGBA→Color32 on the UI thread.
- **Async folder scanning**: `ScanService` runs `scan_target` on a worker thread with a
  latest-wins generation counter; first paint is immediate even on slow/huge folders
  ("Loading folder…" card).
- **Refresh on focus**: returning to the window rescans the folder (debounced ≥1.5 s
  after open). Lists identical → nothing touched; changed → current photo anchored by
  path, edited/replaced files re-decoded, deleted current falls to the next item.
  In-flight refresh results are cancelled by local deletes.
- **Version label** bottom-left (`Photust v0.3.3`) + installer `DisplayVersion` 0.3.3,
  making stale-install issues immediately visible.
- **Unit tests** (`cargo test`, wired into CI): EXIF orientations 1–8 through the real
  decode pipeline + simulated GPU rotation, scaled-preview rung and dimensions,
  thumbnail fallback, natural sort.

---

## 3. Current cost model (synthetic 4096×3072 EXIF-6 JPEG, 3.87 MB, best of runs)

| Path | v0.3.2 | v0.3.3 | Peak decode memory (v0.3.3) |
|---|---|---|---|
| EXIF thumb hit (filmstrip / placeholder) | < 1 ms | < 1 ms | ~27 KB per thumb |
| Thumbnail disk-cache hit | ~0.5–1 ms | ~0.5–1 ms | 27 KB |
| Thumbnail fallback (no EXIF thumb) | ~113 ms | **~43 ms** (512×384 rung → 96) | ~1.4 MB (0.6 MB BGR + 0.8 MB RGBA) |
| Full preview (target 2560) | ~132 ms | **~60 ms** (2048×1536 rung) | ~22–25 MB (9.4 MB BGR + 12.6 MB RGBA + ColorImage) |
| Texture upload | new texture + 20 MB RGBA copy | reuse via `set`, zero copy | 12.6 MB VRAM |
| Steady state | LRU 2×~20 MB RAM + 20 MB VRAM | LRU 2×~12.6 MB RAM + 12.6 MB VRAM + thumbs ≤3.3 MB + backdrop ≤8 MB | ≈ 35 MB RAM + ≈ 16 MB VRAM |

Full-path speedup ≈ 2.2×, thumbnail fallback ≈ 2.6×; peak decode memory fell from ~70 MB
to ~25 MB. Warm thumbnails and EXIF thumbnails are unchanged (<1 ms).

**Takeaway:** steady-state is lean and the biggest spikes are gone. Remaining memory is
mostly the unavoidable 2-frame LRU plus CPU/GPU copies inherent to `ColorImage` and
OpenGL upload.

---

## 4. Remaining risks & bugs to watch

1. **Installed copy drift.** Still possible if a future build is run from the repo root
   without re-running the installer. The version label and CI artifacts help; an
   in-app update check or installer hash compare is still worth adding.
2. **HEIF orientation.** WIC returns stored frame pixels; iPhone HEIC may carry
   container `irot`/EXIF rotation. Needs verification with a real portrait HEIC; may
   need a WIC flip-rotator or EXIF pass for HEIF.
3. **HEIF error UX.** If Store extensions are missing the error is clear, but a
   one-click "open in Photos" fallback would be friendlier.
4. **Refresh only on focus, not a live watcher.** Files added/removed while Photust is
   already focused appear only after switching away and back (or reopening). A debounced
   `ReadDirectoryChangesW` watcher would close this gap without polling.
5. **Rung choice can undershoot the 2560 cap.** On a 1440p/4K display the 2048 rung is
   used for a 12 MP photo (80% of target): crisp at 1080p, slightly upscaled at 1440p.
   Tune the 75% threshold or adapt to monitor size/DPI, and decode full-res on demand
   for deep zoom.
6. **Fallback decoders still full-res RGBA.** Non-JPEG formats, RAW embedded previews
   and the rare WIC-failure JPEG path read full frames and convert RGBA→Color32
   (double buffer transiently). RAW also reads the whole file into memory to find the
   embedded preview. RGB-only resize (`U8x3`) and memory-mapped/streamed RAW scanning
   would cut these.
7. **Video path allocation churn.** Every VLC frame clones the ~2 MB buffer, converts
   to `ColorImage` (another 2 MB) and re-uploads. Ring-buffer + preallocated conversion
   would cut allocations/CPU. Aspect is letterboxed inside 16:9. Stop/play call libvlc
   synchronously on the UI thread.
8. **Thumbnail cache is uncompressed RGBA** (96 px → ~27 KB each, 2000 files ≈ 54 MB)
   and fixed 96 px; on high-DPI displays 2× the 58×36 slot would look sharper.
9. **Scanning** is off the UI thread now, but a single worker still can't cancel an
   in-progress slow network scan; a new folder waits for it to finish before scanning.
   Splitting or passing cancellation would help on flaky shares.
10. **No clippy/fmt gate, no logs, no panic hook.** Tests run in CI now; lint/format
    gating and a lightweight rotating log would catch more and aid field reports.
11. **Minor UX:** no rename (F2), multi-select (Ctrl/Shift), sort options (date/size),
    slideshow, Home/End/PageUp/Down, EXIF panel, copy path; `R` rotation is view-only;
    no single-instance IPC (double-click spawns a second window).

---

## 5. Improvement roadmap (ranked by impact on speed + memory)

### Done in 0.3.3

- Scaled JPEG decode through WIC DCT rungs (preview + thumbnail fallback).
- Zero-copy `Arc<ColorImage>` upload and `TextureHandle::set` texture reuse.
- Async folder scan, refresh on focus, path-anchored reconciliation.
- Version label + installer version + unit tests in CI.

### Tier 1 — next biggest levers

1. **Adaptive preview resolution.** `max_dim` = max(2560, monitor long edge in physical
   pixels); allow the 1/1 rung on 4K/5K monitors or when zooming past the rung's
   resolution, and decode full-res lazily on zoom. Also tune the 75% rung threshold
   (e.g. prefer the rung above when it is ≤ 1.5× target instead of ≤ 1.25×).
2. **RGB-only intermediate buffers** for zune/RAW/`image` fallbacks (`U8x3` resize,
   convert to RGBA only after resizing) and output directly into `Color32` where
   possible to remove the RGBA→Color32 double buffer.
3. **Live folder watcher** (`ReadDirectoryChangesW`, debounced) replacing/augmenting
   focus refresh; keeps the list current while the window stays focused.
4. **Video frame pipeline**: ring-buffered handoff, background start/stop, true frame
   aspect ratio, no per-frame `Vec` clone.
5. **In-app update/version story**: check GitHub releases for `v0.3.x` and show an
   "update available" hint; avoids stale installed copies for good.

### Tier 2 — polish & further gains

6. **High-DPI thumbnails**: decode to 2× slot size, store compressed (JPEG/WebP) or
   quantized in the disk cache; prefetch only one screen width beyond the strip.
7. **HEIC orientation verification** with real iPhone samples; EXIF/`irot` fallback
   if WIC doesn't rotate.
8. **RAW without whole-file buffering**: stream-scan for the largest embedded JPEG or
   memory-map the file; skip the `read_to_end` for 50 MB+ raws.
9. **Feature basics users expect:** rename (F2), sort order (date/name), multi-select
   with `Ctrl`/`Shift`, slideshow (`F5`), EXIF/caption panel toggle, copy path.
10. **Single instance:** forward a second launch's file argument to the running
    window via named pipe, so double-clicking many photos doesn't spawn processes.

### Tier 3 — engineering hygiene

11. `cargo clippy` + `cargo fmt --check` in CI; more unit tests (cache path guard,
    refresh reconciliation, WIC format conversion edge cases).
12. Lightweight rotating log + panic hook (diagnose user reports).
13. Code-sign the release exe to silence SmartScreen.
14. Optional: custom wgpu backend later, only if OpenGL fallback on odd drivers
    becomes a problem; eframe already supports it.

---

## 6. Summary answer to "how can we improve?"

- The app's architecture matches the goals: one latest-wins decoder, RAM bounded to two
  frames, lean GPU caches, sub-ms warm thumbnails, optional VLC, and now DCT-scaled
  JPEG decode for both previews and thumbnail fallbacks.
- **For speed:** scaled decode delivered the largest win (preview ~132 → ~60 ms,
  thumbnail fallback ~113 → ~43 ms on a 12 MP JPEG); next is adaptive resolution for
  high-DPI/4K displays and live folder watching.
- **For memory:** per-decode peak dropped from ~70 MB to ~25 MB; steady state is
  ≈35 MB RAM + ≈16 MB VRAM. RGB-only intermediates for non-JPEG/RAW paths and a
  compressed thumbnail cache are the remaining easy wins.
- **For reliability:** tests now cover the tricky parts (EXIF 1–8, scaled rung path,
  thumbnail fallback, natural sort) and run in CI; after that, verify HEIC orientation,
  add a live watcher, and gate clippy/fmt + logging.
