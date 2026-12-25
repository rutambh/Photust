# Photust — End-to-End Review (v0.3.5)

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
        │                            latest-wins by generation; refresh on focus
        │  FolderWatcher (watcher.rs) FindFirstChangeNotificationW + 350 ms quiet debounce
        │  UpdateChecker (update.rs)   one-shot WinHTTP GET of main/Cargo.toml version
        │  load_current() / navigate()
        ├─ MediaCache (cache.rs)
        │     ├─ FullQueue ── 1 decoder thread ──▶ full_rx ──▶ reused GPU texture ("current_photo")
        │     │      latest-wins slot (photo actually navigated to only)
        │     ├─ PrefetchQueue ── 1 below-normal-priority thread ──▶ ±1 neighbours into LRU (cap 3)
        │     └─ 2–6 thumb workers ──▶ thumb_rx ──▶ GPU thumb textures (cap 120)
        │            embedded EXIF preview first, else WIC scaled decode
        │            on-disk cache (bounded to 2000 files)
        ├─ VideoPlayer (video.rs)  libvlc loaded lazily in background thread; optional
        └─ draw: backdrop → photo stage → caption → filmstrip → toolbar → notices → version
```

Threads: UI (egui + GL), 1 folder scanner, 1 full-image decoder, 1 below-normal-priority
neighbour prefetcher, 2–6 thumbnail workers, 1 one-shot VLC init, plus VLC's own threads.
Cross-thread communication uses channels; results are generation- or path-verified before
use so stale work after a folder switch or delete cannot alias onto the wrong photo.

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

**Tier 1 (remaining) — 0.3.4**

- **Adaptive preview resolution**: `MediaCache::set_max_dim` is updated every frame from
  the physical screen's longest edge, clamped 2560–3840. 1080p/1440p keep the 2048 rung;
  a 4K panel asks for 3840 and keeps the native 4096 DCT rung (the ≤1.25× post-resize
  skip avoids an extra resample pass). Steady-state RAM still bounded by the 2-frame LRU.
- **Lazy native-resolution decode on zoom**: when the shown photo is physically larger
  than its decoded buffer (zoom/1:1 or preview upscaled past its rung) the decoder
  re-runs once with `max_dim = u32::MAX`; the result replaces the preview in the LRU under
  the same index and zoom/pan are untouched. Never triggered while a thumbnail
  placeholder is on screen.
- **RGB-only intermediates**: `Pix::{Rgb, Rgba}` flows through orientation, mirrored-EXIF
  baking and `U8x3`/`U8x4` SIMD resize; `image`-crate opaque sources use `into_rgb8()`,
  zune-jpeg outputs `ColorSpace::RGB`, WIC's 24-bit JPEG output stays RGB. Color32
  conversion happens once at the end (or into opaque RGBA for thumbnails). Alpha sources
  keep RGBA (transparency test added). Removes a full-size RGBA buffer on every
  non-WIC path, a quarter of the peak bytes there.
- **Live folder watcher** (`src/watcher.rs`): per-folder `FindFirstChangeNotificationW`
  (non-recursive name/size/last-write/creation filter) on a worker thread waiting on
  the change handle plus a stop event. A 350 ms quiet period debounces bursts into one
  refresh scan; switching folders signals stop and starts a fresh watch; events arriving
  mid-scan stay dirty and run next. Focus refresh remains as a fallback (network shares).
  Unit tests cover new-file notification, unwatch, and folder switching.
- **In-app update hint** (`src/update.rs`): startup background thread fetches `Cargo.toml`
  from `main` via WinHTTP (automatic→default proxy fallback, 3–4 s timeouts, redirects,
  64 KB cap, HTTPS, status 200 only), parses the `[package] version` and semver-compares
  numerically. When newer, a small top-right pill "Update vX — open releases" appears;
  clicking opens the releases page. Any failure is silent. The parser/comparator have
  tests, plus an `#[ignore]` live-network smoke test.
- **Video frame pipeline**: libvlc writes RGBA straight into a `Vec<Color32>` (same bytes,
  `repr(transparent)`), `take_frame` swaps it with a recycled spare buffer under the lock
  (no 2 MB clone), the upload reuses `Arc<ColorImage>` once egui releases it, and old
  pixel buffers go back to the player's spare pool. `ColorImage::from_rgba_unmultiplied`
  (per-pixel premultiply pass) is gone.

**Real-folder performance pass (0.3.5)**

Reported on a real folder of 151 files (~1.15 GB, 142 JPGs including 64 MP
9280×6944 phone photos with no embedded EXIF thumbnail, 9 MP4s) on a 4-core/8-thread
laptop with an HDD and a 3440×1440 display at 125% scaling.

- **Why "Next" took ~0.5 s to clear the blurred placeholder:** the adaptive preview
  budget is 3440 px on this display. For a 64 MP JPEG the WIC rungs are 9280/4640/2320/1160;
  the old 75% threshold rejected the 2320 rung (67% of 3440), so WIC decoded the 4640 rung
  (~16 MP) and then resized it down to 3440×2574, converted 8.85 MP to `Color32` and
  uploaded that. Best-of-3 measured 325–465 ms per photo at 3440 (about the 0.5 s the
  user saw once upload/repaint is included), and the 35 MB frame filled the 2-frame LRU.
  Nothing prefetched the next photo.
- **Lower-rung threshold 75% → 65%**: on 3440 the 2320 rung (1736×2320, ~16 MB) is chosen
  directly with no post-resize; it still exceeds the fit-on-screen size in physical pixels,
  and zooming in still triggers the lazy native decode. 4K (3840) still keeps the 4640 rung
  because 2320 < 65%. Measured 64 MP preview: 203/169 ms (best of 3); 50 MP 6144×8192:
  175 ms; 24 MP 6000×4000: 143 ms.
- **In-place WIC pixel conversion**: `copy_pixels_at` swaps BGR→RGB / forces alpha in the
  buffer it already allocated instead of building a second full-frame `Vec`.
- **Neighbour prefetch**: a separate below-normal-priority thread decodes the next photo
  first, then the previous one, into a 3-frame LRU (current + both neighbours). It starts
  140 ms after the current photo becomes visible and only once visible filmstrip
  thumbnails are done, so it never competes with the main decode, native zoom decode or a
  cold thumbnail burst. Plans are generation-cancelled on navigation/folder change, stale
  results are dropped, and prefetch failures are remembered so broken files aren't
  retried. After the pause, Next/Prev are RAM-cache hits (GPU upload only). Worst-case
  frame RAM drops from ~70 MB (2 × 35 MB at 3440) to ~48 MB (3 × 16 MB at 2320).
- **Thumbnail throughput**: worker pool scales `cores × 3/4` clamped 2–6 (was cores/2
  clamped 2–4; 6 workers on 8 threads). 12 cold no-EXIF 64 MP fallback thumbs: 4 workers
  544 ms → 6 workers 416 ms → 8 workers 384 ms. The other 100 JPGs in the folder use
  embedded EXIF thumbs (<1 ms). Unit test added for prefetch ordering and cached-skip.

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

v0.3.4 leaves the 12 MP JPEG path unchanged; it extends the 4K case to the native 4096 rung
(no post-resize pass), makes non-WIC opaque decodes RGB-only until the final Color32
write (~25% less peak on those paths), and removes the video per-frame clone/premultiply.

v0.3.5 targets very large (24–64 MP) JPEGs on high-DPI ultrawides: a real 64 MP
(9280×6944) JPEG preview at a 3440 budget goes from 325–465 ms (4640 rung + resize to
3440×2574, ~35 MB `Color32`) to 169–203 ms (2320 rung directly, 1736×2320, ~16 MB
`Color32`). With the neighbour prefetcher warm, Next/Prev are RAM-cache hits (texture
upload only), and worst-case frame RAM is ~48 MB (3 × 16 MB) instead of ~70 MB
(2 × 35 MB). Cold no-EXIF fallback thumbnails run 6-wide instead of 4-wide.

**Takeaway:** steady-state is lean and the biggest spikes are gone. Remaining memory is
mostly the unavoidable 2-frame LRU plus CPU/GPU copies inherent to `ColorImage` and
OpenGL upload.

---

## 4. Remaining risks & bugs to watch

1. **Installed copy drift.** Still possible for the same version if a build is run from
   the repo root without re-running the installer. The version label, the update hint
   (only newer on `main`) and CI artifacts mitigate it; an installer hash compare would
   close it fully.
2. **HEIF orientation.** WIC returns stored frame pixels; iPhone HEIC may carry
   container `irot`/EXIF rotation. Needs verification with a real portrait HEIC; may
   need a WIC flip-rotator or EXIF pass for HEIF.
3. **HEIF error UX.** If Store extensions are missing the error is clear, but a
   one-click "open in Photos" fallback would be friendlier.
4. **Watcher is non-recursive and best-effort.** Matches the non-recursive scan, so
   subfolder changes don't refresh (by design). Network shares may not deliver
   notifications — focus refresh stays as fallback; a re-arm failure ends the watch until
   the folder is reopened.
5. **Lazy full-res is one-shot per view.** It requests native resolution once per photo
   view when zoom exceeds the decoded buffer; it does not downgrade after zooming back
   out (the 3-frame LRU keeps it until navigating away, evicting a prefetched neighbour).
6. **Fallback decoders still read whole files / full frames.** RAW scans the whole file
   for the largest embedded JPEG (un-mapped); non-JPEG still decodes the full frame
   before downscaling (now RGB when opaque). Memory-mapped/streamed RAW scanning and
   decode-time downscaling would cut these.
7. **Video aspect & stop.** Frames are still letterboxed inside the fixed 16:9
   `960×540` target (no libvlc size/format negotiation yet), and `stop/start` calls
   libvlc synchronously on the UI thread (this VLC 3.0.24 DLL lacks `stop_async`).
8. **Thumbnail cache is uncompressed RGBA** (96 px → ~27 KB each, 2000 files ≈ 54 MB)
   and fixed 96 px; on high-DPI displays 2× the 58×36 slot would look sharper.
9. **Scanning** is off the UI thread now, but a single worker still can't cancel an
   in-progress slow network scan; a new folder waits for it to finish before scanning.
   Splitting or passing cancellation would help on flaky shares.
10. **No clippy/fmt gate, no logs, no panic hook.** Tests run in CI now; lint/format
    gating and a lightweight rotating log would catch more and aid field reports.
11. **Update check needs network and only compares `main`'s version.** It is one HTTPS
    GET at startup, silent when offline; it does not download or install anything.
12. **Minor UX:** no rename (F2), multi-select (Ctrl/Shift), sort options (date/size),
    slideshow, Home/End/PageUp/Down, EXIF panel, copy path; `R` rotation is view-only;
    no single-instance IPC (double-click spawns a second window).

---

## 5. Improvement roadmap (ranked by impact on speed + memory)

### Done in 0.3.3

- Scaled JPEG decode through WIC DCT rungs (preview + thumbnail fallback).
- Zero-copy `Arc<ColorImage>` upload and `TextureHandle::set` texture reuse.
- Async folder scan, refresh on focus, path-anchored reconciliation.
- Version label + installer version + unit tests in CI.

### Done in 0.3.4 (remaining Tier 1)

- Adaptive preview resolution (physical screen edge, 2560–3840) + native-res lazy decode
  on zoom; the 4096 rung on 4K is kept without a post-resize pass.
- RGB-only intermediates for zune/`image`/opaque WIC outputs; one-pass Color32 conversion.
- Live folder watcher (`FindFirstChangeNotificationW`, 350 ms debounce) plus focus
  fallback.
- Video frame handoff without cloning, recycled upload buffers, no premultiply pass.
- In-app update hint via silent WinHTTP check of `main/Cargo.toml` version.

### Done in 0.3.5 (real huge-photo folder)

- WIC lower-rung acceptance 75% → 65%: 3440 ultrawide decodes 64 MP JPEGs at the 2320 rung
  directly, no 4640-rung decode + resize pass; 4K still takes the upper rung.
- In-place BGR→RGB / alpha conversion in WIC buffers (no second full-frame allocation).
- Below-normal-priority neighbour prefetch with 140 ms idle debounce and thumbnail-priority
  gating, generation cancellation on navigation/folder changes, failed-file memory.
- 2–6 thumbnail workers. Unit test for prefetch ordering and cached-skip.

### Next — biggest remaining levers

1. **HEIF rotation verification** with real portrait iPhone samples (`irot`/EXIF).
2. **High-DPI thumbnails**: decode to 2× slot size, store compressed (JPEG/WebP) in the
   disk cache; prefetch only one screen width beyond the strip.
3. **RAW without whole-file buffering**: stream-scan for the largest embedded JPEG or
   memory-map the file; decode-time downscaling for large non-JPEG stills.
4. **Video aspect ratio** via format/size negotiation and background stop/start where
   the VLC version supports it.
5. **Feature basics users expect:** rename (F2), sort order (date/name), multi-select
   with `Ctrl`/`Shift`, slideshow (`F5`), EXIF/caption panel toggle, copy path.
6. **Single instance:** forward a second launch's file argument to the running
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

- The app's architecture matches the goals: one latest-wins decoder, a low-priority ±1
  prefetcher into a bounded 3-frame LRU, lean GPU caches, sub-ms warm thumbnails, optional
  VLC, and now DCT-scaled JPEG decode for both previews and thumbnail fallbacks.
- **For speed:** scaled decode delivered the largest win (preview ~132 → ~60 ms,
  thumbnail fallback ~113 → ~43 ms on a 12 MP JPEG); v0.3.4 added adaptive resolution for
  high-DPI/4K displays, a live folder watcher, lazy native decode on zoom, and a copy-free
  video frame handoff. v0.3.5 cuts 64 MP previews at a 3440 budget from ~325–465 ms to
  ~170–200 ms and makes paused Next/Prev RAM-cache hits via background prefetch.
- **For memory:** per-decode peak dropped from ~70 MB to ~25 MB; steady state is
  ≈35 MB RAM + ≈16 MB VRAM (huge-photo preview frames are now ~16 MB each, 3-frame LRU
  ≈48 MB worst case instead of ~70 MB). Opaque non-WIC paths are RGB through resize (no
  RGBA intermediate); a compressed high-DPI thumbnail cache and mapped RAW scanning are
  the next easy wins.
- **For reliability:** tests cover EXIF 1–8, scaled rung path, thumbnail fallback,
  natural sort, RGB/RGBA intermediates, alpha preservation, the folder watcher and the
  update version parser; after that, verify HEIC orientation and gate clippy/fmt.
