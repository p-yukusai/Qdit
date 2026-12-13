//! Qdit — a multi-track video editor built on GPUI and FFmpeg.
// Never spawn a console window on Windows. CLI subcommands re-attach to the
// launcher's console in `attach_parent_console`, so `qdit export`/`probe` keep
// printing while double-clicking the exe stays completely silent.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod assets;
mod audio;
mod dirs;
mod export;
mod ff;
mod hw;
mod icons;
mod integration;
mod media;
mod model;
mod platform;
mod preview;
mod render;
mod tracking;

use anyhow::{Context, Result, bail};
use hw::{AudioCodec, Container, Quality, VideoCodec};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.is_empty() {
        attach_parent_console();
    }
    if args.is_empty() {
        app::run(Vec::new());
        return;
    }
    let result = match args[0].as_str() {
        "export" | "render" => cli_export(&args[1..]),
        "probe" => cli_probe(&args[1..]),
        "props" | "properties" => cli_props(&args[1..]),
        "frame" => cli_frame(&args[1..]),
        "--thumbnail" | "thumbnail" => cli_thumbnail(&args[1..]),
        "hw" | "hardware" => cli_hw(),
        "help" | "-h" | "--help" => {
            print_help();
            Ok(())
        }
        "version" | "-V" | "--version" => {
            println!("qdit {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        path if path.ends_with(".json") || path.ends_with(".qdit") => {
            // Treat a project file as the thing to open in the GUI.
            let project = match model::Project::load(Path::new(path)) {
                Ok(project) => project,
                Err(err) => {
                    eprintln!("{err:#}");
                    std::process::exit(1);
                }
            };
            let _ = &project;
            unsafe {
                std::env::set_var("QDIT_OPEN_PROJECT", Path::new(path));
            }
            app::run(Vec::new());
            Ok(())
        }
        _ => {
            // Anything else is treated as media to import on launch.
            let files: Vec<PathBuf> = args
                .iter()
                .filter(|a| !a.starts_with('-'))
                .map(PathBuf::from)
                .collect();
            if files.is_empty() {
                print_help();
                return;
            }
            app::run(files);
            Ok(())
        }
    };
    if let Err(err) = result {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn print_help() {
    println!(
        r#"Qdit — multi-track video editor (GPUI + FFmpeg hardware acceleration)

USAGE:
    qdit                       Open the editor
    qdit <media>...            Open the editor and import media
    qdit <project.qdit|json>   Open a saved project
    qdit export [options]      Render a project from the command line
    qdit probe <media>...      Print detected media information
    qdit hw                    Print hardware acceleration capabilities
    qdit props <project>       Print/edit project properties
    qdit --thumbnail <in> <out> Extract the embedded BMP thumbnail as PNG

PROPS OPTIONS:
    --json                     Print the project as pretty JSON
    --set key=value            Edit a project field (repeatable)
    --out <file>               Save the edited project (.qdit or .json)

    Editable keys: name, width, height, fps, sample_rate, background,
    background_alpha, cull_offscreen, crop. Crop is X,Y,WIDTH,HEIGHT.

EXPORT OPTIONS:
    --project <file>           Project to render (required; .qdit or .json)
    --out <file>               Output file (required)
    --container <ext>          mp4|mov|mkv|webm|avi|ts|m4a|mp3|wav|flac
    --codec <name>             h264|hevc|av1|vp9|prores|mpeg4
    --audio <name>             aac|opus|mp3|flac|pcm
    --quality <name>           low|medium|high|ultra  (default: high)
    --scale <name>             lanczos|bicubic|bilinear|nearest|spline|area
    --hw <auto|off>            Hardware encoding (default: auto)
    --start <seconds>          Export range start
    --end <seconds>            Export range end
    --no-audio                 Export without an audio stream
    --resolution <WxH>         Override output resolution

ENVIRONMENT:
    QDIT_FFMPEG, QDIT_FFPROBE, QDIT_FFPLAY   Tool overrides
"#
    );
}

fn need_flag(args: &[String], name: &str) -> Result<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == name {
            if let Some(value) = iter.next() {
                return Ok(value.clone());
            }
        } else if let Some(value) = arg.strip_prefix(&format!("{name}=")) {
            return Ok(value.to_string());
        }
    }
    bail!("missing {name}")
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn cli_export(args: &[String]) -> Result<()> {
    let project_path = PathBuf::from(need_flag(args, "--project")?);
    let out = PathBuf::from(need_flag(args, "--out")?);
    let mut project = model::Project::load(&project_path)?;

    let container = if let Ok(name) = need_flag(args, "--container") {
        Container::from_extension(&name)
            .ok_or_else(|| anyhow::anyhow!("unknown container '{name}'"))?
    } else {
        hw::container_for_path(&out).unwrap_or(Container::Mp4)
    };

    let mut settings = export::ExportSettings {
        output: out.clone(),
        container,
        ..Default::default()
    };
    if let Ok(name) = need_flag(args, "--codec") {
        settings.video = match name.to_ascii_lowercase().as_str() {
            "h264" | "avc" => VideoCodec::H264,
            "hevc" | "h265" => VideoCodec::Hevc,
            "av1" => VideoCodec::Av1,
            "vp9" => VideoCodec::Vp9,
            "prores" => VideoCodec::ProRes,
            "mpeg4" => VideoCodec::Mpeg4,
            other => bail!("unknown codec '{other}'"),
        };
    } else {
        settings.video = container.default_video_codec();
    }
    if let Ok(name) = need_flag(args, "--audio") {
        settings.audio = match name.to_ascii_lowercase().as_str() {
            "aac" => AudioCodec::Aac,
            "opus" => AudioCodec::Opus,
            "mp3" => AudioCodec::Mp3,
            "flac" => AudioCodec::Flac,
            "pcm" => AudioCodec::PcmS16,
            other => bail!("unknown audio codec '{other}'"),
        };
    } else {
        settings.audio = container.default_audio_codec();
    }
    if let Ok(name) = need_flag(args, "--scale") {
        settings.scale = match name.to_ascii_lowercase().as_str() {
            "nearest" => render::ScaleFilter::Nearest,
            "bilinear" => render::ScaleFilter::Bilinear,
            "bicubic" => render::ScaleFilter::Bicubic,
            "lanczos" => render::ScaleFilter::Lanczos,
            "spline" => render::ScaleFilter::Spline,
            "area" => render::ScaleFilter::Area,
            other => bail!("unknown scaling filter '{other}'"),
        };
    }
    if let Ok(name) = need_flag(args, "--quality") {
        settings.quality = match name.to_ascii_lowercase().as_str() {
            "low" => Quality::Low,
            "medium" | "med" => Quality::Medium,
            "high" => Quality::High,
            "ultra" => Quality::Ultra,
            other => bail!("unknown quality '{other}'"),
        };
    }
    settings.prefer_hardware = need_flag(args, "--hw")
        .map(|v| !v.eq_ignore_ascii_case("off") && !v.eq_ignore_ascii_case("none"))
        .unwrap_or(true);
    settings.include_audio = !has_flag(args, "--no-audio");
    if let Ok(res) = need_flag(args, "--resolution") {
        let mut parts = res.split('x');
        let w = parts.next().and_then(|v| v.parse::<u32>().ok());
        let h = parts.next().and_then(|v| v.parse::<u32>().ok());
        if let (Some(w), Some(h)) = (w, h) {
            settings.resolution = Some((w, h));
            // Keep the aspect handling sane for odd sizes.
            project.width = w;
            project.height = h;
        }
    }
    let start = need_flag(args, "--start")
        .ok()
        .and_then(|v| v.parse::<f64>().ok());
    let end = need_flag(args, "--end")
        .ok()
        .and_then(|v| v.parse::<f64>().ok());
    if start.is_some() || end.is_some() {
        let duration = project.duration();
        settings.range = Some((start.unwrap_or(0.0), end.unwrap_or(duration)));
    }

    println!("Probing media engine...");
    let (hw, cached) = hw::HwInfo::load_fast();
    println!(
        "{} ({} profile)",
        hw.summary(),
        if cached { "cached" } else { "fresh" }
    );

    println!("Loading {} media file(s)...", project.media_paths().len());
    let assets = std::sync::Arc::new(assets::AssetCache::new());
    let decode = hw.decode_args();
    let results = assets.load_batch(&project.media_paths(), decode);
    for (path, result) in &results {
        match result {
            Ok(asset) => {
                // Keep clips in step with the probed media (animated images
                // decode as video).
                project.refresh_clip_media(&asset.media);
                println!("  ok   {}", path.display());
            }
            Err(err) => println!("  fail {}: {err}", path.display()),
        }
    }

    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let (tx, rx) = crossbeam_channel::unbounded();
    let mut settings = settings;
    settings.output = hw::with_container_extension(settings.output, settings.container);

    let handle = {
        let project = project.clone();
        let assets = assets.clone();
        let tx2 = tx.clone();
        let settings = settings.clone();
        let hw_arc = std::sync::Arc::new(hw);
        std::thread::spawn(move || {
            export::export(&project, &assets, &settings, &hw_arc, &cancel, &tx2, |_| {})
        })
    };
    drop(tx);

    let mut last_pct = u32::MAX;
    for event in rx {
        match event {
            export::ExportEvent::Progress(progress) => {
                let pct = (progress.fraction * 100.0) as u32;
                if pct != last_pct {
                    last_pct = pct;
                    eprint!(
                        "\r{:>3}%  {:<40} {:>6.1} fps   ",
                        pct, progress.phase, progress.fps
                    );
                }
            }
            export::ExportEvent::Log(line) => eprintln!("\n{line}"),
            export::ExportEvent::Preview { .. } => {}
            export::ExportEvent::Done(_) => {}
            export::ExportEvent::Failed(err) => eprintln!("\n{err}"),
        }
    }
    eprintln!();
    let report = handle
        .join()
        .map_err(|_| anyhow::anyhow!("export thread failed"))??;
    println!(
        "Exported {} ({}x{}, {} frames, {} encoder, {:.1}s)",
        report.output.display(),
        report.width,
        report.height,
        report.frames,
        report.encoder,
        report.elapsed
    );
    Ok(())
}

fn cli_frame(args: &[String]) -> Result<()> {
    let project_path = PathBuf::from(need_flag(args, "--project")?);
    let at: f64 = need_flag(args, "--at")?.parse()?;
    let out = PathBuf::from(need_flag(args, "--out")?);
    let mut project = model::Project::load(&project_path)?;
    let (hw, _) = hw::HwInfo::load_fast();
    let assets = std::sync::Arc::new(assets::AssetCache::new());
    for (_, result) in assets.load_batch(&project.media_paths(), hw.decode_args()) {
        if let Ok(asset) = result {
            project.refresh_clip_media(&asset.media);
        }
    }
    let width = need_flag(args, "--width")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(project.width)
        .max(2)
        & !1;
    let height = need_flag(args, "--height")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(project.height)
        .max(2)
        & !1;
    let mut renderer = render::TimelineRenderer::new(project.tracks.len(), width, height);
    let frame = renderer.render(&project, &assets, at, hw.decode_args().as_deref())?;
    let mut rgba = frame;
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
        pixel[3] = 255;
    }
    let img = image::RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| anyhow::anyhow!("frame buffer size mismatch"))?;
    img.save(&out)?;
    println!(
        "wrote {} ({}x{} at {:.3}s)",
        out.display(),
        width,
        height,
        at
    );
    Ok(())
}

fn cli_thumbnail(args: &[String]) -> Result<()> {
    let input = args
        .first()
        .context("--thumbnail needs an input .qdit file")?;
    let output = args
        .get(1)
        .context("--thumbnail needs an output image path")?;
    let Some(bmp) = integration::embedded_thumbnail(Path::new(input))? else {
        bail!("{} has no embedded thumbnail", input);
    };
    let image = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp)
        .context("invalid embedded BMP thumbnail")?;
    image
        .save_with_format(output, image::ImageFormat::Png)
        .with_context(|| format!("could not write {output}"))?;
    Ok(())
}

fn cli_props(args: &[String]) -> Result<()> {
    let Some(input) = args.first().filter(|arg| !arg.starts_with('-')) else {
        bail!("usage: qdit props <project.qdit> [--json] [--set key=value]... [--out <file>]");
    };
    let input = PathBuf::from(input);
    let (mut project, thumbnail) = model::Project::load_with_thumbnail(&input)?;
    let mut json = false;
    let mut output: Option<PathBuf> = None;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--json" => json = true,
            "--out" => {
                index += 1;
                let value = args.get(index).context("--out needs a path")?;
                output = Some(PathBuf::from(value));
            }
            "--set" => {
                index += 1;
                let value = args.get(index).context("--set needs key=value")?;
                apply_prop_set(&mut project, value)?;
            }
            other => bail!("unknown props option '{other}'"),
        }
        index += 1;
    }

    if json {
        println!("{}", project.to_json_pretty()?);
    } else {
        print_project_props(&project, &input, thumbnail.as_ref());
    }
    if let Some(output) = output {
        project.save_with_thumbnail(&output, thumbnail.as_deref())?;
        println!("Saved {}", output.display());
    }
    Ok(())
}

fn print_project_props(project: &model::Project, input: &Path, thumbnail: Option<&Vec<u8>>) {
    let (output_w, output_h) = project.output_size();
    let (crop_x, crop_y, crop_w, crop_h) = project.crop_pixels();
    let track_count = project.tracks.len();
    let video_tracks = project
        .tracks
        .iter()
        .filter(|track| track.kind == model::TrackKind::Video)
        .count();
    let clip_count: usize = project.tracks.iter().map(|track| track.clips.len()).sum();
    println!("Project     {}", project.name);
    println!("File        {}", input.display());
    println!(
        "Resolution  {}×{} (output {}×{})",
        project.width, project.height, output_w, output_h
    );
    println!("Frame rate  {:.3} fps", project.fps);
    println!("Sample rate {} Hz", project.sample_rate);
    println!(
        "Background  #{:02X}{:02X}{:02X} · alpha {}",
        project.background[0],
        project.background[1],
        project.background[2],
        project.background_alpha
    );
    println!(
        "Cull        {}",
        if project.cull_offscreen { "on" } else { "off" }
    );
    println!("Crop        {crop_x},{crop_y},{crop_w},{crop_h}");
    println!("Duration    {:.3}s", project.duration());
    println!(
        "Tracks      {track_count} ({} video · {} audio)",
        video_tracks,
        track_count.saturating_sub(video_tracks)
    );
    println!("Clips       {clip_count}");
    println!("Media files {}", project.media_paths().len());
    println!("Blur keys   {}", project.blur_keys.len());
    println!(
        "Thumbnail   {}",
        thumbnail
            .map(|bytes| format!("BMP · {} bytes embedded", bytes.len()))
            .unwrap_or_else(|| "none".to_string())
    );
}

fn apply_prop_set(project: &mut model::Project, assignment: &str) -> Result<()> {
    let (key, value) = assignment.split_once('=').context("expected key=value")?;
    match key.trim().to_ascii_lowercase().as_str() {
        "name" => project.name = value.trim().to_string(),
        "width" => {
            project.width = value
                .trim()
                .parse::<u32>()
                .context("invalid width")?
                .clamp(16, 16384)
                & !1
        }
        "height" => {
            project.height = value
                .trim()
                .parse::<u32>()
                .context("invalid height")?
                .clamp(16, 16384)
                & !1
        }
        "fps" => {
            project.fps = value
                .trim()
                .parse::<f32>()
                .context("invalid fps")?
                .clamp(1.0, 240.0)
        }
        "sample_rate" | "sample-rate" => {
            project.sample_rate = value
                .trim()
                .parse::<u32>()
                .context("invalid sample rate")?
                .clamp(8000, 192000)
        }
        "background" => {
            let parts: Vec<u8> = value
                .split(',')
                .map(|part| part.trim().parse::<u8>())
                .collect::<Result<_, _>>()
                .context("background needs R,G,B")?;
            if parts.len() != 3 {
                bail!("background needs R,G,B");
            }
            project.background = [parts[0], parts[1], parts[2]];
        }
        "background_alpha" | "alpha" => {
            project.background_alpha = value.trim().parse::<u8>().context("invalid alpha")?
        }
        "cull_offscreen" | "cull" => {
            project.cull_offscreen = match value.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "on" | "yes" => true,
                "0" | "false" | "off" | "no" => false,
                _ => bail!("cull must be true or false"),
            }
        }
        "crop" => {
            let parts: Vec<u32> = value
                .split(',')
                .map(|part| part.trim().parse::<u32>())
                .collect::<Result<_, _>>()
                .context("crop needs X,Y,WIDTH,HEIGHT")?;
            if parts.len() != 4 {
                bail!("crop needs X,Y,WIDTH,HEIGHT");
            }
            project.set_crop_pixels(parts[0], parts[1], parts[2], parts[3]);
        }
        other => bail!("unknown project property '{other}'"),
    }
    Ok(())
}

fn cli_probe(args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: qdit probe <media>...");
    }
    for path in args {
        match media::probe_cached(Path::new(path)) {
            Ok(asset) => {
                println!(
                    "{}: {:?} {}x{} {:.2}s fps {:.2} audio={} codec={}",
                    asset.name,
                    asset.kind,
                    asset.width,
                    asset.height,
                    asset.duration,
                    asset.fps,
                    asset.has_audio,
                    asset.video_codec
                );
            }
            Err(err) => println!("{}: error: {err:#}", path),
        }
    }
    Ok(())
}

fn cli_hw() -> Result<()> {
    let (hw, cached) = hw::HwInfo::load_fast();
    println!("{} profile", if cached { "cached" } else { "fresh" });
    println!("ffmpeg: {}", hw.version);
    println!("gpus:   {}", hw.gpus.join(", "));
    println!("hwaccels: {}", hw.hwaccels.join(", "));
    println!("decode: {}", hw.decode_label());
    println!("encoders:");
    for codec in VideoCodec::ALL {
        let choice = hw.choose_encoder(*codec, true, 1920, 1080, 30.0, Quality::High);
        println!("  {:<6} -> {}", codec.short(), choice.describe());
    }
    println!("verified hardware encoders:");
    for (name, ok) in hw.verified_snapshot() {
        println!("  {name}: {}", if ok { "ok" } else { "unusable" });
    }
    Ok(())
}

/// Re-attach stdout/stderr to the launching terminal for CLI use of the
/// GUI-subsystem release binary.
#[cfg(all(windows, not(debug_assertions)))]
fn attach_parent_console() {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
        fn SetStdHandle(which: u32, handle: *mut c_void) -> i32;
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *mut c_void,
            disposition: u32,
            flags: u32,
            template: *mut c_void,
        ) -> *mut c_void;
    }

    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_SHARE_WRITE: u32 = 0x2;
    const OPEN_EXISTING: u32 = 3;
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;

    let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
    unsafe {
        // If the launcher already gave us a pipe/handle (CI, shell redirection),
        // keep it; only open the console when there is no usable stdout.
        let existing = GetStdHandle(STD_OUTPUT_HANDLE);
        if !existing.is_null() && existing as isize != -1 {
            return;
        }
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        let handle = CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if handle as isize != -1 {
            SetStdHandle(STD_OUTPUT_HANDLE, handle);
            SetStdHandle(STD_ERROR_HANDLE, handle);
        }
    }
}

#[cfg(not(all(windows, not(debug_assertions))))]
fn attach_parent_console() {}
