//! Media probing and still-image loading.

use crate::ff;
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaKind {
    Video,
    Audio,
    Image,
}

impl MediaKind {
    /// Whether a clip of this kind can point at `other` without ending up on a
    /// track that cannot show it. Video and stills are interchangeable; audio
    /// is a different lane entirely.
    pub fn accepts_replacement(self, other: MediaKind) -> bool {
        (self == MediaKind::Audio) == (other == MediaKind::Audio)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MediaAsset {
    pub path: PathBuf,
    pub name: String,
    pub kind: MediaKind,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub has_video: bool,
    pub has_audio: bool,
    pub sample_rate: u32,
    pub channels: u16,
    pub video_codec: String,
    pub audio_codec: String,
    /// Nominal stream bitrate in bits per second, 0 when ffprobe reports none.
    /// Older cached probes deserialize without it, so it is informational only.
    #[serde(default)]
    pub bitrate: u64,
}

impl MediaAsset {
    /// Duration used when placing this asset on the timeline.
    pub fn timeline_duration(&self) -> f64 {
        match self.kind {
            MediaKind::Image => 5.0,
            _ => {
                if self.duration > 0.01 {
                    self.duration
                } else {
                    5.0
                }
            }
        }
    }

    pub fn has_usable_audio(&self) -> bool {
        self.has_audio && self.kind != MediaKind::Image
    }
}

pub fn is_image_path(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "bmp" | "tif" | "tiff" | "webp" | "avif")
    )
}

fn parse_rate(value: Option<&serde_json::Value>) -> f32 {
    let Some(text) = value.and_then(|v| v.as_str()) else {
        return 0.0;
    };
    let mut parts = text.split('/');
    let num = parts
        .next()
        .and_then(|p| p.parse::<f64>().ok())
        .unwrap_or(0.0);
    let den = parts
        .next()
        .and_then(|p| p.parse::<f64>().ok())
        .unwrap_or(1.0);
    if num > 0.0 && den > 0.0 {
        (num / den) as f32
    } else {
        0.0
    }
}

fn parse_num(value: Option<&serde_json::Value>) -> f64 {
    match value {
        Some(serde_json::Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(serde_json::Value::String(s)) => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Inspect a media file with ffprobe and classify it.
pub fn probe(path: &Path) -> Result<MediaAsset> {
    let display_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());

    let json = ff::probe_json(path).with_context(|| {
        format!(
            "could not read media info for {} (is FFmpeg installed?)",
            path.display()
        )
    })?;

    let streams = json
        .get("streams")
        .and_then(|s| s.as_array())
        .cloned()
        .unwrap_or_default();

    let mut video_stream = None;
    let mut audio_stream = None;
    for stream in &streams {
        let kind = stream
            .get("codec_type")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        match kind {
            "video" => {
                let is_cover_art = stream
                    .get("disposition")
                    .and_then(|d| d.get("attached_pic"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0)
                    == 1;
                if !is_cover_art && video_stream.is_none() {
                    video_stream = Some(stream.clone());
                }
            }
            "audio" => {
                if audio_stream.is_none() {
                    audio_stream = Some(stream.clone());
                }
            }
            _ => {}
        }
    }

    let format_duration = parse_num(json.get("format").and_then(|f| f.get("duration")));
    let stream_duration = streams
        .iter()
        .map(|s| parse_num(s.get("duration")))
        .fold(0.0f64, f64::max);
    let mut duration = if format_duration > 0.0 {
        format_duration
    } else {
        stream_duration
    };

    let width = video_stream
        .as_ref()
        .and_then(|s| s.get("width"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let height = video_stream
        .as_ref()
        .and_then(|s| s.get("height"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;

    let mut fps = video_stream
        .as_ref()
        .map(|s| parse_rate(s.get("avg_frame_rate")))
        .unwrap_or(0.0)
        .max(0.0);
    if fps <= 0.0 {
        fps = video_stream
            .as_ref()
            .map(|s| parse_rate(s.get("r_frame_rate")))
            .unwrap_or(0.0);
    }
    if fps <= 0.0 || !fps.is_finite() {
        fps = 30.0;
    }

    let sample_rate = audio_stream
        .as_ref()
        .map(|s| parse_num(s.get("sample_rate")))
        .unwrap_or(0.0) as u32;
    let channels = audio_stream
        .as_ref()
        .and_then(|s| s.get("channels"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u16;

    let video_codec = video_stream
        .as_ref()
        .and_then(|s| s.get("codec_name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let audio_codec = audio_stream
        .as_ref()
        .and_then(|s| s.get("codec_name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    // The container figure covers muxed files; fall back to the streams for
    // files that only report per-stream rates.
    let bitrate = {
        let format_rate = json
            .get("format")
            .and_then(|f| f.get("bit_rate"))
            .map(|value| parse_num(Some(value)))
            .unwrap_or(0.0);
        let rate = if format_rate > 0.0 {
            format_rate
        } else {
            let stream_rate = video_stream
                .as_ref()
                .and_then(|s| s.get("bit_rate"))
                .map(|value| parse_num(Some(value)))
                .unwrap_or(0.0);
            if stream_rate > 0.0 {
                stream_rate
            } else {
                audio_stream
                    .as_ref()
                    .and_then(|s| s.get("bit_rate"))
                    .map(|value| parse_num(Some(value)))
                    .unwrap_or(0.0)
            }
        };
        if rate.is_finite() && rate > 0.0 {
            rate.round() as u64
        } else {
            0
        }
    };

    let has_video = video_stream.is_some();
    let has_audio = audio_stream.is_some();

    let mut kind = if has_video {
        MediaKind::Video
    } else if has_audio {
        MediaKind::Audio
    } else {
        return Err(anyhow!("no audio or video streams in {}", path.display()));
    };

    if is_image_path(path) && !has_audio {
        // Animated GIF/WebP/APNG files are videos: FFmpeg decodes them frame by
        // frame, which is what lets them play and loop on the timeline. Only a
        // still image is handed to the still image path (it decodes much faster
        // and never needs a decoder process).
        let frames = video_stream
            .as_ref()
            .and_then(|s| s.get("nb_frames"))
            .and_then(|v| {
                v.as_str()
                    .and_then(|t| t.parse::<u64>().ok())
                    .or_else(|| v.as_u64())
            })
            .unwrap_or(0);
        let animated = frames > 1 || duration > 0.15;
        if !animated {
            kind = MediaKind::Image;
            if duration <= 0.0 {
                duration = 0.0;
            }
        }
    }

    if kind == MediaKind::Image && (width == 0 || height == 0) {
        if let Ok((w, h)) = image::image_dimensions(path) {
            return Ok(MediaAsset {
                path: path.to_path_buf(),
                name: display_name,
                kind,
                duration: 0.0,
                width: w,
                height: h,
                fps: 30.0,
                has_video: false,
                has_audio: false,
                sample_rate: 0,
                channels: 0,
                video_codec,
                audio_codec,
                bitrate: 0,
            });
        }
    }

    Ok(MediaAsset {
        path: path.to_path_buf(),
        name: display_name,
        kind,
        duration,
        width,
        height,
        fps,
        has_video,
        has_audio,
        sample_rate: if sample_rate == 0 { 48000 } else { sample_rate },
        channels: channels.max(1),
        video_codec,
        audio_codec,
        bitrate,
    })
}

/// A decoded still image in BGRA, used by the compositor and thumbnails.
#[derive(Clone)]
pub struct ImageBuf {
    pub width: u32,
    pub height: u32,
    pub bgra: std::sync::Arc<Vec<u8>>,
}

impl ImageBuf {
    /// Bytes of pixel data this image occupies.
    pub fn bytes(&self) -> usize {
        self.bgra.len()
    }
}

/// Load a still image, downscaling very large images.
pub fn load_still(path: &Path) -> Result<ImageBuf> {
    const MAX_DIM: u32 = 3840;
    let img = image::open(path)
        .with_context(|| format!("could not decode image {}", path.display()))?
        .to_rgba8();
    let (w, h) = (img.width(), img.height());
    let img = if w > MAX_DIM || h > MAX_DIM {
        let scale = MAX_DIM as f32 / w.max(h) as f32;
        image::imageops::resize(
            &img,
            ((w as f32 * scale) as u32).max(1),
            ((h as f32 * scale) as u32).max(1),
            image::imageops::FilterType::Triangle,
        )
    } else {
        img
    };
    let (width, height) = (img.width(), img.height());
    let mut bgra = img.into_raw();
    for pixel in bgra.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Ok(ImageBuf {
        width,
        height,
        bgra: std::sync::Arc::new(bgra),
    })
}

/// Cached probe result, keyed on the file's size and modified time.
#[derive(serde::Serialize, serde::Deserialize)]
struct CachedMedia {
    /// Schema version of the cached probe. Bumped when `MediaAsset` gains a
    /// field the UI needs, so old entries are re-probed once instead of showing
    /// as "unknown" forever (bitrate was added in version 2).
    #[serde(default)]
    version: u32,
    fingerprint: String,
    asset: MediaAsset,
}

/// Current media cache schema version.
const MEDIA_CACHE_VERSION: u32 = 2;

/// Probe with a disk cache so reopening projects is near-instant.
pub fn probe_cached(path: &Path) -> Result<MediaAsset> {
    let fingerprint = crate::dirs::file_fingerprint(path).unwrap_or_default();
    if !fingerprint.is_empty() {
        let key = crate::dirs::hash_key(&fingerprint);
        let file = crate::dirs::cache_dir()
            .join("media")
            .join(format!("{key:016x}.json"));
        if let Ok(text) = std::fs::read_to_string(&file) {
            if let Ok(cached) = serde_json::from_str::<CachedMedia>(&text) {
                if cached.fingerprint == fingerprint && cached.version == MEDIA_CACHE_VERSION {
                    return Ok(cached.asset);
                }
            }
        }
        let asset = probe(path)?;
        if let Some(parent) = file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string(&CachedMedia {
            version: MEDIA_CACHE_VERSION,
            fingerprint,
            asset: asset.clone(),
        }) {
            let _ = std::fs::write(file, text);
        }
        return Ok(asset);
    }
    probe(path)
}
