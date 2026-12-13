
<h1 align="center">Qdit</h1>

<p align="center">
  <strong>A somewhat efficient, multi-track video editor for people who want to edit with little effort and very quickly.</strong>
</p>

<p align="center">
  <a href="https://github.com/qdit-editor/qdit/releases/latest"><img alt="Download" src="https://img.shields.io/badge/download-latest%20release-8fe3f8?style=flat-square"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/platforms-Windows%20%7C%20macOS%20%7C%20Linux-8fe3f8?style=flat-square">
  <img alt="License" src="https://img.shields.io/badge/license-GPL--3.0--or--later-8fe3f8?style=flat-square">
</p>


Qdit is a local, hardware-accelerated video editor built with Rust, GPUI and
FFmpeg. It is designed to be fast to use, drop media in, arrange it on a timeline,
animate the important things, and export.

<p align="center">
  <img src="assets/screenshots/editor.webp" alt="Qdit editor showing the composition view and multi-track timeline" width="100%">
</p>

---

## Download

The easiest way is to grab the latest release:

**[Download Qdit →](https://github.com/qdit-editor/qdit/releases/latest)**

| Platform | Recommended file | Notes |
|---|---|---|
| **Windows 10/11** | `Qdit-<version>-setup-x64.exe` | Normal installer. FFmpeg is included. |
| **Windows portable** | `qdit-windows-x64.zip` | Unzip and run `qdit.exe`. No installation. |
| **macOS** | `qdit-macos.zip` | Contains `Qdit.app`. |
| **Linux** | `qdit-linux-x86_64.tar.gz` | Extract and run the `qdit` binary. |

Qdit doesn't ring to anywhere, check for updates manually.

> **Vibed software:** All code was vibed using Deepseek v4.1 flash, all assets except for the icons were made with generative AI (PixAI and Deepseek), this whole project was made because I wanted to make memes without having to open a full video editor like DaVinci Resolve and not have to use something awful like Clipchamp, I feel that what I wanted has been achieved and I wanted to share it so you don't have to waste as many tokens as I did. I'm not responsable for data loss and I probably won't actively maintain.

---

## Getting started

1. **Install and open Qdit.**
2. **Import media** with the import button, or drag video, audio, GIF and image
   files straight onto the timeline.
3. **Arrange your edit.** Drag clips to move them, pull their edges to trim, and
   use the playhead to scrub.
4. **Select a clip** to edit it in the left panel: transform, speed, opacity,
   volume, effects, chroma key, keyframes, motion tracking and more.
5. **Press play** to preview, and **Export** when you are happy.

Qdit asks on first launch whether it should register `.qdit` files and install
optional thumbnail previews. Both are optional and can be changed later from
**File → System Integration…**.

### Project files

Qdit projects use the `.qdit` format: a compact binary file that stores the
project and a small preview of the first frame. Double-clicking a `.qdit` file
opens it when system integration is enabled. Legacy `.qdit.json` projects can
still be opened and saved.

### Useful extras

- **File → Save As…** lets you save a copy as `.qdit` or `.json`.
- **File → Project Viewer…** opens the properties of any `.qdit` file without
  replacing the project you are currently editing.
- **Composition → Project Properties…** shows the current project fields in a
  readable, editable form.

---

## Features

- Multi-track video and audio timeline
- Hardware decode and encode through FFmpeg
- Move, scale, rotate, skew, morph and keyframe clips
- Keyframed opacity, volume, fit and viewport blur
- Motion tracking with selectable easing and clip pinning
- Chroma key, colour effects, blend modes and speed control
- Binary `.qdit` projects with embedded first-frame thumbnails
- Optional Windows/macOS/Linux file association and thumbnail integration
- CLI tools for exporting, probing media, inspecting projects and extracting
  thumbnails
- Local-only workflow: no account, no cloud, no telemetry

---

## Build from source

For most people, the release download above is the right choice. If you want to
build Qdit yourself, the full platform notes are in **[BUILDING.md](BUILDING.md)**.

The short version:

```sh
# Install the pinned Rust toolchain automatically, then:
cargo build --release --locked
cargo test --locked
```

On Windows, the release scripts also produce the portable zip and installer:

```bat
scripts\build.bat -Installer
```

On macOS and Linux:

```sh
scripts/build-release.sh --package
```

Build outputs go to `target/` and `dist/`; neither is tracked by Git.

---

## Command line

Qdit also works without the GUI:

```sh
qdit export --project project.qdit --out video.mp4
qdit probe media.mp4
qdit props project.qdit
qdit props project.qdit --json
qdit --thumbnail project.qdit thumbnail.png
```

Run `qdit help` for the complete list.

---

## License

Qdit is licensed under the **GNU General Public License, version 3 or later**
(`GPL-3.0-or-later`).

- The full project license text is in [`LICENSE`](LICENSE).
- The dependencies and bundled components are listed in
  [`THIRD-PARTY-LICENSES.txt`](THIRD-PARTY-LICENSES.txt).
- The embedded FFmpeg tools are distributed under GPLv3; their license text is
  included as `FFMPEG-LICENSE.txt` in release builds.

---

## Contributing

Bug reports, reproducible examples, and small focused pull requests are welcome.
For code-level notes, project layout and build/test conventions, see
[`AGENTS.md`](AGENTS.md).
