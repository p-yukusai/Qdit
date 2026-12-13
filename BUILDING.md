# Building Qdit from source

Qdit is a Rust (edition 2024) application built with Cargo. The compiler version
is pinned in [`rust-toolchain.toml`](rust-toolchain.toml); `rustup` installs it
automatically on the first `cargo` command.

## Prerequisites

**All platforms**

* [rustup](https://rustup.rs) — provides `cargo`, `rustc` and the pinned 1.100.0 toolchain
* FFmpeg — either the embedded blobs (Windows, see below) or `ffmpeg`, `ffprobe`
  and `ffplay` on `PATH`. Only the command line tools are used, no development
  headers are required.

**Linux**

```sh
sudo apt-get install -y pkg-config clang \
  libfontconfig-dev libfreetype-dev \
  libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev \
  libx11-dev libxcb1-dev libxcb-randr0-dev libxcb-shm0-dev \
  libxcb-xfixes0-dev libxcb-xkb-dev libxcb-render0-dev \
  libxcb-shape0-dev libxcb-sync-dev libxcb-composite0-dev \
  libxcb-damage0-dev libxcb-xinerama0-dev \
  libssl-dev libvulkan-dev ffmpeg
```

**macOS** — Xcode command line tools (`xcode-select --install`); `ffmpeg` is
readily available through Homebrew.

**Windows** — the MSVC build tools ("Desktop development with C++" in the Visual
Studio installer). `assets/ffmpeg/windows/*.exe.xz` are compiled into `qdit.exe`
by `build.rs` and unpacked into the user cache on first launch, so the resulting
executable is self-contained and does not need FFmpeg installed.

## Release builds

One script per platform does everything: build in release mode, run the tests and
produce the shippable artifacts in `dist/`.

**Windows**

```bat
scripts\build.bat                    :: build + test
scripts\build.bat -Installer         :: build + test + portable zip + installer
scripts\build.bat -SkipTests -Zip    :: quick build
```

The installer needs [Inno Setup 6](https://jrsoftware.org/isdl.php)
(`winget install JRSoftware.InnoSetup`). Output:

```
dist\qdit.exe                       the editor
dist\qdit-windows-x64.zip           portable build
dist\Qdit-<version>-setup-x64.exe   installer
```

**Linux and macOS**

```sh
scripts/build-release.sh                # build + test
scripts/build-release.sh --package      # build + test + dist archive
scripts/build-release.sh --skip-tests   # build only
```

Output:

```
dist/qdit-linux-<arch>.tar.gz   Linux archive (binary, .desktop file, icon)
dist/qdit-macos.zip             macOS .app bundle
```

Both scripts build with `--locked`, so they fail instead of silently updating
`Cargo.lock`.

## Plain Cargo

```sh
cargo build --release --locked     # target/release/qdit
cargo test --locked                # decoder, compositor and blur test suites
cargo run --release --locked -- .scratch/test-project.json
```

The release profile uses fat LTO and a single codegen unit, so a release build
takes noticeably longer than a debug build.

## Tests and FFmpeg

`cargo test` includes decoder tests that decode a generated test clip and compare
it byte for byte against a plain FFmpeg pipe reader, plus compositor equivalence
tests. They use the embedded FFmpeg on Windows and the `ffmpeg` on `PATH`
elsewhere, and skip themselves when no FFmpeg is available.
