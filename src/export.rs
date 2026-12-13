//! Export pipeline: mixes audio, composites frames and streams them into a
//! hardware (or software) FFmpeg encoder.

use crate::assets::AssetCache;
use crate::audio;
use crate::ff;
use crate::hw::{
    self, AudioCodec, Container, EncoderChoice, HwInfo, Quality, VideoCodec, validate,
};
use crate::model::Project;
use crate::render::{ScaleFilter, TimelineRenderer};
use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::{Sender, bounded};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct ExportSettings {
    pub output: PathBuf,
    pub container: Container,
    pub video: VideoCodec,
    pub audio: AudioCodec,
    pub quality: Quality,
    pub prefer_hardware: bool,
    pub resolution: Option<(u32, u32)>,
    pub fps: Option<f32>,
    pub range: Option<(f64, f64)>,
    pub include_audio: bool,
    /// Resampling used when a source is scaled to the project/export size.
    pub scale: ScaleFilter,
}

impl Default for ExportSettings {
    fn default() -> Self {
        Self {
            output: PathBuf::from("export.mp4"),
            container: Container::Mp4,
            video: VideoCodec::H264,
            audio: AudioCodec::Aac,
            quality: Quality::High,
            prefer_hardware: true,
            resolution: None,
            fps: None,
            range: None,
            include_audio: true,
            scale: ScaleFilter::Lanczos,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExportProgress {
    pub fraction: f32,
    pub phase: String,
    pub fps: f32,
    pub eta_secs: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct ExportReport {
    pub output: PathBuf,
    pub frames: u64,
    pub elapsed: f64,
    pub encoder: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone)]
pub enum ExportEvent {
    Progress(ExportProgress),
    Preview {
        width: u32,
        height: u32,
        data: Vec<u8>,
    },
    Done(ExportReport),
    Failed(String),
    Log(String),
}

/// Full export with progress events. Runs until completion or cancellation.
pub fn export(
    project: &Project,
    assets: &AssetCache,
    settings: &ExportSettings,
    hw: &HwInfo,
    cancel: &AtomicBool,
    tx: &Sender<ExportEvent>,
    mut report: impl FnMut(ExportProgress),
) -> Result<ExportReport> {
    let started = Instant::now();
    validate(settings.video, settings.audio, settings.container)?;
    if !settings.container.audio_only() {
        if project.tracks.iter().all(|t| t.clips.is_empty()) {
            bail!("add at least one clip before exporting");
        }
    }

    let total_duration = project.duration();
    if total_duration <= 0.0 {
        bail!("the timeline is empty");
    }
    let (range_start, range_end) = match settings.range {
        Some((a, b)) => (a.max(0.0), b.min(total_duration)),
        None => (0.0, total_duration),
    };
    if range_end - range_start <= 0.001 {
        bail!("export range is empty");
    }
    let duration = range_end - range_start;

    let output = if settings.output.is_absolute() {
        settings.output.clone()
    } else {
        std::env::current_dir()?.join(&settings.output)
    };
    let output = hw::with_container_extension(output, settings.container);
    if let Some(parent) = output.parent() {
        std::fs::create_dir_all(parent).ok();
    }

    let has_audio = audio::has_audio(project, assets);
    let audio_requested = settings.include_audio && has_audio;

    // --- Audio stage -----------------------------------------------------
    let wav_path = if audio_requested || settings.container.audio_only() {
        if !has_audio {
            if settings.container.audio_only() {
                bail!("the timeline has no audio to export");
            }
            None
        } else {
            let path = hw::temp_path("mix", "wav");
            let _ = tx.send(ExportEvent::Progress(ExportProgress {
                fraction: 0.0,
                phase: "Mixing audio".into(),
                fps: 0.0,
                eta_secs: None,
            }));
            let result = audio::render_audio(
                project,
                assets,
                project.sample_rate,
                &path,
                cancel,
                |fraction| {
                    let progress = ExportProgress {
                        fraction: fraction * 0.18,
                        phase: "Mixing audio".into(),
                        fps: 0.0,
                        eta_secs: None,
                    };
                    let _ = tx.send(ExportEvent::Progress(progress.clone()));
                    report(progress);
                },
            );
            match result {
                Ok(audio) => audio.map(|rendered| rendered.path),
                Err(err) => {
                    if err.to_string().contains("cancelled") {
                        bail!("cancelled");
                    }
                    return Err(err);
                }
            }
        }
    } else {
        None
    };
    let cleanup = |wav: &Option<PathBuf>| {
        if let Some(path) = wav {
            let _ = std::fs::remove_file(path);
        }
    };

    // --- Audio-only containers ------------------------------------------
    if settings.container.audio_only() {
        let Some(wav) = wav_path.as_ref() else {
            bail!("the timeline has no audio to export");
        };
        encode_audio_only(hw, settings, wav, &output, duration, range_start)?;
        cleanup(&wav_path);
        let report_value = ExportReport {
            output: output.clone(),
            frames: 0,
            elapsed: started.elapsed().as_secs_f64(),
            encoder: hw.audio_encoder(settings.audio).0,
            width: 0,
            height: 0,
        };
        let _ = tx.send(ExportEvent::Progress(ExportProgress {
            fraction: 1.0,
            phase: "Done".into(),
            fps: 0.0,
            eta_secs: None,
        }));
        return Ok(report_value);
    }

    // --- Video stage -----------------------------------------------------
    let (output_w, output_h) = project.output_size();
    let mut width = settings.resolution.map(|r| r.0).unwrap_or(output_w).max(2) & !1;
    let mut height = settings.resolution.map(|r| r.1).unwrap_or(output_h).max(2) & !1;
    let aspect = output_w as f32 / output_h.max(1) as f32;
    if settings.resolution.is_none() {
        width = output_w.max(2) & !1;
        height = output_h.max(2) & !1;
    } else if width == 0 || height == 0 {
        height = (width as f32 / aspect) as u32;
    }
    // Frames are decoded at the project frame rate by the compositor, so the
    // export always follows the project rate (resampling the timeline itself
    // would require re-timing every clip).
    let fps = project.fps.max(1.0);
    let _ = settings.fps;
    let total_frames = ((duration * fps as f64).ceil() as u64).max(1);
    let fps_string = format!("{fps:.6}");

    let decode_args = hw.decode_args();

    let result = encode_video(
        project,
        assets,
        settings,
        hw,
        cancel,
        tx,
        &mut report,
        wav_path.as_deref(),
        settings.prefer_hardware,
        range_start,
        duration,
        width,
        height,
        fps,
        &fps_string,
        total_frames,
        decode_args.as_deref(),
        &output,
        started,
    );
    let result = match result {
        Ok(report_value) => Ok(report_value),
        Err(err) if settings.prefer_hardware => {
            let _ = tx.send(ExportEvent::Log(format!(
                "hardware encoding failed ({err:#}); retrying in software"
            )));
            let _ = std::fs::remove_file(&output);
            encode_video(
                project,
                assets,
                settings,
                hw,
                cancel,
                tx,
                &mut |_| {},
                wav_path.as_deref(),
                false,
                range_start,
                duration,
                width,
                height,
                fps,
                &fps_string,
                total_frames,
                decode_args.as_deref(),
                &output,
                started,
            )
        }
        Err(err) => Err(err),
    };
    cleanup(&wav_path);
    let report_value = result?;
    let _ = tx.send(ExportEvent::Progress(ExportProgress {
        fraction: 1.0,
        phase: "Done".into(),
        fps: report_value.frames as f32 / report_value.elapsed.max(0.001) as f32,
        eta_secs: None,
    }));
    Ok(report_value)
}

#[allow(clippy::too_many_arguments)]
fn encode_video(
    project: &Project,
    assets: &AssetCache,
    settings: &ExportSettings,
    hw: &HwInfo,
    cancel: &AtomicBool,
    tx: &Sender<ExportEvent>,
    report: &mut impl FnMut(ExportProgress),
    wav_path: Option<&Path>,
    prefer_hardware: bool,
    range_start: f64,
    duration: f64,
    width: u32,
    height: u32,
    fps: f32,
    fps_string: &str,
    total_frames: u64,
    decode_args: Option<&[String]>,
    output: &Path,
    started: Instant,
) -> Result<ExportReport> {
    let ffmpeg = ff::ffmpeg()?;
    let mut encoder: EncoderChoice = hw.choose_encoder(
        settings.video,
        prefer_hardware,
        width,
        height,
        fps,
        settings.quality,
    );

    // Transparency (transparent background or chroma-keyed layers) can only be
    // carried by alpha-capable codecs. Fall back to software when needed.
    let wants_alpha = project.background_alpha < 255
        || project
            .tracks
            .iter()
            .flat_map(|track| track.clips.iter())
            .any(|clip| clip.chroma_key);
    if wants_alpha {
        match settings.video {
            VideoCodec::ProRes => {
                encoder.name = "prores_ks".to_string();
                encoder.hardware = false;
                encoder.pre_input.clear();
                encoder.upload_filter = None;
                encoder.pix_fmt = "yuva444p10le";
                encoder.args = vec![
                    "-profile:v".to_string(),
                    "4444".to_string(),
                    "-vendor".to_string(),
                    "apl0".to_string(),
                ];
            }
            VideoCodec::Vp9 => {
                let crf = match settings.quality {
                    Quality::Low => 32,
                    Quality::Medium => 28,
                    Quality::High => 24,
                    Quality::Ultra => 18,
                };
                encoder.name = "libvpx-vp9".to_string();
                encoder.hardware = false;
                encoder.pre_input.clear();
                encoder.upload_filter = None;
                encoder.pix_fmt = "yuva420p";
                encoder.args = vec![
                    "-b:v".to_string(),
                    "0".to_string(),
                    "-crf".to_string(),
                    crf.to_string(),
                    "-row-mt".to_string(),
                    "1".to_string(),
                ];
            }
            // Other codecs ignore the alpha channel.
            _ => {}
        }
    }

    let mut cmd = ff::app_cmd(&ffmpeg);
    cmd.args(["-y", "-hide_banner", "-nostdin", "-loglevel", "error"]);
    cmd.args(&encoder.pre_input);
    cmd.args([
        "-f",
        "rawvideo",
        "-pix_fmt",
        "bgra",
        "-video_size",
        &format!("{width}x{height}"),
        "-framerate",
        fps_string,
        "-i",
        "pipe:0",
    ]);
    if let Some(wav) = wav_path {
        if range_start > 0.001 {
            cmd.arg("-ss").arg(format!("{range_start:.3}"));
        }
        cmd.arg("-i").arg(wav);
    }
    cmd.args(["-map", "0:v:0"]);
    if wav_path.is_some() {
        cmd.args(["-map", "1:a:0"]);
    }
    cmd.args(["-c:v", &encoder.name]);
    cmd.args(&encoder.args);
    cmd.args(["-pix_fmt", encoder.pix_fmt]);
    if settings.video == VideoCodec::Hevc
        && matches!(settings.container, Container::Mp4 | Container::Mov)
    {
        // Required for QuickTime/Apple playback.
        cmd.args(["-tag:v", "hvc1"]);
    }
    if let Some(filter) = &encoder.upload_filter {
        cmd.args(["-vf", filter]);
    }
    if wav_path.is_some() {
        let (audio_name, audio_args) = hw.audio_encoder(settings.audio);
        cmd.args(["-c:a", &audio_name]);
        cmd.args(&audio_args);
        cmd.args(["-ar", &project.sample_rate.to_string(), "-ac", "2"]);
    }
    cmd.args(["-t", &format!("{duration:.3}")]);
    cmd.args(settings.container.muxer_args());
    cmd.args(["-f", settings.container.muxer()]);
    cmd.arg(output);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("could not start the encoder ({})", encoder.name))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("encoder stdin was not available"))?;

    let (frame_tx, frame_rx) = bounded::<Vec<u8>>(3);
    // Buffers the encoder is done with come back here instead of being dropped,
    // so the render loop can fill them again.
    let (recycle_tx, recycle_rx) = bounded::<Vec<u8>>(4);
    let writer = std::thread::spawn(move || -> Result<()> {
        let mut writer = BufWriter::with_capacity(1 << 22, stdin);
        for frame in frame_rx {
            writer.write_all(&frame)?;
            let _ = recycle_tx.try_send(frame);
        }
        writer.flush()?;
        drop(writer);
        let output = child.wait_with_output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let tail: Vec<&str> = stderr.lines().rev().take(8).collect();
            bail!(
                "FFmpeg exited with {}: {}",
                output.status,
                tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
            );
        }
        Ok(())
    });

    let mut renderer = TimelineRenderer::new(project.tracks.len(), width, height);
    renderer.scale_filter = settings.scale;
    let mut last_report = Instant::now();
    let mut frames_done = 0u64;
    let mut failure: Option<anyhow::Error> = None;

    let header = format!(
        "Encoding {}x{} @ {:.2} fps with {}",
        width,
        height,
        fps,
        encoder.describe()
    );
    let _ = tx.send(ExportEvent::Log(header));

    for index in 0..total_frames {
        if cancel.load(Ordering::Relaxed) {
            failure = Some(anyhow!("cancelled"));
            break;
        }
        let t = range_start + index as f64 / fps as f64;
        let reuse = recycle_rx.try_recv().ok();
        let frame = match renderer.render_reusing(project, assets, t, decode_args, reuse) {
            Ok(frame) => frame,
            Err(err) => {
                failure = Some(err.context("frame rendering failed"));
                break;
            }
        };
        if frames_done % 6 == 0 || frames_done + 1 == total_frames {
            let (pw, ph, small) = export_preview(&frame, width, height);
            let _ = tx.send(ExportEvent::Preview {
                width: pw,
                height: ph,
                data: small,
            });
        }
        if frame_tx.send(frame).is_err() {
            failure = Some(anyhow!("encoder stopped accepting frames"));
            break;
        }
        frames_done = index + 1;

        if last_report.elapsed().as_millis() >= 120 || frames_done == total_frames {
            last_report = Instant::now();
            let fraction = 0.18 + 0.82 * (frames_done as f32 / total_frames as f32);
            let elapsed = started.elapsed().as_secs_f64().max(0.001);
            let speed = frames_done as f64 / elapsed;
            let remaining = total_frames.saturating_sub(frames_done) as f64;
            let progress = ExportProgress {
                fraction: fraction.min(1.0),
                phase: format!("Encoding ({})", encoder.name),
                fps: speed as f32,
                eta_secs: if speed > 0.0 {
                    Some(remaining / speed)
                } else {
                    None
                },
            };
            let _ = tx.send(ExportEvent::Progress(progress.clone()));
            report(progress);
        }
    }

    drop(frame_tx);
    let writer_result = writer
        .join()
        .map_err(|_| anyhow!("encoder thread panicked"))?;

    if let Some(err) = failure {
        let _ = std::fs::remove_file(output);
        return Err(err);
    }
    writer_result?;

    Ok(ExportReport {
        output: output.to_path_buf(),
        frames: frames_done,
        elapsed: started.elapsed().as_secs_f64(),
        encoder: encoder.describe(),
        width,
        height,
    })
}

fn encode_audio_only(
    hw: &HwInfo,
    settings: &ExportSettings,
    wav: &Path,
    output: &Path,
    duration: f64,
    range_start: f64,
) -> Result<()> {
    let ffmpeg = ff::ffmpeg()?;
    let (name, args) = hw.audio_encoder(settings.audio);
    let mut cmd = ff::app_cmd(&ffmpeg);
    cmd.args(["-y", "-hide_banner", "-nostdin", "-loglevel", "error"]);
    if range_start > 0.001 {
        cmd.arg("-ss").arg(format!("{range_start:.3}"));
    }
    cmd.arg("-i")
        .arg(wav)
        .args(["-vn", "-c:a", &name])
        .args(&args)
        .args(["-t", &format!("{duration:.3}")])
        .args(settings.container.muxer_args())
        .args(["-f", settings.container.muxer()])
        .arg(output);
    let out = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("could not start audio encoder")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "audio encoder failed: {}",
            stderr.lines().rev().take(6).collect::<Vec<_>>().join(" | ")
        );
    }
    Ok(())
}

/// Downscale a rendered frame for the export dialog preview.
fn export_preview(frame: &[u8], width: u32, height: u32) -> (u32, u32, Vec<u8>) {
    if width == 0 || height == 0 {
        return (0, 0, Vec::new());
    }
    let scale = (320.0 / width as f32).min(1.0);
    let pw = ((width as f32 * scale) as u32).max(2) & !1;
    let ph = ((height as f32 * scale) as u32).max(2) & !1;
    let mut out = vec![0u8; (pw as usize) * (ph as usize) * 4];
    for y in 0..ph {
        let sy = ((y as f32 / scale) as u32).min(height - 1);
        for x in 0..pw {
            let sx = ((x as f32 / scale) as u32).min(width - 1);
            let src = ((sy as usize) * (width as usize) + sx as usize) * 4;
            let dst = ((y as usize) * (pw as usize) + x as usize) * 4;
            if src + 3 < frame.len() {
                out[dst..dst + 4].copy_from_slice(&frame[src..src + 4]);
            }
        }
    }
    (pw, ph, out)
}
