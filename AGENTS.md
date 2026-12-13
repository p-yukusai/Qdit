# Agent notes for Qdit

This file is for coding agents working in this repository. Keep changes aligned
with the existing architecture, and preserve project-file compatibility.

## Project at a glance

Qdit is a Rust 2024 desktop video editor built with GPUI (from the pinned Zed
revision) and FFmpeg. It is a GUI binary with CLI subcommands, not a library.

- Entry point: `src/main.rs`
- Editor/UI: `src/app.rs`
- Timeline data model: `src/model.rs`
- Media probing and still images: `src/media.rs`
- Asset cache, thumbnails, filmstrips, waveforms: `src/assets.rs`
- FFmpeg process management and decoders: `src/ff.rs`
- CPU compositor: `src/render.rs`
- Audio mixing: `src/audio.rs`
- Export pipeline: `src/export.rs`
- Preview worker: `src/preview.rs`
- Motion tracking: `src/tracking.rs`
- OS integration: `src/integration.rs`
- Per-OS helpers: `src/platform.rs`
- Windows thumbnail COM provider: `src/integration/windows_thumbnail.rs`
- macOS Quick Look generator: `src/integration/macos_thumbnail.m`

## Build and test

Use the pinned toolchain from `rust-toolchain.toml`.

```sh
cargo check --offline
cargo test --offline
cargo fmt -- --check
cargo clippy --offline
cargo build --release --offline
```

Release/package scripts:

```bat
scripts\build.bat                    :: Windows build + tests
scripts\build.bat -Installer         :: build + zip + Inno Setup installer
```

```sh
scripts/build-release.sh --package   # macOS/Linux build + archive
```

`build.rs` embeds FFmpeg binaries on Windows and compiles the Windows thumbnail
DLL and macOS Quick Look generator on their native platforms. Do not remove the
embedded FFmpeg assets from Git: they are required for self-contained releases.

## Important invariants

### Project files

- `.qdit` is the binary container; `.json` remains for legacy/human-readable
  projects. `Project::load`/`load_with_thumbnail` auto-detect the format.
- New `Project`/`Clip`/`TransformKey`/`MotionTrack` fields must use
  `#[serde(default)]` or an explicit default function so older projects load.
- The binary container embeds a BMP thumbnail of the first frame. Thumbnail
  handlers, the CLI and the project viewer depend on that layout.
- `Project::to_json_pretty` is used by the properties CLI. Keep it valid JSON.

### Preview and playback

- Playback waits for the first preview frame and starts audio after the playback
  thread has rendered its first frame. Do not start the audio clock earlier; it
  causes initial skipped frames.
- Preview/playback frame presentation uses `preview_shown`; keep it updated when
  changing playback or the motion overlays will lead the picture.
- `PreviewWorker` coalesces requests. Do not queue frames in the UI.

### Audio

- Audio mixes are expensive. `mark_dirty` must preserve the cached mix when the
  audio-only signature is unchanged; visual edits must not trigger a remix.
- Audio mixes are debounced through `audio_mix_due` and `tick_audio_mix`.
- `audio::mix_key` defines what invalidates a mix. Update it when adding a field
  that affects rendered audio.

### Transforms and keyframes

- Transform values exist on both `Clip` and `TransformKey`, with interpolation
  in `TransformSample`: scale, rotation, offset, opacity, skew, morph_x/morph_y.
- `upsert_transform_key_full` updates transform data without destroying gain or
  opacity keys. `set_gain_at` and opacity edits must preserve skew/morph fields.
- Key sync (`KeySyncBias`) includes skew and morph; keep relative/absolute sync
  consistent.
- The compositor and gizmo must use the same transform ordering:
  morph → skew → rotation → offset.

### Motion tracking

- Motion regions, stick points and motion samples live in source-normalised
  coordinates. Map through the clip fit and transform for display; do not add
  raw source displacements directly to project coordinates.
- Motion tracks have a selectable `EaseType`; all `EaseType::ALL` values must
  work through `MotionTrack::offset_at`.
- Auto-retracking should only run when a clip already has calculated samples.
- Tracking results are guarded by clip path and a per-clip token; preserve that
  when adding retracking triggers.

### OS integration

- Never install file associations or thumbnail handlers without user consent.
  First-run and settings entry points both use the integration dialog.
- Windows registration is per-user under `HKCU\Software\Classes`; the thumbnail
  handler is `src/integration/windows_thumbnail.rs`, compiled by `build.rs`.
- The Windows `IThumbnailProvider::GetThumbnail` signature is:
  `GetThumbnail(UINT cx, HBITMAP *phbmp, WTS_ALPHATYPE *pdwAlpha)`.
  Do not add `cy` or reorder these parameters.
- macOS uninstall uses `lsregister -u`. Linux writes XDG desktop/MIME and
  thumbnailer files under the user data directory.
- Explorer is restarted after Windows thumbnail changes; thumbnail cache deletion
  is best-effort because files may be locked.

## Code style and UI

- UI styling is centralized in `src/app.rs` constants and helper functions
  (`glass`, `ghost`, `accent_soft`, `chip`, etc.). Reuse those rather than
  introducing new palettes.
- The left panel is the tool hub: tool rail, active-tool header, scrollable
  content. Keep controls readable at the default width.
- Inspector/timeline/preview changes should be checked both at rest and during
  playback, scrubbing and drag gestures.
- Use `mark_dirty(cx, persist)` for project mutations. Avoid re-rendering when
  only non-visual state changed.
- Don't commit `target/`, `dist/`, `.scratch/`, local `.qdit` projects or logs;
  see `.gitignore`.

## Licensing

- Project license: `GPL-3.0-or-later`.
- `LICENSE` is the GPLv3 text.
- `THIRD-PARTY-LICENSES.txt` is generated by
  `scripts/generate-third-party-licenses.py` from Cargo metadata.
- Release scripts copy `LICENSE`, `THIRD-PARTY-LICENSES.txt` and
  `FFMPEG-LICENSE.txt` into the dist output, portable zip and installer.
- FFmpeg is embedded under GPLv3; do not ship a proprietary build without
  replacing it with a compatible FFmpeg build and reviewing the obligations.

## Useful commands

```sh
# inspect a project without opening the editor
cargo run --offline -- props project.qdit
cargo run --offline -- props project.qdit --json

# extract the embedded BMP as a PNG
cargo run --offline -- --thumbnail project.qdit thumb.png

# ignore timing/manual-only tests unless you need them
cargo test --offline -- --ignored
```
