use std::path::PathBuf;

fn embed_tool(tool: &str, cfg: &str, path_env: &str, version_env: &str) {
    println!("cargo:rustc-check-cfg=cfg({cfg})");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let base = manifest.join("assets").join("ffmpeg").join(&os);
    // Prefer XZ for the smallest lossless shipped blobs; keep DEFLATE as a
    // fallback for older asset drops.
    let candidates = [
        (base.join(format!("{tool}.exe.xz")), "xz"),
        (base.join(format!("{tool}.xz")), "xz"),
        (base.join(format!("{tool}.exe.deflate")), "deflate"),
        (base.join(format!("{tool}.deflate")), "deflate"),
    ];
    let Some((blob, codec)) = candidates.into_iter().find(|(path, _)| path.is_file()) else {
        return;
    };
    let version = std::fs::read_to_string(base.join("VERSION"))
        .map(|text| text.trim().to_string())
        .ok()
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "9.1".to_string());
    println!("cargo:rerun-if-changed={}", blob.display());
    println!("cargo:rustc-cfg={cfg}");
    println!("cargo:rustc-env={path_env}={}", blob.display());
    println!("cargo:rustc-env={version_env}={version}");
    let codec_env = path_env.replace("_PATH", "_CODEC");
    println!("cargo:rustc-env={codec_env}={codec}");
}

fn build_thumbnail_handlers() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    println!("cargo:rustc-check-cfg=cfg(qdit_windows_thumbnail)");
    println!("cargo:rustc-check-cfg=cfg(qdit_macos_thumbnail)");
    if target_os == "windows" {
        let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
        let source = manifest
            .join("src")
            .join("integration")
            .join("windows_thumbnail.rs");
        let output = out_dir.join("qdit_thumbnail.dll");
        println!("cargo:rerun-if-changed={}", source.display());
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
        let target = std::env::var("TARGET").unwrap_or_default();
        let mut cmd = std::process::Command::new(rustc);
        cmd.args([
            "--edition=2021",
            "--crate-type=cdylib",
            "-C",
            "panic=abort",
            "-O",
        ]);
        if !target.is_empty() {
            cmd.arg("--target").arg(target);
        }
        cmd.arg(&source).arg("-o").arg(&output);
        match cmd.status() {
            Ok(status) if status.success() => {
                println!("cargo:rustc-cfg=qdit_windows_thumbnail");
                println!(
                    "cargo:rustc-env=QDIT_WINDOWS_THUMBNAIL={}",
                    output.display()
                );
            }
            _ => panic!("could not build the Windows thumbnail handler"),
        }
    } else if target_os == "macos" {
        let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
        let source = manifest
            .join("src")
            .join("integration")
            .join("macos_thumbnail.m");
        let output = out_dir.join("qdit-thumbnail");
        println!("cargo:rerun-if-changed={}", source.display());
        let status = std::process::Command::new("clang")
            .args([
                "-fobjc-arc",
                "-bundle",
                "-framework",
                "Foundation",
                "-framework",
                "QuickLook",
                "-framework",
                "CoreFoundation",
            ])
            .arg(&source)
            .arg("-o")
            .arg(&output)
            .status();
        match status {
            Ok(status) if status.success() => {
                println!("cargo:rustc-cfg=qdit_macos_thumbnail");
                println!("cargo:rustc-env=QDIT_MACOS_THUMBNAIL={}", output.display());
            }
            _ => panic!("could not build the macOS Quick Look thumbnail handler"),
        }
    }
}

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    build_thumbnail_handlers();
    println!("cargo:rustc-check-cfg=cfg(qdit_embed_ffmpeg)");
    println!("cargo:rustc-check-cfg=cfg(qdit_embed_ffprobe)");
    println!("cargo:rustc-check-cfg=cfg(qdit_embed_ffplay)");

    // A statically built FFmpeg/ffprobe pair shipped as raw DEFLATE blobs and
    // inflated into the cache directory on first use. This keeps the shipped
    // application a single self-contained file with no external dependencies.
    embed_tool(
        "ffmpeg",
        "qdit_embed_ffmpeg",
        "QDIT_EMBED_FFMPEG_PATH",
        "QDIT_EMBED_FFMPEG_VERSION",
    );
    embed_tool(
        "ffprobe",
        "qdit_embed_ffprobe",
        "QDIT_EMBED_FFPROBE_PATH",
        "QDIT_EMBED_FFPROBE_VERSION",
    );
    embed_tool(
        "ffplay",
        "qdit_embed_ffplay",
        "QDIT_EMBED_FFPLAY_PATH",
        "QDIT_EMBED_FFPLAY_VERSION",
    );

    #[cfg(windows)]
    {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/icon.ico");
        resource.set("ProductName", "Qdit");
        resource.set("FileDescription", "Qdit multi-track video editor");
        resource.set("LegalCopyright", "MIT");
        if let Err(err) = resource.compile() {
            println!("cargo:warning=could not embed the Windows icon: {err}");
        }
    }
}
