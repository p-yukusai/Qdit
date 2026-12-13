#!/usr/bin/env bash
# Build Qdit from source in release mode (Linux and macOS).
#
#   scripts/build-release.sh                build + test
#   scripts/build-release.sh --skip-tests   build only
#   scripts/build-release.sh --package      build + test + dist archives
#
# Output:
#   target/release/qdit                     the editor
#   dist/qdit-linux-<arch>.tar.gz           Linux archive (--package)
#   dist/qdit-macos.zip                     macOS .app bundle (--package)
#
# FFmpeg is embedded into the executable when the matching blobs are present in
# assets/ffmpeg/<os> (see build.rs). Without them Qdit uses the FFmpeg found on
# PATH at runtime.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

skip_tests=0
package=0
for arg in "$@"; do
    case "$arg" in
        --skip-tests) skip_tests=1 ;;
        --package) package=1 ;;
        -h|--help)
            sed -n '2,15p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "unknown option: $arg (try --help)" >&2
            exit 2
            ;;
    esac
done

step() { printf '\n==> %s\n' "$1"; }

step "Checking the toolchain"
if ! command -v cargo >/dev/null 2>&1; then
    echo "cargo was not found. Install Rust from https://rustup.rs and run this script again." >&2
    exit 1
fi
# rust-toolchain.toml pins the compiler, so this also proves the pin is usable.
rustc -V
cargo -V

step "Checking the source tree"
[[ -f Cargo.toml ]] || { echo "Cargo.toml not found in $ROOT" >&2; exit 1; }
[[ -f Cargo.lock ]] || { echo "Cargo.lock not found: release builds use --locked" >&2; exit 1; }

case "$(uname -s)" in
    Linux)  os=linux ;;
    Darwin) os=macos ;;
    *)      os=unknown ;;
esac
if compgen -G "assets/ffmpeg/${os}/*" >/dev/null 2>&1; then
    echo "embedded FFmpeg blobs found in assets/ffmpeg/${os}"
else
    echo "note: no embedded FFmpeg blobs in assets/ffmpeg/${os}; Qdit will use the FFmpeg found on PATH"
fi

version="$(sed -n 's/^version *= *"\([^"]*\)".*/\1/p' Cargo.toml | head -n1)"
echo "Qdit version: ${version:-unknown}"

step "Building (release)"
cargo build --release --locked

if [[ "$skip_tests" -eq 0 ]]; then
    step "Testing"
    # Debug profile on purpose: LTO in the release profile makes the test binary
    # very slow to link and adds nothing to the result.
    cargo test --locked
else
    echo "tests skipped"
fi

if [[ "$package" -eq 1 ]]; then
    step "Packaging"
    mkdir -p dist
    case "$os" in
        macos)
            bash packaging/macos/bundle.sh
            rm -f "dist/qdit-macos.zip"
            ditto -c -k --keepParent dist/Qdit.app "dist/qdit-macos.zip"
            echo "wrote dist/qdit-macos.zip"
            ;;
        linux)
            arch="$(uname -m)"
            mkdir -p dist/qdit
            # Only ever remove the files this script puts there.
            rm -f dist/qdit/qdit dist/qdit/qdit.desktop dist/qdit/qdit.png dist/qdit/FFMPEG-LICENSE.txt
            cp target/release/qdit dist/qdit/
            cp packaging/linux/qdit.desktop dist/qdit/
            cp assets/icon.png dist/qdit/qdit.png
            if [[ -f assets/ffmpeg/LICENSE.txt ]]; then
                cp assets/ffmpeg/LICENSE.txt "dist/qdit/FFMPEG-LICENSE.txt"
            fi
            tar -czf "dist/qdit-linux-${arch}.tar.gz" -C dist qdit
            echo "wrote dist/qdit-linux-${arch}.tar.gz"
            ;;
        *)
            echo "no packaging rule for this platform; the binary is target/release/qdit" >&2
            ;;
    esac
fi

step "Done"
ls -lh target/release/qdit
if [[ "$package" -eq 1 ]]; then
    ls -lh dist
fi
