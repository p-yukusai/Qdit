//! Hardware capability detection and encoder/decoder selection.
//!
//! FFmpeg exposes every hardware backend behind the same command line, so the
//! strategy is:
//!
//! 1. Ask FFmpeg which hwaccels/encoders exist on this machine.
//! 2. Prefer the native backend for the current OS (D3D11 on Windows,
//!    VideoToolbox on macOS, VAAPI on Linux), then CUDA/NVENC, AMF, QSV.
//! 3. Run a tiny trial encode once per encoder and cache the result, so a
//!    "listed but broken" encoder can never poison an export.
//! 4. Fall back to software encoders when nothing works.

use crate::ff;
use crate::platform;
use anyhow::{Result, bail};
use parking_lot::Mutex;
use rayon::prelude::*;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
    Vp9,
    ProRes,
    Mpeg4,
}

impl VideoCodec {
    pub const ALL: &'static [VideoCodec] = &[
        VideoCodec::H264,
        VideoCodec::Hevc,
        VideoCodec::Av1,
        VideoCodec::Vp9,
        VideoCodec::ProRes,
        VideoCodec::Mpeg4,
    ];

    pub fn label(self) -> &'static str {
        match self {
            VideoCodec::H264 => "H.264",
            VideoCodec::Hevc => "H.265 / HEVC",
            VideoCodec::Av1 => "AV1",
            VideoCodec::Vp9 => "VP9",
            VideoCodec::ProRes => "ProRes",
            VideoCodec::Mpeg4 => "MPEG-4",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            VideoCodec::H264 => "h264",
            VideoCodec::Hevc => "hevc",
            VideoCodec::Av1 => "av1",
            VideoCodec::Vp9 => "vp9",
            VideoCodec::ProRes => "prores",
            VideoCodec::Mpeg4 => "mpeg4",
        }
    }

    fn hardware_candidates(self) -> &'static [&'static str] {
        match self {
            VideoCodec::H264 => &[
                "h264_videotoolbox",
                "h264_nvenc",
                "h264_amf",
                "h264_qsv",
                "h264_vaapi",
                "h264_mf",
            ],
            VideoCodec::Hevc => &[
                "hevc_videotoolbox",
                "hevc_nvenc",
                "hevc_amf",
                "hevc_qsv",
                "hevc_vaapi",
                "hevc_mf",
            ],
            VideoCodec::Av1 => &["av1_nvenc", "av1_amf", "av1_qsv", "av1_vaapi"],
            VideoCodec::Vp9 => &["vp9_qsv", "vp9_vaapi"],
            VideoCodec::ProRes => &["prores_videotoolbox"],
            VideoCodec::Mpeg4 => &[],
        }
    }

    fn software_candidates(self) -> &'static [&'static str] {
        match self {
            VideoCodec::H264 => &["libx264"],
            VideoCodec::Hevc => &["libx265"],
            VideoCodec::Av1 => &["libsvtav1", "libaom-av1"],
            VideoCodec::Vp9 => &["libvpx-vp9"],
            VideoCodec::ProRes => &["prores_ks"],
            VideoCodec::Mpeg4 => &["mpeg4"],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum AudioCodec {
    Aac,
    Opus,
    Mp3,
    Flac,
    PcmS16,
}

impl AudioCodec {
    pub fn label(self) -> &'static str {
        match self {
            AudioCodec::Aac => "AAC",
            AudioCodec::Opus => "Opus",
            AudioCodec::Mp3 => "MP3",
            AudioCodec::Flac => "FLAC",
            AudioCodec::PcmS16 => "PCM 16-bit",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Container {
    Mp4,
    Mov,
    Mkv,
    Webm,
    Avi,
    Ts,
    M4a,
    Mp3,
    Wav,
    Flac,
}

impl Container {
    pub const ALL: &'static [Container] = &[
        Container::Mp4,
        Container::Mov,
        Container::Mkv,
        Container::Webm,
        Container::Avi,
        Container::Ts,
        Container::M4a,
        Container::Mp3,
        Container::Wav,
        Container::Flac,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Container::Mp4 => "MP4 (.mp4)",
            Container::Mov => "QuickTime (.mov)",
            Container::Mkv => "Matroska (.mkv)",
            Container::Webm => "WebM (.webm)",
            Container::Avi => "AVI (.avi)",
            Container::Ts => "MPEG-TS (.ts)",
            Container::M4a => "M4A audio (.m4a)",
            Container::Mp3 => "MP3 audio (.mp3)",
            Container::Wav => "WAV audio (.wav)",
            Container::Flac => "FLAC audio (.flac)",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Container::Mp4 => "mp4",
            Container::Mov => "mov",
            Container::Mkv => "mkv",
            Container::Webm => "webm",
            Container::Avi => "avi",
            Container::Ts => "ts",
            Container::M4a => "m4a",
            Container::Mp3 => "mp3",
            Container::Wav => "wav",
            Container::Flac => "flac",
        }
    }

    pub fn audio_only(self) -> bool {
        matches!(
            self,
            Container::M4a | Container::Mp3 | Container::Wav | Container::Flac
        )
    }

    pub fn video_codecs(self) -> &'static [VideoCodec] {
        match self {
            Container::Mp4 => &[VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1],
            Container::Mov => &[
                VideoCodec::H264,
                VideoCodec::Hevc,
                VideoCodec::ProRes,
                VideoCodec::Av1,
            ],
            Container::Mkv => &[
                VideoCodec::H264,
                VideoCodec::Hevc,
                VideoCodec::Av1,
                VideoCodec::Vp9,
                VideoCodec::ProRes,
                VideoCodec::Mpeg4,
            ],
            Container::Webm => &[VideoCodec::Vp9, VideoCodec::Av1],
            Container::Avi => &[VideoCodec::Mpeg4, VideoCodec::H264],
            Container::Ts => &[VideoCodec::H264, VideoCodec::Hevc],
            _ => &[],
        }
    }

    pub fn audio_codecs(self) -> &'static [AudioCodec] {
        match self {
            Container::Mp4 => &[AudioCodec::Aac, AudioCodec::Mp3],
            Container::Mov => &[AudioCodec::Aac, AudioCodec::PcmS16, AudioCodec::Mp3],
            Container::Mkv => &[
                AudioCodec::Aac,
                AudioCodec::Opus,
                AudioCodec::Mp3,
                AudioCodec::Flac,
                AudioCodec::PcmS16,
            ],
            Container::Webm => &[AudioCodec::Opus],
            Container::Avi => &[AudioCodec::Mp3, AudioCodec::Aac, AudioCodec::PcmS16],
            Container::Ts => &[AudioCodec::Aac, AudioCodec::Mp3],
            Container::M4a => &[AudioCodec::Aac],
            Container::Mp3 => &[AudioCodec::Mp3],
            Container::Wav => &[AudioCodec::PcmS16],
            Container::Flac => &[AudioCodec::Flac],
        }
    }

    pub fn default_video_codec(self) -> VideoCodec {
        self.video_codecs()
            .first()
            .copied()
            .unwrap_or(VideoCodec::H264)
    }

    pub fn default_audio_codec(self) -> AudioCodec {
        self.audio_codecs()
            .first()
            .copied()
            .unwrap_or(AudioCodec::Aac)
    }

    pub fn muxer(self) -> &'static str {
        match self {
            Container::Mp4 | Container::M4a => "mp4",
            Container::Mov => "mov",
            Container::Mkv => "matroska",
            Container::Webm => "webm",
            Container::Avi => "avi",
            Container::Ts => "mpegts",
            Container::Mp3 => "mp3",
            Container::Wav => "wav",
            Container::Flac => "flac",
        }
    }

    pub fn muxer_args(self) -> Vec<String> {
        match self {
            Container::Mp4 | Container::Mov | Container::M4a => {
                vec!["-movflags".into(), "+faststart".into()]
            }
            _ => Vec::new(),
        }
    }

    pub fn from_extension(ext: &str) -> Option<Container> {
        Container::ALL
            .iter()
            .copied()
            .find(|c| c.extension().eq_ignore_ascii_case(ext))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    Low,
    Medium,
    High,
    Ultra,
}

impl Quality {
    pub fn label(self) -> &'static str {
        match self {
            Quality::Low => "Low",
            Quality::Medium => "Medium",
            Quality::High => "High",
            Quality::Ultra => "Ultra",
        }
    }

    /// Bitrate multiplier relative to `width * height * fps`.
    fn bitrate_factor(self) -> f64 {
        match self {
            Quality::Low => 0.05,
            Quality::Medium => 0.09,
            Quality::High => 0.15,
            Quality::Ultra => 0.24,
        }
    }

    fn crf(self) -> u32 {
        match self {
            Quality::Low => 30,
            Quality::Medium => 25,
            Quality::High => 20,
            Quality::Ultra => 15,
        }
    }

    fn qp(self) -> u32 {
        match self {
            Quality::Low => 32,
            Quality::Medium => 26,
            Quality::High => 21,
            Quality::Ultra => 16,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Nvenc,
    Amf,
    Qsv,
    Mf,
    Vaapi,
    VideoToolbox,
    X264,
    X265,
    SvtAv1,
    AomAv1,
    VpxVp9,
    ProResKs,
    ProResVt,
    Mpeg4,
}

fn family_of(name: &str) -> Family {
    if name.ends_with("_nvenc") {
        Family::Nvenc
    } else if name.ends_with("_amf") {
        Family::Amf
    } else if name.ends_with("_qsv") {
        Family::Qsv
    } else if name.ends_with("_mf") {
        Family::Mf
    } else if name.ends_with("_vaapi") {
        Family::Vaapi
    } else if name == "h264_videotoolbox" || name == "hevc_videotoolbox" {
        Family::VideoToolbox
    } else if name == "prores_videotoolbox" {
        Family::ProResVt
    } else if name == "libx264" {
        Family::X264
    } else if name == "libx265" {
        Family::X265
    } else if name == "libsvtav1" {
        Family::SvtAv1
    } else if name == "libaom-av1" {
        Family::AomAv1
    } else if name == "libvpx-vp9" {
        Family::VpxVp9
    } else if name == "prores_ks" {
        Family::ProResKs
    } else {
        Family::Mpeg4
    }
}

fn family_is_hardware(family: Family) -> bool {
    matches!(
        family,
        Family::Nvenc
            | Family::Amf
            | Family::Qsv
            | Family::Mf
            | Family::Vaapi
            | Family::VideoToolbox
            | Family::ProResVt
    )
}

/// A concrete encoder invocation.
#[derive(Debug, Clone)]
pub struct EncoderChoice {
    pub name: String,
    pub hardware: bool,
    /// Arguments that must appear before `-i` (e.g. `-vaapi_device`).
    pub pre_input: Vec<String>,
    /// Codec arguments appended after `-c:v <name>`.
    pub args: Vec<String>,
    pub pix_fmt: &'static str,
    /// Filter fragment inserted after the BGRA input (e.g. `format=nv12,hwupload`).
    pub upload_filter: Option<String>,
}

impl EncoderChoice {
    pub fn describe(&self) -> String {
        if self.hardware {
            format!("{} (hardware)", self.name)
        } else {
            format!("{} (software)", self.name)
        }
    }
}

pub struct HwInfo {
    pub version: String,
    pub hwaccels: Vec<String>,
    pub encoders: Vec<String>,
    pub filters: Vec<String>,
    pub gpus: Vec<String>,
    pub fingerprint: String,
    verified: Mutex<HashMap<String, bool>>,
}

/// On-disk cache of the (slow) capability probing.
#[derive(serde::Serialize, serde::Deserialize)]
struct CacheFile {
    fingerprint: String,
    version: String,
    hwaccels: Vec<String>,
    encoders: Vec<String>,
    filters: Vec<String>,
    gpus: Vec<String>,
    verified: HashMap<String, bool>,
}

impl std::fmt::Debug for HwInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HwInfo")
            .field("encoders", &self.encoders.len())
            .field("hwaccels", &self.hwaccels)
            .field("gpus", &self.gpus)
            .finish()
    }
}

fn parse_tool_listing(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in text.lines() {
        let line = line.trim_start();
        let mut parts = line.split_whitespace();
        let Some(first) = parts.next() else { continue };
        if first.starts_with('-') || !first.chars().any(|c| c.is_ascii_alphabetic()) {
            continue;
        }
        // Encoder/decoder listings look like "V....D h264_nvenc  description".
        let name = if first.len() >= 6
            && first
                .chars()
                .all(|c| matches!(c, 'V' | 'A' | 'S' | 'F' | 'D' | 'X' | 'B' | '.'))
        {
            match parts.next() {
                Some(name) => name,
                None => continue,
            }
        } else {
            first
        };
        if name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            names.push(name.to_string());
        }
    }
    names
}

impl HwInfo {
    /// Fast startup path: use the cached profile when the FFmpeg binary is
    /// unchanged, otherwise probe (which takes a second or so) and cache it.
    pub fn load_fast() -> (Self, bool) {
        let fingerprint = ff::ffmpeg()
            .ok()
            .and_then(|path| crate::dirs::file_fingerprint(&path))
            .unwrap_or_default();
        if !fingerprint.is_empty() {
            let cache_file = cache_file_path();
            if let Ok(text) = std::fs::read_to_string(&cache_file) {
                if let Ok(cache) = serde_json::from_str::<CacheFile>(&text) {
                    if cache.fingerprint == fingerprint {
                        return (
                            Self {
                                version: cache.version,
                                hwaccels: cache.hwaccels,
                                encoders: cache.encoders,
                                filters: cache.filters,
                                gpus: cache.gpus,
                                fingerprint,
                                verified: Mutex::new(cache.verified),
                            },
                            true,
                        );
                    }
                }
            }
        }
        let info = Self::detect();
        info.save_cache();
        (info, false)
    }

    pub fn detect() -> Self {
        let fingerprint = ff::ffmpeg()
            .ok()
            .and_then(|path| crate::dirs::file_fingerprint(&path))
            .unwrap_or_default();
        let mut info = Self {
            version: String::new(),
            hwaccels: Vec::new(),
            encoders: Vec::new(),
            filters: Vec::new(),
            gpus: platform::detect_gpus(),
            fingerprint,
            verified: Mutex::new(HashMap::new()),
        };
        if let Ok(ffmpeg) = ff::ffmpeg() {
            if let Ok(text) = ff::run_text(&ffmpeg, &["-hide_banner", "-version"]) {
                info.version = text.lines().next().unwrap_or_default().trim().to_string();
            }
            if let Ok(text) = ff::run_text(&ffmpeg, &["-hide_banner", "-hwaccels"]) {
                for line in text.lines().skip(1) {
                    let line = line.trim();
                    if !line.is_empty() && !line.starts_with('H') {
                        info.hwaccels.push(line.to_string());
                    }
                }
            }
            if let Ok(text) = ff::run_text(&ffmpeg, &["-hide_banner", "-encoders"]) {
                info.encoders = parse_tool_listing(&text);
            }
            if let Ok(text) = ff::run_text(&ffmpeg, &["-hide_banner", "-filters"]) {
                info.filters = parse_tool_listing(&text);
            }
        }
        info
    }

    pub fn save_cache(&self) {
        let cache = CacheFile {
            fingerprint: self.fingerprint.clone(),
            version: self.version.clone(),
            hwaccels: self.hwaccels.clone(),
            encoders: self.encoders.clone(),
            filters: self.filters.clone(),
            gpus: self.gpus.clone(),
            verified: self.verified.lock().clone(),
        };
        if let Ok(text) = serde_json::to_string(&cache) {
            let _ = std::fs::write(cache_file_path(), text);
        }
    }

    pub fn verified_snapshot(&self) -> HashMap<String, bool> {
        self.verified.lock().clone()
    }

    /// Best hardware encoder we already verified (no trial run, UI-safe).
    pub fn cached_hardware_encoder(&self, codec: VideoCodec) -> Option<String> {
        let verified = self.verified.lock();
        codec.hardware_candidates().iter().find_map(|name| {
            if self.has_encoder(name) && *verified.get(*name).unwrap_or(&false) {
                Some(encoder_brand(name).to_string())
            } else {
                None
            }
        })
    }

    pub fn has_encoder(&self, name: &str) -> bool {
        self.encoders.iter().any(|e| e == name)
    }

    pub fn has_hwaccel(&self, name: &str) -> bool {
        self.hwaccels.iter().any(|h| h == name)
    }

    /// Hardware decoding arguments, or `None` for software decode.
    ///
    /// Retry logic in the renderer falls back to software automatically if a
    /// stream cannot be decoded with the selected accelerator.
    pub fn decode_args(&self) -> Option<Vec<String>> {
        let candidates: &[&str] = if cfg!(windows) {
            &["d3d11va", "dxva2", "cuda", "qsv"]
        } else if cfg!(target_os = "macos") {
            &["videotoolbox"]
        } else {
            &["vaapi", "cuda", "vulkan", "drm"]
        };
        for candidate in candidates {
            if !self.has_hwaccel(candidate) {
                continue;
            }
            let mut args = vec!["-hwaccel".to_string(), candidate.to_string()];
            if *candidate == "vaapi" {
                let Some(device) = platform::vaapi_device() else {
                    continue;
                };
                args.push("-hwaccel_device".into());
                args.push(device.to_string_lossy().into_owned());
            }
            return Some(args);
        }
        None
    }

    pub fn decode_label(&self) -> &'static str {
        match self.decode_args().as_deref() {
            Some(args) => match args.first().map(String::as_str) {
                Some("-hwaccel") => match args.get(1).map(String::as_str) {
                    Some("d3d11va") => "D3D11VA",
                    Some("dxva2") => "DXVA2",
                    Some("cuda") => "CUDA",
                    Some("videotoolbox") => "VideoToolbox",
                    Some("vaapi") => "VAAPI",
                    Some("qsv") => "QSV",
                    Some("vulkan") => "Vulkan",
                    _ => "Hardware",
                },
                _ => "Hardware",
            },
            None => "Software",
        }
    }

    /// Run (and cache) a small trial encode to check that an encoder really works.
    pub fn encoder_works(&self, name: &str) -> bool {
        if let Some(result) = self.verified.lock().get(name) {
            return *result;
        }
        let result = self.run_encoder_trial(name);
        self.verified.lock().insert(name.to_string(), result);
        result
    }

    fn run_encoder_trial(&self, name: &str) -> bool {
        let Ok(ffmpeg) = ff::ffmpeg() else {
            return false;
        };
        let mut cmd = ff::app_cmd(&ffmpeg);
        cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"]);
        let family = family_of(name);
        match family {
            Family::Vaapi => {
                let Some(device) = platform::vaapi_device() else {
                    return false;
                };
                cmd.arg("-vaapi_device").arg(device);
            }
            _ => {}
        }
        if family == Family::Qsv {
            cmd.args(["-init_hw_device", "qsv=hw", "-filter_hw_device", "hw"]);
        }
        cmd.args([
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
            "-s",
            "256x144",
            "-r",
            "30",
            "-i",
            "pipe:0",
            "-frames:v",
            "4",
        ]);
        if family == Family::Vaapi {
            cmd.args(["-vf", "format=nv12,hwupload"]);
        }
        cmd.args(["-c:v", name, "-f", "null", "-"]);
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let Ok(mut child) = cmd.spawn() else {
            return false;
        };
        if let Some(mut stdin) = child.stdin.take() {
            // 256x144 yuv420p = 55_296 bytes/frame.
            let frame = vec![16u8; 55_296];
            for _ in 0..6 {
                if std::io::Write::write_all(&mut stdin, &frame).is_err() {
                    break;
                }
            }
        }
        matches!(child.wait(), Ok(status) if status.success())
    }

    fn bitrate(&self, width: u32, height: u32, fps: f32, quality: Quality) -> u64 {
        let pixels = (width.max(2) as f64) * (height.max(2) as f64) * (fps.max(1.0) as f64);
        let raw = pixels * quality.bitrate_factor();
        raw.clamp(800_000.0, 120_000_000.0) as u64
    }

    fn build_encoder(
        &self,
        name: &str,
        width: u32,
        height: u32,
        fps: f32,
        quality: Quality,
    ) -> EncoderChoice {
        let family = family_of(name);
        let hardware = family_is_hardware(family);
        let bitrate = self.bitrate(width, height, fps, quality);
        let mut pre_input = Vec::new();
        let mut args = Vec::new();
        let mut pix_fmt = "yuv420p";
        let mut upload_filter = None;

        match family {
            Family::Nvenc => {
                args.extend([
                    "-preset".into(),
                    "p5".into(),
                    "-rc".into(),
                    "vbr".into(),
                    "-b:v".into(),
                    bitrate.to_string(),
                    "-maxrate".into(),
                    (bitrate * 2).to_string(),
                    "-bufsize".into(),
                    (bitrate * 4).to_string(),
                ]);
            }
            Family::Amf => {
                args.extend([
                    "-quality".into(),
                    "balanced".into(),
                    "-rc".into(),
                    "cbr".into(),
                    "-b:v".into(),
                    bitrate.to_string(),
                ]);
            }
            Family::Qsv => {
                args.extend([
                    "-preset".into(),
                    "medium".into(),
                    "-b:v".into(),
                    bitrate.to_string(),
                ]);
            }
            Family::Mf => {
                args.extend(["-b:v".into(), bitrate.to_string()]);
            }
            Family::Vaapi => {
                if let Some(device) = platform::vaapi_device() {
                    pre_input.push("-vaapi_device".into());
                    pre_input.push(device.to_string_lossy().into_owned());
                }
                args.extend([
                    "-b:v".into(),
                    bitrate.to_string(),
                    "-qp".into(),
                    quality.qp().to_string(),
                ]);
                upload_filter = Some("format=nv12,hwupload".to_string());
            }
            Family::VideoToolbox => {
                let q = match quality {
                    Quality::Low => 45,
                    Quality::Medium => 60,
                    Quality::High => 75,
                    Quality::Ultra => 90,
                };
                args.extend([
                    "-q:v".into(),
                    q.to_string(),
                    "-allow_sw".into(),
                    "1".into(),
                    "-realtime".into(),
                    "0".into(),
                ]);
            }
            Family::ProResVt => {
                args.extend(["-profile:v".into(), "3".into()]);
                pix_fmt = "yuv422p10le";
            }
            Family::X264 => {
                args.extend([
                    "-preset".into(),
                    "medium".into(),
                    "-crf".into(),
                    quality.crf().to_string(),
                ]);
            }
            Family::X265 => {
                args.extend([
                    "-preset".into(),
                    "medium".into(),
                    "-crf".into(),
                    quality.crf().to_string(),
                ]);
            }
            Family::SvtAv1 => {
                args.extend([
                    "-preset".into(),
                    "6".into(),
                    "-crf".into(),
                    quality.crf().to_string(),
                ]);
            }
            Family::AomAv1 => {
                args.extend([
                    "-crf".into(),
                    quality.crf().to_string(),
                    "-b:v".into(),
                    "0".into(),
                    "-cpu-used".into(),
                    "4".into(),
                    "-row-mt".into(),
                    "1".into(),
                ]);
            }
            Family::VpxVp9 => {
                args.extend([
                    "-crf".into(),
                    quality.crf().to_string(),
                    "-b:v".into(),
                    "0".into(),
                    "-row-mt".into(),
                    "1".into(),
                    "-cpu-used".into(),
                    "2".into(),
                ]);
            }
            Family::ProResKs => {
                args.extend([
                    "-profile:v".into(),
                    "3".into(),
                    "-vendor".into(),
                    "apl0".into(),
                ]);
                pix_fmt = "yuv422p10le";
            }
            Family::Mpeg4 => {
                args.extend(["-qscale:v".into(), "3".into()]);
            }
        }

        EncoderChoice {
            name: name.to_string(),
            hardware,
            pre_input,
            args,
            pix_fmt,
            upload_filter,
        }
    }

    /// Choose the best available encoder for `codec`.
    pub fn choose_encoder(
        &self,
        codec: VideoCodec,
        prefer_hardware: bool,
        width: u32,
        height: u32,
        fps: f32,
        quality: Quality,
    ) -> EncoderChoice {
        if prefer_hardware {
            for candidate in codec.hardware_candidates() {
                if self.has_encoder(candidate) && self.encoder_works(candidate) {
                    return self.build_encoder(candidate, width, height, fps, quality);
                }
            }
        }
        for candidate in codec.software_candidates() {
            if self.has_encoder(candidate) {
                return self.build_encoder(candidate, width, height, fps, quality);
            }
        }
        // Last resort: let FFmpeg pick a native encoder by codec name.
        let fallback = match codec {
            VideoCodec::H264 => "libx264",
            VideoCodec::Hevc => "libx265",
            VideoCodec::Av1 => "libsvtav1",
            VideoCodec::Vp9 => "libvpx-vp9",
            VideoCodec::ProRes => "prores_ks",
            VideoCodec::Mpeg4 => "mpeg4",
        };
        self.build_encoder(fallback, width, height, fps, quality)
    }

    /// Audio encoder name and quality args for a codec.
    pub fn audio_encoder(&self, codec: AudioCodec) -> (String, Vec<String>) {
        match codec {
            AudioCodec::Aac => ("aac".to_string(), vec!["-b:a".into(), "192k".into()]),
            AudioCodec::Opus => (
                if self.has_encoder("libopus") {
                    "libopus".to_string()
                } else {
                    "opus".to_string()
                },
                vec!["-b:a".into(), "160k".into()],
            ),
            AudioCodec::Mp3 => (
                if self.has_encoder("libmp3lame") {
                    "libmp3lame".to_string()
                } else {
                    "mp3".to_string()
                },
                vec!["-q:a".into(), "2".into()],
            ),
            AudioCodec::Flac => ("flac".to_string(), Vec::new()),
            AudioCodec::PcmS16 => ("pcm_s16le".to_string(), Vec::new()),
        }
    }

    /// One-line summary used by the status bar.
    pub fn summary(&self) -> String {
        let gpu = if self.gpus.is_empty() {
            "no GPU reported".to_string()
        } else {
            self.gpus.join(", ")
        };
        format!(
            "{} | decode: {} | {}",
            gpu,
            self.decode_label(),
            self.version
        )
    }

    /// Verify the hardware encoders we care about, in the background.
    pub fn verify_common_encoders(&self) {
        if self.gpus.is_empty() {
            // A cached profile created on a minimal PATH can miss the GPU list.
            let gpus = platform::detect_gpus();
            if !gpus.is_empty() {
                let mut cache = CacheFile {
                    fingerprint: self.fingerprint.clone(),
                    version: self.version.clone(),
                    hwaccels: self.hwaccels.clone(),
                    encoders: self.encoders.clone(),
                    filters: self.filters.clone(),
                    gpus,
                    verified: self.verified.lock().clone(),
                };
                cache.version = self.version.clone();
                if let Ok(text) = serde_json::to_string(&cache) {
                    let _ = std::fs::write(cache_file_path(), text);
                }
            }
        }
        // Trial encodes are independent of each other and each one is a full
        // ffmpeg process, so verify the candidates concurrently instead of
        // queueing them behind one another at startup.
        let pending: Vec<&'static str> = {
            let verified = self.verified.lock();
            let mut pending: Vec<&'static str> = Vec::new();
            for codec in VideoCodec::ALL {
                for name in codec.hardware_candidates() {
                    if self.has_encoder(name) && !verified.contains_key(*name) {
                        pending.push(name);
                    }
                }
            }
            pending
        };
        if !pending.is_empty() {
            pending.par_iter().for_each(|name| {
                let _ = self.encoder_works(name);
            });
            self.save_cache();
        }
    }
}

/// A temp file name inside the system temp dir, unique per process/thread.
pub fn temp_path(tag: &str, extension: &str) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "qdit-{tag}-{}-{stamp}.{extension}",
        std::process::id()
    ))
}

/// Resolve a user supplied path's container from its extension.
pub fn container_for_path(path: &std::path::Path) -> Option<Container> {
    path.extension()
        .and_then(|e| e.to_str())
        .and_then(Container::from_extension)
}

/// Validate codec/container combinations before exporting.
pub fn validate(codec: VideoCodec, audio: AudioCodec, container: Container) -> Result<()> {
    if !container.audio_only() {
        let codecs = container.video_codecs();
        if !codecs.contains(&codec) {
            bail!(
                "{} does not support {} video. Try {}.",
                container.label(),
                codec.label(),
                codecs
                    .iter()
                    .map(|c| c.label())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    let audios = container.audio_codecs();
    if !audios.contains(&audio) {
        bail!(
            "{} does not support {} audio. Try {}.",
            container.label(),
            audio.label(),
            audios
                .iter()
                .map(|c| c.label())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}

/// Force the output path to carry the container's extension.
pub fn with_container_extension(path: PathBuf, container: Container) -> PathBuf {
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case(container.extension()) => path,
        _ => path.with_extension(container.extension()),
    }
}

fn cache_file_path() -> PathBuf {
    crate::dirs::cache_dir().join("hw.json")
}

/// Human readable brand for an encoder name.
pub fn encoder_brand(name: &str) -> &'static str {
    if name.ends_with("_nvenc") {
        "NVENC"
    } else if name.ends_with("_amf") {
        "AMF"
    } else if name.ends_with("_qsv") {
        "QSV"
    } else if name.ends_with("_vaapi") {
        "VAAPI"
    } else if name.ends_with("_videotoolbox") {
        "VideoToolbox"
    } else if name.ends_with("_mf") {
        "MediaFoundation"
    } else {
        "software"
    }
}
