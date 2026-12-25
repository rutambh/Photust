# Photust — End-to-End Review (v0.3.2)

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
        │  scan_target()  (scanner.rs)  directory listing + natural sort
        │  load_current() / navigate()
        ├─ MediaCache (cache.rs)
        │     ├─ FullQueue ── 1 decoder thread ──▶ full_rx ──▶ GPU texture ("current_photo")
        │     │      latest-wins slot; no neighbor prefetch
        │     └─ 2–4 thumb workers ──▶ thumb_rx ──▶ GPU thumb textures (cap 120)
        │            embedded EXIF preview first, else downscaled decode
        │            on-disk cache (bounded to 2000 files)
        ├─ VideoPlayer (video.rs)  libvlc loaded lazily in background thread; optional
        └─ draw: backdrop → photo stage → caption → filmstrip → toolbar → notices
```

Threads: UI (egui + GL), 1 full-image decoder, 2–4 thumbnail workers, 1 one-shot VLC
init, plus VLC's own threads. Cross-thread communication is via bounded channels;
results are path-verified before use so stale work after a folder switch or delete
cannot alias onto the wrong photo.

### Tech stack

| Layer | Choice | Assessment |
|---|---|---|
| Language / build | Rust 2021, `opt-level=3`, thin LTO, 1 codegen unit, stripped | 7.5 MB single exe; excellent fit for speed + memory goals |
| GUI | `eframe` / `egui` 0.29, `glow` (OpenGL) | Very fast to iterate; immediate mode redraws only on demand; no retained widget tree (low RAM). Native menus/dialogs not included (custom-drawn toolbar). |
| JPEG | `zune-jpeg` (SIMD) | Fast pure-Rust baseline; **no decode-time DCT scaling** — see roadmap |
| Other stills | `image` 0.25 | Correctness fallback; slower than zune for JPEG |
| Resize | `fast_image_resize` 5 (convolution bilinear) | SIMD, good quality/speed for downscale |
| EXIF | `kamadak-exif` | Orientation only; small cost |
| HEIF/HEIC/AVIF | Windows WIC (`windows` 0.58, `src/heif_wic.rs`) | Uses OS codecs (needs Store *HEIF*/*HEVC* extensions); zero binary bloat |
| Video | `libvlc` via `libloading`, optional | Hardware decode, keeps exe tiny; not bundled (portable-friendly) |
| Thumbnails | embedded EXIF JPEG previews + bounded disk cache (`%LOCALAPPDATA%\photust\cache\thumbs`) | Sub-ms warm path; fallback pays a full decode |
| Installer | PowerShell wizard + Windows Shell registry | Install / portable / uninstall; no MSI/NSIS dependency |
| CI | GitHub Actions (`windows-latest`) | Builds + attaches portable exe/zip to releases |

---

## 2. What was fixed in the last two rounds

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

---

## 3. Current cost model (approximate, from synthetic 3072×4096 EXIF-6 JPEG)

| Path | Time | Peak extra memory |
|---|---|---|
| EXIF thumbnail hit (filmstrip or placeholder) | < 1 ms | ~27 KB per thumb |
| Thumbnail disk-cache hit | ~0.5–1 ms | 27 KB |
| Thumbnail fallback (no embedded EXIF thumb) | ~113 ms (per worker) | file bytes + native RGBA + tiny dest |
| Full decode 12 MP → 2560 px | ~136 ms | file bytes (~4–15 MB) + native RGBA (~48 MB) + dest (~20 MB) |
| Texture upload 2560×1920 RGBA | few ms | +20 MB `ColorImage` copy, 20 MB VRAM |
| Steady state | — | LRU 2×~20 MB RAM + 20 MB current VRAM + ≤3.3 MB thumbs VRAM + backdrop ≤8 MB |

**Takeaway:** steady-state is already lean. The remaining spikes are
(a) native-resolution decode buffers, (b) the extra RGBA copy before texture upload,
(c) thumbnail fallbacks doing full decodes. All three are addressable.

---

## 4. Remaining risks & bugs to watch

1. **Installed copy drift (proven issue).** Installing copies the exe; rebuilding
   does not update `%LOCALAPPDATA%\Programs\Photust`. Mitigate: show version in UI,
   add "Check for updates"/auto-refresh installed copy, or have the installer
   compare hashes.
2. **HEIF orientation.** WIC returns stored frame pixels; iPhone HEIC rotates via
   container `irot`/EXIF. Needs testing with a real portrait HEIC; may need a WIC
   flip-rotator / manual EXIF pass.
3. **HEIF error UX.** If Store extensions are missing, the error is clear, but a
   one-click "open in Photos" fallback would be friendlier.
4. **No live folder refresh.** Files added/removed outside Photust only appear after
   reopening. A debounced folder watcher (or refresh on window focus) would help.
5. **Scan is synchronous at startup/open.** 10k+ files on a network/OneDrive share
   can stall the first frame. Move scan to a worker.
6. **Thumbnail fallback cost.** JPEGs without EXIF thumbs still pay a full decode
   (~100 ms each). WIC's JPEG decoder supports scaled decode; or libjpeg-turbo
   (`mozjpeg`) gives DCT scaling.
7. **Video path allocation churn.** Every VLC frame clones the 2 MB buffer, converts
   to `ColorImage` (another 2 MB) and re-uploads. Ring-buffer + preallocated
   conversion would cut allocations/CPU. Aspect is letterboxed inside 16:9.
   Stop/play call libvlc synchronously on the UI thread.
8. **Texture churn.** Each photo creates a new GL texture and destroys the old one;
   reuse via `TextureHandle::set` avoids fragmentation and allocation.
9. **Fixed 2560 px cap.** Soft on 4K/5K fullscreen or beyond 1:1 zoom. Could adapt
   the cap to monitor size/DPI and decode full-res on demand for zoom.
10. **No tests/CI lint, no logs.** `cargo clippy`/`fmt` not gated; no rotating log
    for field diagnostics. Unit tests for natural sort, orientation maths and cache
    invalidation are cheap wins.
11. **Minor UX:** no rename, multi-select, sort options (date/size), slideshow,
    Home/End/PageUp/Down; `R` rotation is view-only; no single-instance IPC
    (double-click spawns a second window).

---

## 5. Improvement roadmap (ranked by impact on speed + memory)

### Tier 1 — biggest levers

1. **Scaled JPEG decode (the #1 win).** Decode directly at target size instead of
   full-res-then-resize:
   - Thumbnails: WIC `IWICBitmapSourceTransform::CopyPixels` desired-size (JPEG DCT
     scaling 1/2, 1/4, 1/8) or `mozjpeg`/libjpeg-turbo scaled decode → roughly
     4–10× faster fallback thumbs and tiny peak buffers.
   - Full preview: decode at 1/2 (or nearest above target) first, resize down.
     A 12 MP photo would need 12 MB instead of 48 MB for the native buffer, and
     decode faster. Keep full-res only for on-demand 1:1 zoom.
2. **Decode to RGB (`ColorSpace::RGB`), not RGBA.** `fast_image_resize` supports
   `U8x3`. Native 12 MP buffer drops 48 → 36 MB; color-convert only after resize.
   Combined with (1), peak per-decode should fall from ~90 MB to ~25–35 MB.
3. **Update story for installed copies.** Version label + update check; installer
   re-run from a new exe; avoids the exact stale-binary confusion seen here.
4. **Async scan + folder watcher.** Never block first paint; refresh list on focus
   or file-system event (debounced), keeping `current` anchored by path.
5. **Reuse GPU textures** (`TextureHandle::set`) and preallocated upload buffers;
   avoids per-photo texture creation and one transient 20 MB `ColorImage` copy
   (convert straight into a reusable buffer).

### Tier 2 — polish & further gains

6. **Thumbnails:** request size based on DPI (e.g. 2× the 58×36 slot), store
   compressed (JPEG/WebP) on disk or keep 96 px; prefetch thumbnails only one screen
   width beyond the strip rather than everything visible on ultrawides.
7. **Video:** ring-buffered frame handoff (zero per-frame allocation), background
   stop/start, true frame aspect ratio, optional bundled VLC instructions in UI.
8. **Monitor-adaptive `max_dim`:** `max(2560, monitor_width_px)` and decode higher
   resolution lazily when the user zooms past 100% of the preview texture.
9. **HEIC orientation verification** with real iPhone samples; fall back to EXIF in
   the file if WIC doesn't rotate.
10. **Feature basics users expect:** rename (F2), sort order (date/name), multi-select
    with `Ctrl`/`Shift`, slideshow (`F5`), EXIF/caption panel toggle, copy path.
11. **Single instance:** forward a second launch's file argument to the running
    window via named pipe, so double-clicking many photos doesn't spawn processes.

### Tier 3 — engineering hygiene

12. `cargo clippy` + `cargo fmt --check` in CI; a few unit tests (orientation
    transforms, natural sort, cache path guard).
13. Lightweight rotating log + panic hook (diagnose user reports).
14. Code-sign the release exe to silence SmartScreen.
15. Optional: custom wgpu backend later, only if OpenGL fallback on odd drivers
    becomes a problem; eframe already supports it.

---

## 6. Summary answer to "how can we improve?"

- The app's architecture already matches the goals: one latest-wins decoder, RAM
  bounded to two frames, lean GPU caches, sub-ms warm thumbnails, optional VLC.
- **For speed:** scaled JPEG decode (WIC/mozjpeg) is the largest remaining win, for
  both the preview and the filmstrip fallback. After that, texture reuse and async
  scanning remove the last visible delays.
- **For memory:** RGB-only decode + scaled decode cuts per-photo peak roughly in
  half or better; `TextureHandle::set` removes transient upload copies; everything
  steady-state is already small (≈40 MB photo RAM + 20 MB VRAM).
- **For reliability:** fix the installed-copy update path (root cause of "Delete not
  working"), verify HEIC orientation, add a folder watcher, and add a minimal test
  + lint gate so regressions are caught.
