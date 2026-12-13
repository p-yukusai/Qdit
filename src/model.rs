//! Timeline data model: project, tracks and clips.

use crate::media::{MediaAsset, MediaKind};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub type ClipId = u64;
pub type TrackId = u64;

fn sample_of(key: &TransformKey) -> TransformSample {
    TransformSample {
        scale: key.scale,
        rotation: key.rotation,
        offset_x: key.offset_x,
        offset_y: key.offset_y,
        opacity: key.opacity,
        skew: key.skew,
        morph_x: key.morph_x,
        morph_y: key.morph_y,
    }
}

/// Interpolate a key list that is already ordered by time.
fn transform_at_sorted(keys: &[TransformKey], elapsed: f64) -> TransformSample {
    if elapsed <= keys[0].t {
        return sample_of(&keys[0]);
    }
    if let Some(last) = keys.last()
        && elapsed >= last.t
    {
        return sample_of(last);
    }
    for pair in keys.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        if elapsed >= a.t && elapsed <= b.t {
            let span = (b.t - a.t).max(1e-9);
            let u = ((elapsed - a.t) / span).clamp(0.0, 1.0);
            let eased = a.ease.apply(u as f32);
            let lerp = |x: f32, y: f32| x + (y - x) * eased;
            return TransformSample {
                scale: lerp(a.scale, b.scale),
                rotation: lerp(a.rotation, b.rotation),
                offset_x: lerp(a.offset_x, b.offset_x),
                offset_y: lerp(a.offset_y, b.offset_y),
                opacity: lerp(a.opacity, b.opacity),
                skew: lerp(a.skew, b.skew),
                morph_x: lerp(a.morph_x, b.morph_x),
                morph_y: lerp(a.morph_y, b.morph_y),
            };
        }
    }
    sample_of(&keys[0])
}

/// Interpolate volume keys from a list already ordered by time.
fn gain_at_sorted(keys: &[TransformKey], elapsed: f64, base: f32) -> f32 {
    let mut previous: Option<&TransformKey> = None;
    let mut next: Option<&TransformKey> = None;
    for key in keys.iter().filter(|key| key.gain.is_some()) {
        if key.t <= elapsed {
            previous = Some(key);
        } else {
            next = Some(key);
            break;
        }
    }
    let value = |key: &TransformKey| key.gain.unwrap_or(base);
    match (previous, next) {
        (None, Some(b)) => value(b),
        (Some(a), None) => value(a),
        (Some(a), Some(b)) => {
            let span = (b.t - a.t).max(1e-9);
            let u = ((elapsed - a.t) / span).clamp(0.0, 1.0);
            let eased = a.ease.apply(u as f32) as f64;
            value(a) + (value(b) - value(a)) * eased as f32
        }
        (None, None) => base,
    }
}

/// Interpolate a blur key list that is already ordered by time.
fn blur_at_sorted(keys: &[BlurKey], time: f64, base: BlurRegion) -> BlurRegion {
    if time <= keys[0].t {
        return keys[0].region.clamped();
    }
    if let Some(last) = keys.last()
        && time >= last.t
    {
        return last.region.clamped();
    }
    for pair in keys.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        if time >= a.t && time <= b.t {
            let span = (b.t - a.t).max(1e-9);
            let u = ((time - a.t) / span).clamp(0.0, 1.0);
            let eased = a.ease.apply(u as f32);
            let lerp = |x: f32, y: f32| x + (y - x) * eased;
            let ar = a.region;
            let br = b.region;
            return BlurRegion {
                x: lerp(ar.x, br.x),
                y: lerp(ar.y, br.y),
                w: lerp(ar.w, br.w),
                h: lerp(ar.h, br.h),
                // Algorithms and mask shapes are discrete: hold the outgoing
                // value until the next key is reached.
                kind: if u >= 1.0 { br.kind } else { ar.kind },
                kernel: (lerp(ar.kernel as f32, br.kernel as f32).round() as u32) | 1,
                shape: if u >= 1.0 { br.shape } else { ar.shape },
            }
            .clamped();
        }
    }
    base
}

fn default_scale() -> f32 {
    1.0
}

fn default_morph() -> f32 {
    1.0
}

fn default_contrast() -> f32 {
    1.0
}

fn default_saturation() -> f32 {
    1.0
}

fn default_speed() -> f32 {
    1.0
}

fn default_cull_offscreen() -> bool {
    true
}

fn default_background_alpha() -> u8 {
    0
}

fn default_key_color() -> [u8; 3] {
    [0, 177, 64]
}

fn default_key_tolerance() -> f32 {
    0.18
}

fn default_key_softness() -> f32 {
    0.08
}

fn default_true() -> bool {
    true
}

fn default_motion_fps() -> f32 {
    8.0
}

/// How a child clip maps its master's keyframe times.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum KeySyncMode {
    /// Keep the same offset from each clip's start (keys travel with the clip).
    #[default]
    Relative,
    /// Keep the same absolute timeline position (keys stay put on the timeline).
    Absolute,
}

impl KeySyncMode {
    pub const ALL: &'static [KeySyncMode] = &[KeySyncMode::Relative, KeySyncMode::Absolute];

    pub fn label(self) -> &'static str {
        match self {
            KeySyncMode::Relative => "Relative",
            KeySyncMode::Absolute => "Absolute",
        }
    }
}

/// Links a clip's keyframes to another clip that acts as the master.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct KeySync {
    pub master: ClipId,
    #[serde(default)]
    pub mode: KeySyncMode,
    /// Constant transform delta applied on top of the master's relative keys so
    /// attaching a relative child never shifts the asset from its current
    /// position.
    #[serde(default)]
    pub bias: KeySyncBias,
    /// Clip-relative time of the maintained child key (the relative origin).
    #[serde(default)]
    pub anchor_t: f64,
    /// The child's transform at the anchor, preserved across mode switches.
    #[serde(default)]
    pub anchor: KeySyncBias,
}

/// Constant offset added to relative keyframe values.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct KeySyncBias {
    #[serde(default)]
    pub scale: f32,
    #[serde(default)]
    pub rotation: f32,
    #[serde(default)]
    pub offset_x: f32,
    #[serde(default)]
    pub offset_y: f32,
    #[serde(default)]
    pub opacity: f32,
    #[serde(default)]
    pub gain: f32,
    #[serde(default)]
    pub skew: f32,
    #[serde(default)]
    pub morph_x: f32,
    #[serde(default)]
    pub morph_y: f32,
}

/// Normalised rectangle used by motion tracking, in source-frame coordinates.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct MotionRegion {
    #[serde(default)]
    pub x: f32,
    #[serde(default)]
    pub y: f32,
    #[serde(default = "default_motion_size")]
    pub w: f32,
    #[serde(default = "default_motion_size")]
    pub h: f32,
}

fn default_motion_size() -> f32 {
    0.25
}

impl Default for MotionRegion {
    fn default() -> Self {
        Self {
            x: 0.375,
            y: 0.375,
            w: default_motion_size(),
            h: default_motion_size(),
        }
    }
}

impl MotionRegion {
    pub fn clamped(self) -> Self {
        let x = self.x.clamp(0.0, 0.999);
        let y = self.y.clamp(0.0, 0.999);
        let w = self.w.clamp(0.01, 1.0 - x);
        let h = self.h.clamp(0.01, 1.0 - y);
        Self { x, y, w, h }
    }

    pub fn centre(self) -> (f32, f32) {
        let region = self.clamped();
        (region.x + region.w * 0.5, region.y + region.h * 0.5)
    }
}

/// One tracking sample: the region's displacement from its first position,
/// normalised to the source frame.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
pub struct MotionSample {
    pub t: f64,
    pub dx: f32,
    pub dy: f32,
}

/// Cached motion track for a clip, computed ahead of playback/export.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MotionTrack {
    #[serde(default)]
    pub region: MotionRegion,
    #[serde(default = "default_motion_fps")]
    pub fps: f32,
    /// Source offset (seconds) where sample `t = 0` was taken.
    #[serde(default)]
    pub source_start: f64,
    /// Source length of one loop (seconds), or 0 for a one-shot track.
    #[serde(default)]
    pub loop_source: f64,
    /// Playback speed the samples were captured at; sample times are timeline
    /// seconds at this speed, so a later speed change still maps to the same
    /// source frames.
    #[serde(default = "default_speed")]
    pub speed: f32,
    /// Easing used between tracked samples. Every editor easing is available.
    #[serde(default)]
    pub ease: EaseType,
    #[serde(default)]
    pub samples: Vec<MotionSample>,
}

impl MotionTrack {
    pub fn last_time(&self) -> f64 {
        self.samples.last().map(|sample| sample.t).unwrap_or(0.0)
    }

    /// Displacement for a clip at absolute timeline time `t`.
    ///
    /// Samples are anchored to source time, not timeline time, so a looping
    /// clip repeats the tracked movement for its whole timeline length and a
    /// trimmed/speed-changed clip still reads the matching source frames.
    pub fn offset_for_clip(&self, clip: &Clip, t: f64) -> (f32, f32) {
        let elapsed = (t - clip.start).max(0.0);
        let source = clip.source_time(elapsed);
        let track_speed = self.speed.max(0.25) as f64;
        let source_offset = if self.loop_source > 0.001 {
            (source - self.source_start).rem_euclid(self.loop_source)
        } else {
            (source - self.source_start).max(0.0)
        };
        // Featureless or very short tracks simply hold their only sample.
        if self.samples.len() <= 1 {
            return self
                .samples
                .first()
                .map(|sample| (sample.dx, sample.dy))
                .unwrap_or((0.0, 0.0));
        }
        self.offset_at((source_offset / track_speed).max(0.0))
    }

    /// Displacement at `elapsed` seconds along the stored sample axis.
    pub fn offset_at(&self, elapsed: f64) -> (f32, f32) {
        if self.samples.is_empty() {
            return (0.0, 0.0);
        }
        if elapsed <= self.samples[0].t {
            return (self.samples[0].dx, self.samples[0].dy);
        }
        let last = self.samples.len() - 1;
        if elapsed >= self.samples[last].t {
            return (self.samples[last].dx, self.samples[last].dy);
        }
        // Samples are stored in time order; binary search avoids walking the
        // whole track for every pinned clip on every rendered frame.
        let index = self.samples.partition_point(|sample| sample.t <= elapsed);
        let a = self.samples[index.saturating_sub(1)];
        let b = self.samples[index.min(last)];
        let span = (b.t - a.t).max(1e-9);
        let u = ((elapsed - a.t) / span).clamp(0.0, 1.0) as f32;
        let u = self.ease.apply(u);
        (a.dx + (b.dx - a.dx) * u, a.dy + (b.dy - a.dy) * u)
    }
}

/// Attaches a clip to a point on another clip so it follows that point.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Pin {
    pub target: ClipId,
    /// Attachment point in the target frame, normalised (0..1).
    #[serde(default = "default_pin_point")]
    pub point_x: f32,
    #[serde(default = "default_pin_point")]
    pub point_y: f32,
    /// Where that point sat in the project frame when the pin was created, so
    /// the child follows the point's *movement* rather than snapping to it.
    #[serde(default)]
    pub origin_x: f32,
    #[serde(default)]
    pub origin_y: f32,
    /// Manual extra offset on top of the followed movement.
    #[serde(default)]
    pub offset_x: f32,
    #[serde(default)]
    pub offset_y: f32,
    #[serde(default = "default_true")]
    pub follow_motion: bool,
    #[serde(default = "default_true")]
    pub follow_transform: bool,
}

fn default_pin_point() -> f32 {
    0.5
}

/// Layer blend mode applied when compositing over lower tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum BlendMode {
    #[default]
    Normal,
    Add,
    Screen,
    Multiply,
    Overlay,
    Darken,
    Lighten,
}

impl BlendMode {
    pub const ALL: &'static [BlendMode] = &[
        BlendMode::Normal,
        BlendMode::Add,
        BlendMode::Screen,
        BlendMode::Multiply,
        BlendMode::Overlay,
        BlendMode::Darken,
        BlendMode::Lighten,
    ];

    pub fn label(self) -> &'static str {
        match self {
            BlendMode::Normal => "Normal",
            BlendMode::Add => "Add",
            BlendMode::Screen => "Screen",
            BlendMode::Multiply => "Multiply",
            BlendMode::Overlay => "Overlay",
            BlendMode::Darken => "Darken",
            BlendMode::Lighten => "Lighten",
        }
    }

    pub fn next(self) -> Self {
        let index = Self::ALL.iter().position(|mode| *mode == self).unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }
}

/// Interpolation curve used on the segment that starts at a keyframe.
///
/// Older project files stored this as a boolean (`true` = ease in/out,
/// `false` = linear), so the deserializer accepts both representations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EaseType {
    Linear,
    EaseIn,
    EaseOut,
    EaseInOut,
    Sine,
    Expo,
    Back,
    Elastic,
    Bounce,
    Hold,
}

impl Default for EaseType {
    fn default() -> Self {
        Self::Linear
    }
}

impl EaseType {
    pub const ALL: &'static [EaseType] = &[
        EaseType::Linear,
        EaseType::EaseIn,
        EaseType::EaseOut,
        EaseType::EaseInOut,
        EaseType::Sine,
        EaseType::Expo,
        EaseType::Back,
        EaseType::Elastic,
        EaseType::Bounce,
        EaseType::Hold,
    ];

    pub fn label(self) -> &'static str {
        match self {
            EaseType::Linear => "Linear",
            EaseType::EaseIn => "Ease In",
            EaseType::EaseOut => "Ease Out",
            EaseType::EaseInOut => "Ease In Out",
            EaseType::Sine => "Sine",
            EaseType::Expo => "Expo",
            EaseType::Back => "Back",
            EaseType::Elastic => "Elastic",
            EaseType::Bounce => "Bounce",
            EaseType::Hold => "Hold",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            EaseType::Linear => "linear",
            EaseType::EaseIn => "in",
            EaseType::EaseOut => "out",
            EaseType::EaseInOut => "in_out",
            EaseType::Sine => "sine",
            EaseType::Expo => "expo",
            EaseType::Back => "back",
            EaseType::Elastic => "elastic",
            EaseType::Bounce => "bounce",
            EaseType::Hold => "hold",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|ease| ease.key().eq_ignore_ascii_case(key))
    }

    pub fn next(self) -> Self {
        let index = Self::ALL.iter().position(|ease| *ease == self).unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }

    pub fn is_linear(self) -> bool {
        matches!(self, EaseType::Linear)
    }

    /// Map a normalised 0..=1 progress through the curve.
    pub fn apply(self, u: f32) -> f32 {
        let u = u.clamp(0.0, 1.0);
        match self {
            EaseType::Linear => u,
            EaseType::EaseIn => u * u * u,
            EaseType::EaseOut => {
                let v = 1.0 - u;
                1.0 - v * v * v
            }
            // Kept as smoothstep so `ease: true` files load identically.
            EaseType::EaseInOut => u * u * (3.0 - 2.0 * u),
            EaseType::Sine => 0.5 - 0.5 * (std::f32::consts::PI * u).cos(),
            EaseType::Expo => {
                if u <= 0.0 {
                    0.0
                } else if u >= 1.0 {
                    1.0
                } else if u < 0.5 {
                    0.5 * 2.0f32.powf(20.0 * u - 10.0)
                } else {
                    1.0 - 0.5 * 2.0f32.powf(-20.0 * u + 10.0)
                }
            }
            EaseType::Back => {
                const C1: f32 = 1.70158;
                const C3: f32 = C1 + 1.0;
                let v = u - 1.0;
                1.0 + C3 * v * v * v + C1 * v * v
            }
            EaseType::Elastic => {
                if u <= 0.0 {
                    0.0
                } else if u >= 1.0 {
                    1.0
                } else {
                    let c4 = std::f32::consts::TAU / 3.0;
                    2.0f32.powf(-10.0 * u) * ((u * 10.0 - 0.75) * c4).sin() + 1.0
                }
            }
            EaseType::Bounce => {
                let n1 = 7.5625f32;
                let d1 = 2.75f32;
                if u < 1.0 / d1 {
                    n1 * u * u
                } else if u < 2.0 / d1 {
                    let v = u - 1.5 / d1;
                    n1 * v * v + 0.75
                } else if u < 2.5 / d1 {
                    let v = u - 2.25 / d1;
                    n1 * v * v + 0.9375
                } else {
                    let v = u - 2.625 / d1;
                    n1 * v * v + 0.984375
                }
            }
            // Hold the previous key until the next one is reached.
            EaseType::Hold => {
                if u >= 1.0 {
                    1.0
                } else {
                    0.0
                }
            }
        }
    }
}

impl Serialize for EaseType {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.key())
    }
}

impl<'de> Deserialize<'de> for EaseType {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{self, Visitor};

        struct EaseVisitor;

        impl<'de> Visitor<'de> for EaseVisitor {
            type Value = EaseType;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("an easing name or a boolean")
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(if value {
                    EaseType::EaseInOut
                } else {
                    EaseType::Linear
                })
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(EaseType::from_key(value).unwrap_or_default())
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                self.visit_str(&value)
            }
        }

        deserializer.deserialize_any(EaseVisitor)
    }
}

/// A transform keyframe, stored relative to the clip start.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransformKey {
    pub t: f64,
    pub scale: f32,
    pub rotation: f32,
    pub offset_x: f32,
    pub offset_y: f32,
    pub opacity: f32,
    /// Horizontal shear in degrees.
    #[serde(default)]
    pub skew: f32,
    /// Non-uniform horizontal stretch relative to `scale`.
    #[serde(default = "default_morph")]
    pub morph_x: f32,
    /// Non-uniform vertical stretch relative to `scale`.
    #[serde(default = "default_morph")]
    pub morph_y: f32,
    /// Optional volume key (0.0..=4.0). Keys without one only drive the
    /// transform, so old project files keep their behaviour.
    #[serde(default)]
    pub gain: Option<f32>,
    #[serde(default)]
    pub ease: EaseType,
    /// True for keys generated from a synced master. Locally authored keys keep
    /// this false so relative sync can preserve them instead of overwriting.
    #[serde(default)]
    pub synced: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct TransformSample {
    pub scale: f32,
    pub rotation: f32,
    pub offset_x: f32,
    pub offset_y: f32,
    pub opacity: f32,
    pub skew: f32,
    pub morph_x: f32,
    pub morph_y: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrackKind {
    Video,
    Audio,
}

impl TrackKind {
    pub fn label(self) -> &'static str {
        match self {
            TrackKind::Video => "Video",
            TrackKind::Audio => "Audio",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FitMode {
    Contain,
    Cover,
    Stretch,
}

impl FitMode {
    pub fn label(self) -> &'static str {
        match self {
            FitMode::Contain => "Fit",
            FitMode::Cover => "Fill",
            FitMode::Stretch => "Stretch",
        }
    }

    pub fn next(self) -> Self {
        match self {
            FitMode::Contain => FitMode::Cover,
            FitMode::Cover => FitMode::Stretch,
            FitMode::Stretch => FitMode::Contain,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Clip {
    pub id: ClipId,
    pub path: PathBuf,
    pub name: String,
    pub kind: MediaKind,
    /// Position on the timeline, in seconds.
    pub start: f64,
    /// Length on the timeline, in seconds.
    pub duration: f64,
    /// Offset into the source media, in seconds.
    pub source_in: f64,
    /// Playback rate relative to the source (0.25 = quarter speed, 2 = double).
    #[serde(default = "default_speed")]
    pub speed: f32,
    pub opacity: f32,
    pub gain: f32,
    pub fit: FitMode,
    /// Repeat the source when the clip is longer than the source.
    #[serde(default)]
    pub repeat: bool,
    /// Uniform scale around the clip centre (1.0 = fitted size).
    #[serde(default = "default_scale")]
    pub scale: f32,
    /// Rotation in degrees around the clip centre.
    #[serde(default)]
    pub rotation: f32,
    /// Position offset as a fraction of the project frame.
    #[serde(default)]
    pub offset_x: f32,
    #[serde(default)]
    pub offset_y: f32,
    /// Horizontal shear in degrees.
    #[serde(default)]
    pub skew: f32,
    /// Non-uniform horizontal stretch relative to `scale`.
    #[serde(default = "default_morph")]
    pub morph_x: f32,
    /// Non-uniform vertical stretch relative to `scale`.
    #[serde(default = "default_morph")]
    pub morph_y: f32,
    /// Transform keyframes (relative to clip start).
    #[serde(default)]
    pub keys: Vec<TransformKey>,
    /// Easing used when adding new keyframes from the UI.
    #[serde(default)]
    pub key_ease: EaseType,
    /// Keyframes on this clip follow a master clip instead of being edited here.
    #[serde(default)]
    pub key_sync: Option<KeySync>,
    /// Times of master-derived keys the user explicitly removed, so relative
    /// sync does not bring them straight back.
    #[serde(default)]
    pub hidden_synced: Vec<f64>,
    /// Cached motion-tracking samples for this clip.
    #[serde(default)]
    pub motion: Option<MotionTrack>,
    /// Stick this clip to a point on another clip.
    #[serde(default)]
    pub pin: Option<Pin>,
    #[serde(default)]
    pub blend: BlendMode,
    #[serde(default)]
    pub brightness: f32,
    #[serde(default = "default_contrast")]
    pub contrast: f32,
    #[serde(default = "default_saturation")]
    pub saturation: f32,
    /// Remove this colour from the source (green screen etc.).
    #[serde(default)]
    pub chroma_key: bool,
    #[serde(default = "default_key_color")]
    pub key_color: [u8; 3],
    #[serde(default = "default_key_tolerance")]
    pub key_tolerance: f32,
    #[serde(default = "default_key_softness")]
    pub key_softness: f32,
    /// Length of the source, used to clamp trims (0 for stills).
    pub source_duration: f64,
    pub has_audio: bool,
    pub source_width: u32,
    pub source_height: u32,
    pub source_fps: f32,
}

impl Clip {
    pub fn from_asset(id: ClipId, asset: &MediaAsset, start: f64, duration: f64) -> Self {
        Self {
            id,
            path: asset.path.clone(),
            name: asset.name.clone(),
            kind: asset.kind,
            start,
            duration,
            source_in: 0.0,
            speed: 1.0,
            opacity: 1.0,
            gain: 1.0,
            fit: FitMode::Contain,
            repeat: false,
            scale: 1.0,
            rotation: 0.0,
            offset_x: 0.0,
            offset_y: 0.0,
            skew: 0.0,
            morph_x: 1.0,
            morph_y: 1.0,
            keys: Vec::new(),
            key_ease: EaseType::default(),
            key_sync: None,
            hidden_synced: Vec::new(),
            motion: None,
            pin: None,
            blend: BlendMode::Normal,
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            chroma_key: false,
            key_color: default_key_color(),
            key_tolerance: default_key_tolerance(),
            key_softness: default_key_softness(),
            source_duration: asset.duration,
            has_audio: asset.has_usable_audio(),
            source_width: asset.width,
            source_height: asset.height,
            source_fps: asset.fps,
        }
    }

    pub fn end(&self) -> f64 {
        self.start + self.duration
    }

    /// Adopt the file identity and probed facts of `media` without touching
    /// any edit property. Used when replacing or relinking a clip's source.
    fn adopt_source(&mut self, media: &MediaAsset) {
        self.path = media.path.clone();
        self.name = media.name.clone();
        self.kind = media.kind;
        self.source_duration = media.duration;
        self.has_audio = media.has_usable_audio();
        self.source_width = media.width;
        self.source_height = media.height;
        self.source_fps = media.fps;
    }

    pub fn contains(&self, t: f64) -> bool {
        t >= self.start - 1e-9 && t < self.end() - 1e-9
    }

    pub fn speed(&self) -> f32 {
        if self.speed.is_finite() {
            self.speed.clamp(0.25, 8.0)
        } else {
            1.0
        }
    }

    /// Longest duration this clip may have given its source in-point and speed.
    pub fn max_duration(&self) -> f64 {
        if self.repeat || self.kind == MediaKind::Image || self.source_duration <= 0.0 {
            3600.0
        } else {
            ((self.source_duration - self.source_in).max(0.0) / self.speed() as f64).max(0.05)
        }
    }

    /// Volume for a timeline offset, interpolating any gain keyframes.
    pub fn gain_at(&self, elapsed: f64) -> f32 {
        if self.keys.is_empty() {
            return self.gain;
        }
        if self.keys.windows(2).all(|pair| pair[0].t <= pair[1].t) {
            return gain_at_sorted(&self.keys, elapsed, self.gain);
        }
        let mut keys = self.keys.clone();
        keys.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
        gain_at_sorted(&keys, elapsed, self.gain)
    }

    /// Interpolated transform at `elapsed` seconds from the clip start.
    pub fn transform_at(&self, elapsed: f64) -> TransformSample {
        if self.keys.is_empty() {
            return TransformSample {
                scale: self.scale,
                rotation: self.rotation,
                offset_x: self.offset_x,
                offset_y: self.offset_y,
                opacity: self.opacity,
                skew: self.skew,
                morph_x: self.morph_x,
                morph_y: self.morph_y,
            };
        }
        // Keys are normally kept sorted. Avoid cloning/sorting on the render
        // hot path; only a drag in progress leaves the list unordered.
        if self.keys.windows(2).all(|pair| pair[0].t <= pair[1].t) {
            return transform_at_sorted(&self.keys, elapsed);
        }
        let mut keys = self.keys.clone();
        keys.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
        transform_at_sorted(&keys, elapsed)
    }

    /// Source time for a timeline offset, honouring speed and the repeat flag.
    /// Source time the clip starts playing from, wrapped into the loop for a
    /// repeating clip.
    pub fn loop_start(&self) -> f64 {
        if self.repeat && self.source_duration > 0.001 {
            self.source_in.rem_euclid(self.source_duration)
        } else {
            self.source_in
        }
    }

    pub fn source_time(&self, elapsed: f64) -> f64 {
        let source_elapsed = elapsed * self.speed() as f64;
        if self.repeat && self.source_duration > 0.001 {
            (self.loop_start() + source_elapsed).rem_euclid(self.source_duration)
        } else {
            self.source_in + source_elapsed
        }
    }

    pub fn is_still(&self) -> bool {
        self.kind == MediaKind::Image
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Track {
    pub id: TrackId,
    pub kind: TrackKind,
    pub name: String,
    pub muted: bool,
    pub hidden: bool,
    #[serde(default)]
    pub solo: bool,
    #[serde(default)]
    pub locked: bool,
    pub clips: Vec<Clip>,
}

impl Track {
    pub fn clip_at(&self, t: f64) -> Option<&Clip> {
        self.clips.iter().find(|c| c.contains(t))
    }

    pub fn end(&self) -> f64 {
        self.clips.iter().map(|c| c.end()).fold(0.0f64, f64::max)
    }
}

/// Normalised crop window inside the project frame. `x`/`y` are the top-left
/// corner and `w`/`h` the size, all expressed as fractions of the project
/// width/height. The default is the full frame.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct CropRect {
    #[serde(default)]
    pub x: f32,
    #[serde(default)]
    pub y: f32,
    #[serde(default = "default_crop_size")]
    pub w: f32,
    #[serde(default = "default_crop_size")]
    pub h: f32,
}

fn default_crop_size() -> f32 {
    1.0
}

impl Default for CropRect {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
        }
    }
}

impl CropRect {
    pub fn is_full(&self) -> bool {
        self.x.abs() < 1e-6
            && self.y.abs() < 1e-6
            && (self.w - 1.0).abs() < 1e-6
            && (self.h - 1.0).abs() < 1e-6
    }

    pub fn clamped(self) -> Self {
        let x = self.x.clamp(0.0, 0.999);
        let y = self.y.clamp(0.0, 0.999);
        let w = self.w.clamp(0.0, 1.0 - x).max(1.0 / 16384.0);
        let h = self.h.clamp(0.0, 1.0 - y).max(1.0 / 16384.0);
        Self { x, y, w, h }
    }
}

/// Blur algorithm used by the viewport region effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum BlurType {
    Box,
    #[default]
    Gaussian,
}

impl BlurType {
    pub const ALL: &'static [BlurType] = &[BlurType::Gaussian, BlurType::Box];

    pub fn label(self) -> &'static str {
        match self {
            BlurType::Box => "Box blur",
            BlurType::Gaussian => "Gaussian blur",
        }
    }
}

/// Shape of the mask drawn over the camera frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum BlurShape {
    #[default]
    Rectangle,
    Ellipse,
}

impl BlurShape {
    pub fn label(self) -> &'static str {
        match self {
            BlurShape::Rectangle => "Rectangle",
            BlurShape::Ellipse => "Ellipse",
        }
    }

    pub fn next(self) -> Self {
        match self {
            BlurShape::Rectangle => BlurShape::Ellipse,
            BlurShape::Ellipse => BlurShape::Rectangle,
        }
    }
}

/// A blur mask in normalised, full-project coordinates.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct BlurRegion {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    #[serde(default)]
    pub kind: BlurType,
    #[serde(default = "default_blur_kernel")]
    pub kernel: u32,
    #[serde(default)]
    pub shape: BlurShape,
}

fn default_blur_kernel() -> u32 {
    15
}

impl Default for BlurRegion {
    fn default() -> Self {
        Self {
            x: 0.25,
            y: 0.25,
            w: 0.5,
            h: 0.5,
            kind: BlurType::Gaussian,
            kernel: default_blur_kernel(),
            shape: BlurShape::Rectangle,
        }
    }
}

impl BlurRegion {
    pub const KERNEL_SIZES: &'static [u32] = &[3, 5, 9, 15, 25, 41, 61, 81, 99];

    pub fn clamped(self) -> Self {
        let x = if self.x.is_finite() {
            self.x.clamp(0.0, 0.999_999)
        } else {
            0.0
        };
        let y = if self.y.is_finite() {
            self.y.clamp(0.0, 0.999_999)
        } else {
            0.0
        };
        let w = if self.w.is_finite() {
            self.w.clamp(0.0, 1.0 - x)
        } else {
            0.0
        };
        let h = if self.h.is_finite() {
            self.h.clamp(0.0, 1.0 - y)
        } else {
            0.0
        };
        Self {
            x,
            y,
            w,
            h,
            kind: self.kind,
            kernel: self.kernel.clamp(3, 99) | 1,
            shape: self.shape,
        }
    }
}

/// A viewport blur keyframe, stored at an absolute project time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlurKey {
    pub t: f64,
    pub region: BlurRegion,
    #[serde(default)]
    pub ease: EaseType,
}

const PROJECT_MAGIC: &[u8; 8] = b"QDITPRJ\0";
const PROJECT_FORMAT_VERSION: u32 = 1;
const PROJECT_HEADER_LEN: usize = 32;
const PROJECT_FLAG_DEFLATED: u32 = 1;
const PROJECT_FLAG_THUMBNAIL: u32 = 2;

fn deflate_bytes(data: &[u8]) -> Result<Vec<u8>> {
    let mut encoder =
        flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    encoder
        .write_all(data)
        .context("could not compress project")?;
    encoder
        .finish()
        .context("could not finish project compression")
}

fn inflate_bytes(data: &[u8]) -> Result<Vec<u8>> {
    let mut decoder = flate2::read::DeflateDecoder::new(data);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .context("could not decompress project")?;
    Ok(out)
}

fn embedded_thumbnail_bytes(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < PROJECT_HEADER_LEN || !bytes.starts_with(PROJECT_MAGIC) {
        return None;
    }
    let flags = u32::from_le_bytes(bytes[12..16].try_into().ok()?);
    if flags & PROJECT_FLAG_THUMBNAIL == 0 {
        return None;
    }
    let json_len = u64::from_le_bytes(bytes[16..24].try_into().ok()?) as usize;
    let thumb_len = u64::from_le_bytes(bytes[24..32].try_into().ok()?) as usize;
    if thumb_len == 0 {
        return None;
    }
    let start = PROJECT_HEADER_LEN.checked_add(json_len)?;
    let end = start.checked_add(thumb_len)?;
    bytes.get(start..end).map(ToOwned::to_owned)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub sample_rate: u32,
    pub background: [u8; 3],
    /// Background opacity (0 = transparent, 255 = opaque).
    #[serde(default = "default_background_alpha")]
    pub background_alpha: u8,
    /// Skip decoding layers that are completely outside the camera frame.
    #[serde(default = "default_cull_offscreen")]
    pub cull_offscreen: bool,
    /// Output crop window inside the project frame.
    #[serde(default)]
    pub crop: CropRect,
    /// Optional post-composite blur mask over the camera frame.
    #[serde(default)]
    pub blur: Option<BlurRegion>,
    /// Absolute-time keyframes for the viewport blur mask.
    #[serde(default)]
    pub blur_keys: Vec<BlurKey>,
    #[serde(default)]
    pub blur_key_ease: EaseType,
    /// Display order: index 0 is the top-most track.
    pub tracks: Vec<Track>,
    next_id: u64,
    #[serde(default)]
    pub version: u32,
}

impl Default for Project {
    fn default() -> Self {
        Self::new("Untitled")
    }
}

impl Project {
    pub fn new(name: &str) -> Self {
        let mut project = Self {
            name: name.to_string(),
            width: 1920,
            height: 1080,
            fps: 30.0,
            sample_rate: 48000,
            background: [4, 7, 11],
            background_alpha: 0,
            cull_offscreen: true,
            crop: CropRect::default(),
            blur: None,
            blur_keys: Vec::new(),
            blur_key_ease: EaseType::default(),
            tracks: Vec::new(),
            next_id: 1,
            version: 1,
        };
        project.add_track(TrackKind::Video, "Video 1");
        project.add_track(TrackKind::Audio, "Audio 1");
        project
    }

    /// Crop window in project pixels: (x, y, width, height).
    pub fn crop_pixels(&self) -> (u32, u32, u32, u32) {
        let crop = self.crop.clamped();
        let width = self.width.max(2);
        let height = self.height.max(2);
        let x = ((crop.x * width as f32).round() as u32).min(width.saturating_sub(2));
        let y = ((crop.y * height as f32).round() as u32).min(height.saturating_sub(2));
        let w = ((crop.w * width as f32).round() as u32).clamp(2, width - x);
        let h = ((crop.h * height as f32).round() as u32).clamp(2, height - y);
        (x, y, w, h)
    }

    /// Cropped output size used by preview and export.
    pub fn output_size(&self) -> (u32, u32) {
        let (_, _, w, h) = self.crop_pixels();
        (w.max(2) & !1, h.max(2) & !1)
    }

    /// Set the crop window from pixel coordinates, clamped to the frame.
    pub fn set_crop_pixels(&mut self, x: u32, y: u32, w: u32, h: u32) {
        let width = self.width.max(2);
        let height = self.height.max(2);
        let x = x.min(width.saturating_sub(2));
        let y = y.min(height.saturating_sub(2));
        let w = w.clamp(2, width - x);
        let h = h.clamp(2, height - y);
        self.crop = CropRect {
            x: x as f32 / width as f32,
            y: y as f32 / height as f32,
            w: w as f32 / width as f32,
            h: h as f32 / height as f32,
        }
        .clamped();
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Next free default name for a track of `kind` ("Video 3", "Audio 2", ...).
    pub fn default_track_name(&self, kind: TrackKind) -> String {
        let mut index = 1;
        loop {
            let name = format!("{} {}", kind.label(), index);
            if !self.tracks.iter().any(|track| track.name == name) {
                return name;
            }
            index += 1;
        }
    }

    pub fn add_track(&mut self, kind: TrackKind, name: &str) -> TrackId {
        let id = self.alloc_id();
        let track = Track {
            id,
            kind,
            name: name.to_string(),
            muted: false,
            hidden: false,
            solo: false,
            locked: false,
            clips: Vec::new(),
        };
        match kind {
            TrackKind::Video => {
                // Video tracks stay above audio tracks.
                let insert_at = self
                    .tracks
                    .iter()
                    .position(|t| t.kind == TrackKind::Audio)
                    .unwrap_or(self.tracks.len());
                self.tracks.insert(insert_at, track);
            }
            TrackKind::Audio => self.tracks.push(track),
        }
        id
    }

    pub fn remove_track(&mut self, track_id: TrackId) {
        if self.tracks.len() > 1 {
            self.tracks.retain(|t| t.id != track_id);
        }
    }

    pub fn track_index(&self, track_id: TrackId) -> Option<usize> {
        self.tracks.iter().position(|t| t.id == track_id)
    }

    pub fn duration(&self) -> f64 {
        self.tracks.iter().map(|t| t.end()).fold(0.0f64, f64::max)
    }

    pub fn clip(&self, clip_id: ClipId) -> Option<(&Track, &Clip)> {
        self.tracks.iter().find_map(|track| {
            track
                .clips
                .iter()
                .find(|c| c.id == clip_id)
                .map(|c| (track, c))
        })
    }

    /// Add an asset to the most appropriate track, returning the new clip id.
    ///
    /// Prefers the lowest existing track of the right kind with room at the
    /// requested time; when every track is busy a new one is created.
    pub fn add_asset(&mut self, asset: &MediaAsset, at_playhead: Option<f64>) -> ClipId {
        let kind = if asset.kind == MediaKind::Audio {
            TrackKind::Audio
        } else {
            TrackKind::Video
        };
        let duration = asset.timeline_duration();
        let start = at_playhead
            .map(|t| t.max(0.0))
            .unwrap_or_else(|| self.duration());

        let mut candidates: Vec<usize> = self
            .tracks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.kind == kind)
            .map(|(index, _)| index)
            .collect();
        candidates.reverse();
        let track_index = candidates
            .into_iter()
            .find(|index| self.track_has_room(*index, start, start + duration, None))
            .unwrap_or_else(|| {
                let name = self.default_track_name(kind);
                let id = self.add_track(kind, &name);
                self.track_index(id).unwrap_or(0)
            });

        let id = self.alloc_id();
        let clip = Clip::from_asset(id, asset, start, duration);
        self.tracks[track_index].clips.push(clip);
        self.sort_track(track_index);
        id
    }

    /// True when `track_index` has no clip overlapping `[start, end)`.
    fn track_has_room(
        &self,
        track_index: usize,
        start: f64,
        end: f64,
        ignore: Option<ClipId>,
    ) -> bool {
        let Some(track) = self.tracks.get(track_index) else {
            return false;
        };
        !track.clips.iter().any(|clip| {
            Some(clip.id) != ignore && clip.start < end - 1e-6 && clip.end() > start + 1e-6
        })
    }

    /// Fit a clip onto a track, moving any clips it would overlap onto other
    /// tracks (or new tracks) so nothing is ever silently buried.
    pub fn place_clip(&mut self, clip_id: ClipId, target_track: TrackId, new_start: f64) -> bool {
        let Some((source_index, clip_index)) =
            self.tracks.iter().enumerate().find_map(|(ti, t)| {
                t.clips
                    .iter()
                    .position(|c| c.id == clip_id)
                    .map(|ci| (ti, ci))
            })
        else {
            return false;
        };
        let Some(target_index) = self.track_index(target_track) else {
            return false;
        };
        if self.tracks[target_index].kind != self.tracks[source_index].kind
            || self.tracks[source_index].locked
            || self.tracks[target_index].locked
        {
            return false;
        }

        let mut clip = self.tracks[source_index].clips.remove(clip_index);
        clip.start = new_start.max(0.0);
        let end = clip.end();

        // Only a clip moving to a different track displaces the clips it lands
        // on (swapping tracks when possible). Moving within the same track is
        // free to overlap, as it was before.
        if source_index != target_index {
            let conflicts: Vec<ClipId> = self.tracks[target_index]
                .clips
                .iter()
                .filter(|other| other.start < end - 1e-6 && other.end() > clip.start + 1e-6)
                .map(|other| other.id)
                .collect();
            for conflict in conflicts {
                let (conflict_start, conflict_end) = self.clip_span(conflict);
                // Move the overlapping clip to the track we came from when
                // there is room (a true swap), otherwise to any free track,
                // then to a newly created one.
                if self.track_has_room(source_index, conflict_start, conflict_end, Some(clip_id)) {
                    let source_track = self.tracks[source_index].id;
                    self.move_clip_to(conflict, source_track);
                } else {
                    self.relocate_overlap(conflict);
                }
            }
        }

        // The target may have changed identity if a new track was inserted.
        let Some(target_index) = self.track_index(target_track) else {
            return false;
        };
        self.tracks[target_index].clips.push(clip);
        self.sort_track(target_index);
        true
    }

    /// Push clips that overlap `keep` on `track_id` onto other tracks.
    fn resolve_track_overlaps(&mut self, track_id: TrackId, keep: ClipId) {
        let (start, end) = self.clip_span(keep);
        let Some(index) = self.track_index(track_id) else {
            return;
        };
        let conflicts: Vec<ClipId> = self.tracks[index]
            .clips
            .iter()
            .filter(|clip| clip.id != keep && clip.start < end - 1e-6 && clip.end() > start + 1e-6)
            .map(|clip| clip.id)
            .collect();
        for conflict in conflicts {
            self.relocate_overlap(conflict);
        }
    }

    fn clip_span(&self, clip_id: ClipId) -> (f64, f64) {
        self.clip(clip_id)
            .map(|(_, clip)| (clip.start, clip.end()))
            .unwrap_or((0.0, 0.0))
    }

    fn move_clip_to(&mut self, clip_id: ClipId, target_track: TrackId) -> bool {
        let Some((source_index, clip_index)) =
            self.tracks.iter().enumerate().find_map(|(ti, t)| {
                t.clips
                    .iter()
                    .position(|c| c.id == clip_id)
                    .map(|ci| (ti, ci))
            })
        else {
            return false;
        };
        let Some(target_index) = self.track_index(target_track) else {
            return false;
        };
        if source_index == target_index
            || self.tracks[source_index].kind != self.tracks[target_index].kind
        {
            return false;
        }
        let clip = self.tracks[source_index].clips.remove(clip_index);
        self.tracks[target_index].clips.push(clip);
        self.sort_track(target_index);
        true
    }

    /// Move `clip_id` to a free track of the same kind (creating one if needed).
    fn relocate_overlap(&mut self, clip_id: ClipId) {
        let Some((start, end)) = self.clip(clip_id).map(|(_, clip)| (clip.start, clip.end()))
        else {
            return;
        };
        let Some(source_index) = self
            .tracks
            .iter()
            .position(|t| t.clips.iter().any(|clip| clip.id == clip_id))
        else {
            return;
        };
        let kind = self.tracks[source_index].kind;
        let free = self
            .tracks
            .iter()
            .enumerate()
            .filter(|(index, track)| *index != source_index && track.kind == kind)
            .find(|(index, _)| self.track_has_room(*index, start, end, Some(clip_id)))
            .map(|(index, _)| index);
        match free {
            Some(index) => {
                let target = self.tracks[index].id;
                self.move_clip_to(clip_id, target);
            }
            None => {
                let name = self.default_track_name(kind);
                let id = self.add_track(kind, &name);
                self.move_clip_to(clip_id, id);
            }
        }
    }

    /// Place an asset on a specific track at a specific time.
    pub fn add_asset_on_track(
        &mut self,
        track_id: TrackId,
        asset: &MediaAsset,
        start: f64,
    ) -> Option<ClipId> {
        let index = self.track_index(track_id)?;
        let track_kind = self.tracks[index].kind;
        let wants_audio = asset.kind == MediaKind::Audio;
        if (track_kind == TrackKind::Audio) != wants_audio {
            return None;
        }
        let id = self.alloc_id();
        let clip = Clip::from_asset(id, asset, start.max(0.0), asset.timeline_duration());
        self.tracks[index].clips.push(clip);
        self.sort_track(index);
        // A new asset dropped onto an occupied spot pushes the overlapping
        // clip(s) onto free tracks (creating them when necessary).
        self.resolve_track_overlaps(track_id, id);
        Some(id)
    }

    fn sort_track(&mut self, index: usize) {
        if let Some(track) = self.tracks.get_mut(index) {
            track.clips.sort_by(|a, b| {
                a.start
                    .partial_cmp(&b.start)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
    }

    /// Split a clip at an absolute timeline position. Returns the new right clip.
    pub fn split_clip(&mut self, clip_id: ClipId, at: f64) -> Option<ClipId> {
        let track_index = self.tracks.iter().position(|t| {
            !t.locked
                && t.clips
                    .iter()
                    .any(|c| c.id == clip_id && at > c.start + 0.001 && at < c.end() - 0.001)
        })?;
        let new_id = {
            let id = self.next_id;
            self.next_id += 1;
            id
        };
        let track = &mut self.tracks[track_index];
        let index = track.clips.iter().position(|c| c.id == clip_id)?;
        let mut right = track.clips[index].clone();
        let left_duration = at - right.start;
        right.id = new_id;
        right.start = at;
        right.source_in += left_duration * right.speed() as f64;
        right.duration -= left_duration;
        track.clips[index].duration = left_duration;
        track.clips.insert(index + 1, right);
        Some(new_id)
    }

    /// Split every clip that crosses the playhead, returning new clip ids.
    pub fn split_at(&mut self, at: f64) -> Vec<ClipId> {
        let crossing: Vec<ClipId> = self
            .tracks
            .iter()
            .flat_map(|t| t.clips.iter())
            .filter(|c| at > c.start + 0.001 && at < c.end() - 0.001)
            .map(|c| c.id)
            .collect();
        crossing
            .into_iter()
            .filter_map(|id| self.split_clip(id, at))
            .collect()
    }

    pub fn delete_clip(&mut self, clip_id: ClipId) -> bool {
        for track in &mut self.tracks {
            if track.locked {
                continue;
            }
            let before = track.clips.len();
            track.clips.retain(|c| c.id != clip_id);
            if track.clips.len() != before {
                return true;
            }
        }
        false
    }

    /// Move a clip to another track and/or position, clamping to sane values.
    pub fn find_track_for_clip(&self, clip_id: ClipId) -> Option<TrackId> {
        self.tracks
            .iter()
            .find(|t| t.clips.iter().any(|c| c.id == clip_id))
            .map(|t| t.id)
    }

    /// Change a clip's trim. `edge` is -1 for the left handle, +1 for the right.
    /// Bring clips that point at `media` back in line with what the file really
    /// is.
    ///
    /// Animated images (GIF, animated WebP) used to be imported as stills, so
    /// projects saved before that changed keep a frozen first frame. Whenever an
    /// asset is (re)probed its clips are corrected here, which is what makes an
    /// existing GIF animate and loop like the video it is.
    pub fn refresh_clip_media(&mut self, media: &MediaAsset) -> bool {
        let mut changed = false;
        for clip in self
            .tracks
            .iter_mut()
            .flat_map(|track| track.clips.iter_mut())
        {
            if clip.path != media.path || clip.kind == media.kind {
                continue;
            }
            // Only the still -> video correction is automatic; moving a clip
            // between audio and video tracks stays the user's decision.
            if clip.kind != MediaKind::Image || media.kind != MediaKind::Video {
                continue;
            }
            clip.kind = MediaKind::Video;
            if media.duration > 0.01 {
                clip.source_duration = media.duration;
            }
            if media.width > 0 {
                clip.source_width = media.width;
            }
            if media.height > 0 {
                clip.source_height = media.height;
            }
            if media.fps > 1.0 {
                clip.source_fps = media.fps;
            }
            changed = true;
        }
        changed
    }

    /// Point one clip at a different source file, keeping every property it
    /// already carries: trim, speed, transform and volume keyframes, easing,
    /// effects, chroma key, motion data, pin and the rest of the timeline
    /// layout. Only the file identity and the probed source facts change.
    ///
    /// Video and stills can be swapped for each other (a still on a video track
    /// is normal), but an audio clip only accepts audio and a visual clip only
    /// accepts visual media, so a clip cannot end up on a lane that cannot show
    /// it. Returns false when the clip is missing, locked or incompatible.
    pub fn replace_clip_media(&mut self, clip_id: ClipId, media: &MediaAsset) -> bool {
        for track in &mut self.tracks {
            if track.locked {
                continue;
            }
            let Some(clip) = track.clips.iter_mut().find(|clip| clip.id == clip_id) else {
                continue;
            };
            if !clip.kind.accepts_replacement(media.kind) {
                return false;
            }
            clip.adopt_source(media);
            return true;
        }
        false
    }

    pub fn trim_clip(&mut self, clip_id: ClipId, new_start: f64, new_end: f64) {
        let Some(track) = self
            .tracks
            .iter_mut()
            .find(|t| t.clips.iter().any(|c| c.id == clip_id))
        else {
            return;
        };
        if track.locked {
            return;
        }
        let Some(clip) = track.clips.iter_mut().find(|c| c.id == clip_id) else {
            return;
        };
        let min_duration = 0.05;
        let old_start = clip.start;
        let old_end = clip.end();
        let start = new_start.max(0.0).min(old_end - min_duration);
        let mut end = new_end.max(start + min_duration);

        if clip.is_still() {
            clip.duration = end - start;
            clip.start = start;
            return;
        }

        // Left trim also moves the source in-point (scaled by the playback rate).
        if (start - old_start).abs() > 1e-9 {
            let speed = clip.speed() as f64;
            let delta = start - old_start;
            if clip.repeat && clip.source_duration > 0.001 {
                // A looping clip has endless material: walk the in-point around
                // the loop instead of pinning it at the start of the source, so
                // the clip can be extended in both directions like any other.
                let loop_len = clip.source_duration;
                clip.source_in = (clip.source_in + delta * speed).rem_euclid(loop_len);
                clip.start = start;
            } else {
                let new_source_in = (clip.source_in + delta * speed).max(0.0);
                let actual_delta = (new_source_in - clip.source_in) / speed;
                clip.source_in = new_source_in;
                clip.start = old_start + actual_delta;
            }
            end = end.max(clip.start + min_duration);
        }
        // Right trim cannot exceed available source material.
        let max_end = clip.start + clip.max_duration();
        end = end.min(max_end.max(clip.start + min_duration));
        clip.duration = (end - clip.start).max(min_duration);
    }

    pub fn set_opacity(&mut self, clip_id: ClipId, opacity: f32) {
        if let Some(clip) = self.clip_mut(clip_id) {
            clip.opacity = opacity.clamp(0.0, 1.0);
        }
    }

    pub fn set_gain(&mut self, clip_id: ClipId, gain: f32) {
        if let Some(clip) = self.clip_mut(clip_id) {
            clip.gain = gain.clamp(0.0, 4.0);
        }
    }

    /// Edit the volume at a timeline offset: writes a gain key once the clip
    /// already has keyframes, otherwise updates the clip-wide gain.
    pub fn set_gain_at(&mut self, clip_id: ClipId, elapsed: f64, gain: f32) {
        let Some(clip) = self.clip_mut(clip_id) else {
            return;
        };
        let value = gain.clamp(0.0, 4.0);
        if clip.keys.is_empty() {
            clip.gain = value;
            return;
        }
        clip.hidden_synced.retain(|t| (*t - elapsed).abs() >= 0.02);
        let sample = clip.transform_at(elapsed);
        let ease = clip.key_ease;
        if let Some(existing) = clip
            .keys
            .iter_mut()
            .find(|key| (key.t - elapsed).abs() < 0.02)
        {
            existing.gain = Some(value);
            existing.ease = ease;
            existing.synced = false;
        } else {
            clip.keys.push(TransformKey {
                t: elapsed,
                scale: sample.scale,
                rotation: sample.rotation,
                offset_x: sample.offset_x,
                offset_y: sample.offset_y,
                opacity: sample.opacity,
                skew: sample.skew,
                morph_x: sample.morph_x,
                morph_y: sample.morph_y,
                gain: Some(value),
                ease,
                synced: false,
            });
            clip.keys
                .sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
        }
        self.sync_key_children(clip_id);
    }

    pub fn toggle_gain_key(&mut self, clip_id: ClipId, elapsed: f64) -> bool {
        let Some(clip) = self.clip_mut(clip_id) else {
            return false;
        };
        clip.hidden_synced.retain(|t| (*t - elapsed).abs() >= 0.02);
        if let Some(existing) = clip
            .keys
            .iter_mut()
            .find(|key| (key.t - elapsed).abs() < 0.02 && key.gain.is_some())
        {
            existing.gain = None;
            existing.synced = false;
            self.sync_key_children(clip_id);
            return false;
        }
        let sample = clip.transform_at(elapsed);
        let value = clip.gain_at(elapsed);
        let ease = clip.key_ease;
        if let Some(existing) = clip
            .keys
            .iter_mut()
            .find(|key| (key.t - elapsed).abs() < 0.02)
        {
            existing.gain = Some(value);
            existing.ease = ease;
            existing.synced = false;
        } else {
            clip.keys.push(TransformKey {
                t: elapsed,
                scale: sample.scale,
                rotation: sample.rotation,
                offset_x: sample.offset_x,
                offset_y: sample.offset_y,
                opacity: sample.opacity,
                skew: sample.skew,
                morph_x: sample.morph_x,
                morph_y: sample.morph_y,
                gain: Some(value),
                ease,
                synced: false,
            });
            clip.keys
                .sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
        }
        self.sync_key_children(clip_id);
        true
    }

    pub fn has_gain_key(&self, clip_id: ClipId, elapsed: f64) -> bool {
        self.clip(clip_id)
            .map(|(_, clip)| {
                clip.keys
                    .iter()
                    .any(|key| key.gain.is_some() && (key.t - elapsed).abs() < 0.02)
            })
            .unwrap_or(false)
    }

    /// Change playback speed while keeping the same slice of source media.
    pub fn set_speed(&mut self, clip_id: ClipId, speed: f32, min_duration: f64) -> bool {
        let Some(clip) = self.clip_mut(clip_id) else {
            return false;
        };
        if clip.is_still() || clip.source_duration <= 0.001 {
            return false;
        }
        let speed = speed.clamp(0.25, 8.0);
        if (speed - clip.speed()).abs() < 1e-4 {
            return false;
        }
        let source_span = clip.duration * clip.speed() as f64;
        clip.speed = speed;
        clip.duration = (source_span / speed as f64).max(min_duration);
        true
    }

    pub fn cycle_fit(&mut self, clip_id: ClipId) {
        if let Some(clip) = self.clip_mut(clip_id) {
            clip.fit = clip.fit.next();
        }
    }

    fn clip_mut(&mut self, clip_id: ClipId) -> Option<&mut Clip> {
        self.tracks
            .iter_mut()
            .flat_map(|t| t.clips.iter_mut())
            .find(|c| c.id == clip_id)
    }

    // ------------------------------------------------- keyframe sync

    /// Copy the master's keys onto every clip that is synced to it.
    pub fn sync_key_children(&mut self, master: ClipId) {
        self.sync_key_children_depth(master, 0);
    }

    fn sync_key_children_depth(&mut self, master: ClipId, depth: usize) {
        if depth > 32 {
            return;
        }
        // Clone only what propagation needs: cloning the whole clip would also
        // copy its (potentially large) motion-track samples on every drag move.
        let Some((master_start, master_keys)) = self
            .clip(master)
            .map(|(_, clip)| (clip.start, clip.keys.clone()))
        else {
            return;
        };
        let children: Vec<(ClipId, KeySync, f64, f64)> = self
            .tracks
            .iter()
            .flat_map(|track| track.clips.iter())
            .filter_map(|clip| {
                clip.key_sync
                    .filter(|sync| sync.master == master && clip.id != master)
                    .map(|sync| (clip.id, sync, clip.start, clip.duration))
            })
            .collect();
        for (child_id, sync, child_start, child_duration) in children {
            // Keys the user authored directly on the child. Relative sync must
            // merge with these rather than replacing the whole list.
            let (local_keys, hidden) = if sync.mode == KeySyncMode::Relative {
                self.clip(child_id)
                    .map(|(_, clip)| {
                        (
                            clip.keys
                                .iter()
                                .filter(|key| !key.synced)
                                .cloned()
                                .collect::<Vec<_>>(),
                            clip.hidden_synced.clone(),
                        )
                    })
                    .unwrap_or_default()
            } else {
                (Vec::new(), Vec::new())
            };
            let mut keys = master_keys.clone();
            match sync.mode {
                KeySyncMode::Relative => {
                    // Relative sync adds the master's *movement* on top of the
                    // child's maintained key, so attaching it does not shift
                    // the asset away from the transform it already had.
                    for key in &mut keys {
                        key.scale += sync.bias.scale;
                        key.rotation += sync.bias.rotation;
                        key.offset_x += sync.bias.offset_x;
                        key.offset_y += sync.bias.offset_y;
                        key.opacity += sync.bias.opacity;
                        key.skew += sync.bias.skew;
                        key.morph_x += sync.bias.morph_x;
                        key.morph_y += sync.bias.morph_y;
                        if let Some(gain) = &mut key.gain {
                            *gain += sync.bias.gain;
                        }
                        key.synced = true;
                    }
                    keys.retain(|key| !hidden.iter().any(|hidden| (key.t - hidden).abs() < 0.02));
                    for mut local in local_keys {
                        local.synced = false;
                        if let Some(existing) =
                            keys.iter_mut().find(|key| (key.t - local.t).abs() < 0.02)
                        {
                            *existing = local;
                        } else {
                            keys.push(local);
                        }
                    }
                }
                KeySyncMode::Absolute => {
                    let offset = master_start - child_start;
                    for key in &mut keys {
                        key.t += offset;
                        key.synced = true;
                    }
                }
            }
            keys.retain(|key| key.t >= -1e-6 && key.t <= child_duration + 1e-6);
            for key in &mut keys {
                key.t = key.t.max(0.0);
            }
            keys.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
            if let Some(child) = self.clip_mut(child_id) {
                child.keys = keys;
            }
            // A child can itself be a master; keep its branch in sync too.
            if child_id != master && self.is_key_master(child_id) {
                self.sync_key_children_depth(child_id, depth + 1);
            }
        }
    }

    /// Re-copy every master's keys onto its children. Safe to call after any
    /// edit; the operation is tiny compared with a frame render.
    pub fn sync_all_key_children(&mut self) {
        // One pass collects the masters (child links point at them) instead of
        // scanning every clip for every candidate master.
        let mut masters: Vec<ClipId> = Vec::new();
        let mut seen: HashSet<ClipId> = HashSet::new();
        for clip in self.tracks.iter().flat_map(|track| track.clips.iter()) {
            if let Some(sync) = clip.key_sync
                && sync.master != clip.id
                && seen.insert(sync.master)
            {
                masters.push(sync.master);
            }
        }
        for master in masters {
            self.sync_key_children(master);
        }
    }

    /// Link `child` to `master`, rejecting self links and cycles.
    /// Link `child` to `master`.
    ///
    /// In relative mode the child's current transform at `reference_time` is
    /// captured as a constant bias, so attaching the master's animation never
    /// shifts the asset away from where it already is.
    pub fn set_key_sync_at(
        &mut self,
        child: ClipId,
        master: ClipId,
        mode: KeySyncMode,
        reference_time: f64,
    ) -> bool {
        if child == master {
            return false;
        }
        // Walk the prospective master chain so a loop can never be created.
        let mut cursor = Some(master);
        let mut steps = 0;
        while let Some(id) = cursor {
            if id == child {
                return false;
            }
            cursor = self
                .clip(id)
                .and_then(|(_, clip)| clip.key_sync.map(|s| s.master));
            steps += 1;
            if steps > 128 {
                return false;
            }
        }
        let existing_sync = self.clip(child).and_then(|(_, clip)| clip.key_sync);
        let (anchor_t, anchor) = if let Some(sync) = existing_sync {
            if sync.anchor.scale.abs() < 1e-6
                && sync.anchor.opacity.abs() < 1e-6
                && sync.anchor.offset_x.abs() < 1e-6
                && sync.anchor.offset_y.abs() < 1e-6
                && sync.anchor.skew.abs() < 1e-6
                && sync.anchor.morph_x.abs() < 1e-6
                && sync.anchor.morph_y.abs() < 1e-6
            {
                self.key_sync_anchor_for_clip(child, reference_time)
                    .unwrap_or((sync.anchor_t, sync.anchor))
            } else {
                (sync.anchor_t, sync.anchor)
            }
        } else {
            self.key_sync_anchor_for_clip(child, reference_time)
                .unwrap_or((0.0, KeySyncBias::default()))
        };
        let bias = if mode == KeySyncMode::Relative {
            self.key_sync_bias_from_anchor(master, anchor, anchor_t)
        } else {
            KeySyncBias::default()
        };
        let Some(clip) = self.clip_mut(child) else {
            return false;
        };
        if existing_sync.is_none() {
            clip.hidden_synced.clear();
        }
        clip.key_sync = Some(KeySync {
            master,
            mode,
            bias,
            anchor_t,
            anchor,
        });
        self.sync_key_children(master);
        true
    }

    /// The child transform kept as the relative origin: its first own key, or
    /// the current transform at `reference_time` when it has none.
    fn key_sync_anchor_for_clip(
        &self,
        child: ClipId,
        reference_time: f64,
    ) -> Option<(f64, KeySyncBias)> {
        let (_, clip) = self.clip(child)?;
        if let Some(key) = clip
            .keys
            .iter()
            .filter(|key| !key.synced)
            .min_by(|a, b| a.t.total_cmp(&b.t))
        {
            return Some((
                key.t,
                KeySyncBias {
                    scale: key.scale,
                    rotation: key.rotation,
                    offset_x: key.offset_x,
                    offset_y: key.offset_y,
                    opacity: key.opacity,
                    gain: clip.gain_at(key.t),
                    skew: key.skew,
                    morph_x: key.morph_x,
                    morph_y: key.morph_y,
                },
            ));
        }
        let at = (reference_time - clip.start)
            .max(0.0)
            .min(clip.duration.max(0.0));
        let sample = clip.transform_at(at);
        Some((
            at,
            KeySyncBias {
                scale: sample.scale,
                rotation: sample.rotation,
                offset_x: sample.offset_x,
                offset_y: sample.offset_y,
                opacity: sample.opacity,
                gain: clip.gain_at(at),
                skew: sample.skew,
                morph_x: sample.morph_x,
                morph_y: sample.morph_y,
            },
        ))
    }

    fn key_sync_bias_from_anchor(
        &self,
        master: ClipId,
        anchor: KeySyncBias,
        anchor_t: f64,
    ) -> KeySyncBias {
        let Some((_, master_clip)) = self.clip(master) else {
            return KeySyncBias::default();
        };
        let master_sample = master_clip.transform_at(anchor_t);
        KeySyncBias {
            scale: anchor.scale - master_sample.scale,
            rotation: anchor.rotation - master_sample.rotation,
            offset_x: anchor.offset_x - master_sample.offset_x,
            offset_y: anchor.offset_y - master_sample.offset_y,
            opacity: anchor.opacity - master_sample.opacity,
            gain: anchor.gain - master_clip.gain_at(anchor_t),
            skew: anchor.skew - master_sample.skew,
            morph_x: anchor.morph_x - master_sample.morph_x,
            morph_y: anchor.morph_y - master_sample.morph_y,
        }
    }

    pub fn clear_key_sync(&mut self, clip_id: ClipId) -> bool {
        let Some(clip) = self.clip_mut(clip_id) else {
            return false;
        };
        let changed = clip.key_sync.take().is_some();
        if changed {
            // Keep the currently visible keys and make them locally owned so a
            // later re-link starts from the asset's actual animation.
            for key in &mut clip.keys {
                key.synced = false;
            }
            clip.hidden_synced.clear();
        }
        changed
    }

    /// Change the mode for every direct child of `master`.
    ///
    /// Switching to relative recaptures each child's bias at `reference_time`,
    /// so changing modes never snaps the assets to a new position.
    pub fn set_key_sync_mode_at(&mut self, master: ClipId, mode: KeySyncMode, reference_time: f64) {
        let children = self.child_clips_of(master);
        for child in children {
            let Some(sync) = self.clip(child).and_then(|(_, clip)| clip.key_sync) else {
                continue;
            };
            let (anchor_t, anchor) = if sync.anchor.scale.abs() < 1e-6
                && sync.anchor.opacity.abs() < 1e-6
                && sync.anchor.offset_x.abs() < 1e-6
                && sync.anchor.offset_y.abs() < 1e-6
                && sync.anchor.skew.abs() < 1e-6
                && sync.anchor.morph_x.abs() < 1e-6
                && sync.anchor.morph_y.abs() < 1e-6
            {
                self.key_sync_anchor_for_clip(child, reference_time)
                    .unwrap_or((sync.anchor_t, sync.anchor))
            } else {
                (sync.anchor_t, sync.anchor)
            };
            let bias = if mode == KeySyncMode::Relative {
                self.key_sync_bias_from_anchor(master, anchor, anchor_t)
            } else {
                KeySyncBias::default()
            };
            if let Some(clip) = self.clip_mut(child)
                && let Some(sync) = &mut clip.key_sync
            {
                sync.mode = mode;
                sync.bias = bias;
                sync.anchor_t = anchor_t;
                sync.anchor = anchor;
            }
        }
        self.sync_key_children(master);
    }

    pub fn child_clips_of(&self, master: ClipId) -> Vec<ClipId> {
        self.tracks
            .iter()
            .flat_map(|track| track.clips.iter())
            .filter(|clip| {
                clip.key_sync
                    .map(|sync| sync.master == master)
                    .unwrap_or(false)
            })
            .map(|clip| clip.id)
            .collect()
    }

    pub fn is_key_master(&self, clip_id: ClipId) -> bool {
        self.tracks
            .iter()
            .flat_map(|track| track.clips.iter())
            .any(|clip| {
                clip.key_sync
                    .map(|sync| sync.master == clip_id)
                    .unwrap_or(false)
            })
    }

    /// Replace a clip's keys without re-sorting. Used while dragging so key
    /// indices stay stable; callers sort once the drag finishes.
    pub fn set_keys_raw(&mut self, clip_id: ClipId, keys: Vec<TransformKey>, sort: bool) {
        let Some(clip) = self.clip_mut(clip_id) else {
            return;
        };
        clip.keys = keys;
        if sort {
            clip.keys
                .sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
        }
        self.sync_key_children(clip_id);
    }

    // ------------------------------------------------- motion + pins

    pub fn set_motion_track(&mut self, clip_id: ClipId, motion: Option<MotionTrack>) -> bool {
        let Some(clip) = self.clip_mut(clip_id) else {
            return false;
        };
        clip.motion = motion;
        true
    }

    pub fn motion_track(&self, clip_id: ClipId) -> Option<&MotionTrack> {
        self.clip(clip_id)
            .and_then(|(_, clip)| clip.motion.as_ref())
    }

    /// Change the easing used by a clip's tracked motion. The track itself is
    /// untouched, so switching curves is immediate and undoable.
    pub fn set_motion_ease(&mut self, clip_id: ClipId, ease: EaseType) -> bool {
        let Some(clip) = self.clip_mut(clip_id) else {
            return false;
        };
        let Some(motion) = &mut clip.motion else {
            return false;
        };
        if motion.ease == ease {
            return false;
        }
        motion.ease = ease;
        true
    }

    /// Place `point` (normalised in the target's fitted frame) into the project
    /// frame, following the target's transform and tracked motion.
    pub fn pin_point_at(
        &self,
        target: &Clip,
        point: (f32, f32),
        t: f64,
        depth: usize,
    ) -> (f32, f32) {
        self.pin_point_following(target, point, t, true, true, depth)
    }

    /// How much a normalised source displacement grows on screen after the
    /// clip's fit mode is applied. Tracking samples are source-relative, while
    /// pins and overlays live in project space.
    fn motion_display_scale(&self, clip: &Clip) -> (f32, f32) {
        let dw = self.width.max(1) as f32;
        let dh = self.height.max(1) as f32;
        let sw = clip.source_width.max(1) as f32;
        let sh = clip.source_height.max(1) as f32;
        let (w, h) = match clip.fit {
            FitMode::Stretch => (dw, dh),
            FitMode::Contain => {
                let scale = (dw / sw).min(dh / sh);
                (sw * scale, sh * scale)
            }
            FitMode::Cover => {
                let scale = (dw / sw).max(dh / sh);
                (sw * scale, sh * scale)
            }
        };
        (w / dw, h / dh)
    }

    /// Where `point` lands in the project frame, optionally following the
    /// target's transform and/or its tracked motion.
    fn pin_point_following(
        &self,
        target: &Clip,
        point: (f32, f32),
        t: f64,
        follow_transform: bool,
        follow_motion: bool,
        depth: usize,
    ) -> (f32, f32) {
        let sample = if follow_transform {
            self.transform_for_depth(target, t, depth + 1)
        } else {
            TransformSample {
                scale: 1.0,
                rotation: 0.0,
                offset_x: 0.0,
                offset_y: 0.0,
                opacity: 1.0,
                skew: 0.0,
                morph_x: 1.0,
                morph_y: 1.0,
            }
        };
        let scale = sample.scale.max(1e-4);
        let (mx, my) = if follow_motion {
            let (mx, my) = target
                .motion
                .as_ref()
                .map(|motion| motion.offset_for_clip(target, t))
                .unwrap_or((0.0, 0.0));
            let (display_x, display_y) = self.motion_display_scale(target);
            (mx * display_x, my * display_y)
        } else {
            (0.0, 0.0)
        };
        let lx = ((point.0 - 0.5) * scale + mx * scale) * sample.morph_x.max(1e-4);
        let ly = ((point.1 - 0.5) * scale + my * scale) * sample.morph_y.max(1e-4);
        let sx = lx + ly * sample.skew.to_radians().tan();
        let theta = sample.rotation.to_radians();
        let (sin, cos) = theta.sin_cos();
        let rx = sx * cos - ly * sin;
        let ry = sx * sin + ly * cos;
        (0.5 + sample.offset_x + rx, 0.5 + sample.offset_y + ry)
    }

    /// Transform of `clip` at absolute time `t`, including any stick/pin.
    pub fn transform_for(&self, clip: &Clip, t: f64) -> TransformSample {
        self.transform_for_depth(clip, t, 0)
    }

    fn transform_for_depth(&self, clip: &Clip, t: f64, depth: usize) -> TransformSample {
        let mut sample = clip.transform_at((t - clip.start).max(0.0));
        let Some(pin) = clip.pin else {
            return sample;
        };
        if depth > 8 {
            return sample;
        }
        let Some(target) = self.clip(pin.target).map(|(_, target)| target) else {
            return sample;
        };
        let point = self.pin_point_following(
            target,
            (pin.point_x, pin.point_y),
            t,
            pin.follow_transform,
            pin.follow_motion,
            depth,
        );
        sample.offset_x += point.0 - pin.origin_x + pin.offset_x;
        sample.offset_y += point.1 - pin.origin_y + pin.offset_y;
        sample
    }

    /// Pin `child` to a point on `master` at absolute time `t`.
    pub fn stick_clip(&mut self, child: ClipId, master: ClipId, point: (f32, f32), t: f64) -> bool {
        if child == master {
            return false;
        }
        let origin = {
            let Some((_, target)) = self.clip(master) else {
                return false;
            };
            self.pin_point_at(target, point, t, 0)
        };
        let Some(clip) = self.clip_mut(child) else {
            return false;
        };
        clip.pin = Some(Pin {
            target: master,
            point_x: point.0,
            point_y: point.1,
            origin_x: origin.0,
            origin_y: origin.1,
            offset_x: 0.0,
            offset_y: 0.0,
            follow_motion: true,
            follow_transform: true,
        });
        true
    }

    pub fn unstick_clip(&mut self, clip_id: ClipId) -> bool {
        let Some(clip) = self.clip_mut(clip_id) else {
            return false;
        };
        clip.pin.take().is_some()
    }

    pub fn set_pin_follow(
        &mut self,
        clip_id: ClipId,
        follow_motion: Option<bool>,
        follow_transform: Option<bool>,
    ) {
        if let Some(clip) = self.clip_mut(clip_id)
            && let Some(pin) = &mut clip.pin
        {
            if let Some(value) = follow_motion {
                pin.follow_motion = value;
            }
            if let Some(value) = follow_transform {
                pin.follow_transform = value;
            }
        }
    }

    pub fn pinned_children_of(&self, master: ClipId) -> Vec<ClipId> {
        self.tracks
            .iter()
            .flat_map(|track| track.clips.iter())
            .filter(|clip| clip.pin.map(|pin| pin.target == master).unwrap_or(false))
            .map(|clip| clip.id)
            .collect()
    }

    pub fn duplicate_clip(&mut self, clip_id: ClipId) -> Option<ClipId> {
        let track_index = self
            .tracks
            .iter()
            .position(|track| !track.locked && track.clips.iter().any(|clip| clip.id == clip_id))?;
        let index = self.tracks[track_index]
            .clips
            .iter()
            .position(|clip| clip.id == clip_id)?;
        let mut copy = self.tracks[track_index].clips[index].clone();
        copy.id = self.alloc_id();
        copy.start = self.tracks[track_index].clips[index].end();
        let new_id = copy.id;
        self.tracks[track_index].clips.push(copy);
        self.sort_track(track_index);
        Some(new_id)
    }

    pub fn add_transform_key(&mut self, clip_id: ClipId, elapsed: f64) -> bool {
        let Some(clip) = self.clip_mut(clip_id) else {
            return false;
        };
        clip.hidden_synced.retain(|t| (*t - elapsed).abs() >= 0.02);
        let sample = clip.transform_at(elapsed);
        let ease = clip.key_ease;
        if let Some(existing) = clip
            .keys
            .iter_mut()
            .find(|key| (key.t - elapsed).abs() < 0.02)
        {
            existing.scale = sample.scale;
            existing.rotation = sample.rotation;
            existing.offset_x = sample.offset_x;
            existing.offset_y = sample.offset_y;
            existing.opacity = sample.opacity;
            existing.skew = sample.skew;
            existing.morph_x = sample.morph_x;
            existing.morph_y = sample.morph_y;
            existing.ease = ease;
            existing.synced = false;
        } else {
            clip.keys.push(TransformKey {
                t: elapsed,
                scale: sample.scale,
                rotation: sample.rotation,
                offset_x: sample.offset_x,
                offset_y: sample.offset_y,
                opacity: sample.opacity,
                skew: sample.skew,
                morph_x: sample.morph_x,
                morph_y: sample.morph_y,
                gain: clip.gain_at(elapsed).into(),
                ease,
                synced: false,
            });
            clip.keys
                .sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
        }
        self.sync_key_children(clip_id);
        true
    }

    pub fn remove_transform_key(&mut self, clip_id: ClipId, elapsed: f64) -> bool {
        let Some(clip) = self.clip_mut(clip_id) else {
            return false;
        };
        let relative = clip
            .key_sync
            .map(|sync| sync.mode == KeySyncMode::Relative)
            .unwrap_or(false);
        let before = clip.keys.len();
        clip.keys.retain(|key| (key.t - elapsed).abs() >= 0.02);
        let changed = clip.keys.len() != before;
        if relative
            && changed
            && !clip
                .hidden_synced
                .iter()
                .any(|t| (*t - elapsed).abs() < 0.02)
        {
            clip.hidden_synced.push(elapsed);
        }
        self.sync_key_children(clip_id);
        changed
    }

    pub fn has_transform_key(&self, clip_id: ClipId, elapsed: f64) -> bool {
        self.clip(clip_id)
            .map(|(_, clip)| clip.keys.iter().any(|key| (key.t - elapsed).abs() < 0.02))
            .unwrap_or(false)
    }

    #[allow(dead_code)]
    pub fn upsert_transform_key(
        &mut self,
        clip_id: ClipId,
        elapsed: f64,
        scale: f32,
        rotation: f32,
        offset_x: f32,
        offset_y: f32,
        opacity: f32,
        ease: EaseType,
    ) {
        self.upsert_transform_key_full(
            clip_id, elapsed, scale, rotation, offset_x, offset_y, opacity, 0.0, 1.0, 1.0, ease,
        );
    }

    /// Upsert a transform key including skew and morph values.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_transform_key_full(
        &mut self,
        clip_id: ClipId,
        elapsed: f64,
        scale: f32,
        rotation: f32,
        offset_x: f32,
        offset_y: f32,
        opacity: f32,
        skew: f32,
        morph_x: f32,
        morph_y: f32,
        ease: EaseType,
    ) {
        let Some(clip) = self.clip_mut(clip_id) else {
            return;
        };
        clip.hidden_synced.retain(|t| (*t - elapsed).abs() >= 0.02);
        if let Some(existing) = clip
            .keys
            .iter_mut()
            .find(|key| (key.t - elapsed).abs() < 0.02)
        {
            existing.scale = scale;
            existing.rotation = rotation;
            existing.offset_x = offset_x;
            existing.offset_y = offset_y;
            existing.opacity = opacity;
            existing.skew = skew;
            existing.morph_x = morph_x;
            existing.morph_y = morph_y;
            existing.ease = ease;
            existing.synced = false;
        } else {
            clip.keys.push(TransformKey {
                t: elapsed,
                scale,
                rotation,
                offset_x,
                offset_y,
                opacity,
                skew,
                morph_x,
                morph_y,
                gain: clip.gain_at(elapsed).into(),
                ease,
                synced: false,
            });
            clip.keys
                .sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
        }
        self.sync_key_children(clip_id);
    }

    /// Cycle the easing curve. When a key sits at `elapsed` its curve changes,
    /// otherwise the default requested for new keys changes.
    pub fn cycle_key_ease(&mut self, clip_id: ClipId, elapsed: f64) {
        let Some(clip) = self.clip_mut(clip_id) else {
            return;
        };
        clip.hidden_synced.retain(|t| (*t - elapsed).abs() >= 0.02);
        if let Some(existing) = clip
            .keys
            .iter_mut()
            .find(|key| (key.t - elapsed).abs() < 0.02)
        {
            existing.ease = existing.ease.next();
            existing.synced = false;
            clip.key_ease = existing.ease;
        } else {
            clip.key_ease = clip.key_ease.next();
        }
        self.sync_key_children(clip_id);
    }

    /// Pick an explicit easing curve for the key at `elapsed` (or for the next
    /// key when there is none).
    pub fn set_key_ease(&mut self, clip_id: ClipId, elapsed: f64, ease: EaseType) {
        let Some(clip) = self.clip_mut(clip_id) else {
            return;
        };
        clip.hidden_synced.retain(|t| (*t - elapsed).abs() >= 0.02);
        clip.key_ease = ease;
        if let Some(existing) = clip
            .keys
            .iter_mut()
            .find(|key| (key.t - elapsed).abs() < 0.02)
        {
            existing.ease = ease;
            existing.synced = false;
        }
        self.sync_key_children(clip_id);
    }

    pub fn clear_transform_keys(&mut self, clip_id: ClipId) {
        if let Some(clip) = self.clip_mut(clip_id) {
            if clip
                .key_sync
                .map(|sync| sync.mode == KeySyncMode::Relative)
                .unwrap_or(false)
            {
                clip.hidden_synced.extend(clip.keys.iter().map(|key| key.t));
            }
            clip.keys.clear();
        }
        self.sync_key_children(clip_id);
    }

    pub fn set_chroma(
        &mut self,
        clip_id: ClipId,
        enabled: bool,
        color: Option<[u8; 3]>,
        tolerance: Option<f32>,
        softness: Option<f32>,
    ) {
        if let Some(clip) = self.clip_mut(clip_id) {
            clip.chroma_key = enabled;
            if let Some(color) = color {
                clip.key_color = color;
            }
            if let Some(value) = tolerance {
                clip.key_tolerance = value.clamp(0.0, 0.6);
            }
            if let Some(value) = softness {
                clip.key_softness = value.clamp(0.0, 0.6);
            }
        }
    }

    pub fn cycle_blend(&mut self, clip_id: ClipId) {
        if let Some(clip) = self.clip_mut(clip_id) {
            clip.blend = clip.blend.next();
        }
    }

    pub fn set_blend(&mut self, clip_id: ClipId, blend: BlendMode) {
        if let Some(clip) = self.clip_mut(clip_id) {
            clip.blend = blend;
        }
    }

    pub fn reset_effects(&mut self, clip_id: ClipId) {
        self.set_effects(clip_id, 0.0, 1.0, 1.0);
    }

    pub fn set_effects(
        &mut self,
        clip_id: ClipId,
        brightness: f32,
        contrast: f32,
        saturation: f32,
    ) {
        if let Some(clip) = self.clip_mut(clip_id) {
            clip.brightness = brightness.clamp(-1.0, 1.0);
            clip.contrast = contrast.clamp(0.0, 3.0);
            clip.saturation = saturation.clamp(0.0, 3.0);
        }
    }

    #[allow(dead_code)]
    pub fn set_transform(
        &mut self,
        clip_id: ClipId,
        scale: f32,
        rotation: f32,
        offset_x: f32,
        offset_y: f32,
    ) {
        self.set_transform_full(clip_id, scale, rotation, offset_x, offset_y, 0.0, 1.0, 1.0);
    }

    /// Full transform including skew and non-uniform morph scales.
    #[allow(clippy::too_many_arguments)]
    pub fn set_transform_full(
        &mut self,
        clip_id: ClipId,
        scale: f32,
        rotation: f32,
        offset_x: f32,
        offset_y: f32,
        skew: f32,
        morph_x: f32,
        morph_y: f32,
    ) {
        if let Some(clip) = self.clip_mut(clip_id) {
            clip.scale = scale.clamp(0.05, 20.0);
            clip.rotation = rotation.rem_euclid(360.0);
            clip.offset_x = offset_x.clamp(-4.0, 4.0);
            clip.offset_y = offset_y.clamp(-4.0, 4.0);
            clip.skew = skew.clamp(-80.0, 80.0);
            clip.morph_x = morph_x.clamp(0.05, 20.0);
            clip.morph_y = morph_y.clamp(0.05, 20.0);
        }
    }

    pub fn reset_transform(&mut self, clip_id: ClipId) {
        if let Some(clip) = self.clip_mut(clip_id) {
            if clip
                .key_sync
                .map(|sync| sync.mode == KeySyncMode::Relative)
                .unwrap_or(false)
            {
                clip.hidden_synced.extend(clip.keys.iter().map(|key| key.t));
            }
            clip.keys.clear();
            clip.scale = 1.0;
            clip.rotation = 0.0;
            clip.offset_x = 0.0;
            clip.offset_y = 0.0;
            clip.skew = 0.0;
            clip.morph_x = 1.0;
            clip.morph_y = 1.0;
        }
        self.sync_key_children(clip_id);
    }

    pub fn set_opacity_at(&mut self, clip_id: ClipId, elapsed: f64, opacity: f32) {
        let Some(clip) = self.clip_mut(clip_id) else {
            return;
        };
        clip.hidden_synced.retain(|t| (*t - elapsed).abs() >= 0.02);
        if clip.keys.is_empty() {
            clip.opacity = opacity.clamp(0.0, 1.0);
        } else {
            let sample = clip.transform_at(elapsed);
            let ease = clip.key_ease;
            let value = opacity.clamp(0.0, 1.0);
            if let Some(existing) = clip
                .keys
                .iter_mut()
                .find(|key| (key.t - elapsed).abs() < 0.02)
            {
                existing.opacity = value;
                existing.ease = ease;
                existing.synced = false;
            } else {
                clip.keys.push(TransformKey {
                    t: elapsed,
                    scale: sample.scale,
                    rotation: sample.rotation,
                    offset_x: sample.offset_x,
                    offset_y: sample.offset_y,
                    opacity: value,
                    skew: sample.skew,
                    morph_x: sample.morph_x,
                    morph_y: sample.morph_y,
                    gain: clip.gain_at(elapsed).into(),
                    ease,
                    synced: false,
                });
                clip.keys
                    .sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
            }
        }
        self.sync_key_children(clip_id);
    }

    pub fn toggle_repeat(&mut self, clip_id: ClipId) {
        if let Some(clip) = self.clip_mut(clip_id) {
            clip.repeat = !clip.repeat;
        }
    }

    /// Interpolated viewport blur at an absolute project time.
    pub fn blur_at(&self, time: f64) -> Option<BlurRegion> {
        let base = self.blur?.clamped();
        if self.blur_keys.is_empty() {
            return Some(base);
        }
        // Blur keys are maintained in time order; only legacy/unusual data
        // needs the sort, and that is the rare path.
        if self.blur_keys.windows(2).all(|pair| pair[0].t <= pair[1].t) {
            return Some(blur_at_sorted(&self.blur_keys, time, base));
        }
        let mut keys = self.blur_keys.clone();
        keys.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
        Some(blur_at_sorted(&keys, time, base))
    }

    /// Set the blur at `time`. Once blur keyframes exist, edits upsert a key
    /// at the playhead; otherwise they edit the clip-independent base mask.
    pub fn set_blur_at(&mut self, time: f64, region: BlurRegion) {
        let region = region.clamped();
        if self.blur.is_none() {
            self.blur = Some(region);
        }
        if self.blur_keys.is_empty() {
            self.blur = Some(region);
            return;
        }
        let ease = self.blur_key_ease;
        if let Some(existing) = self
            .blur_keys
            .iter_mut()
            .find(|key| (key.t - time).abs() < 0.02)
        {
            existing.region = region;
            existing.ease = ease;
        } else {
            self.blur_keys.push(BlurKey {
                t: time.max(0.0),
                region,
                ease,
            });
            self.blur_keys
                .sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
        }
    }

    pub fn add_blur_key(&mut self, time: f64) -> bool {
        let Some(region) = self.blur_at(time) else {
            return false;
        };
        let ease = self.blur_key_ease;
        if let Some(existing) = self
            .blur_keys
            .iter_mut()
            .find(|key| (key.t - time).abs() < 0.02)
        {
            existing.region = region;
            existing.ease = ease;
        } else {
            self.blur_keys.push(BlurKey {
                t: time.max(0.0),
                region,
                ease,
            });
            self.blur_keys
                .sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
        }
        true
    }

    /// Pick the easing used by blur keys, including the segment leaving the
    /// key at `time` (matching how clip key easing behaves).
    pub fn set_blur_key_ease(&mut self, time: f64, ease: EaseType) {
        self.blur_key_ease = ease;
        if let Some(existing) = self
            .blur_keys
            .iter_mut()
            .find(|key| (key.t - time).abs() < 0.02)
        {
            existing.ease = ease;
        }
    }

    pub fn remove_blur_key(&mut self, time: f64) -> bool {
        let before = self.blur_keys.len();
        self.blur_keys.retain(|key| (key.t - time).abs() >= 0.02);
        self.blur_keys.len() != before
    }

    pub fn has_blur_key(&self, time: f64) -> bool {
        self.blur_keys.iter().any(|key| (key.t - time).abs() < 0.02)
    }

    pub fn clear_blur(&mut self) {
        self.blur = None;
        self.blur_keys.clear();
    }

    /// Nearest timeline edge within `threshold`, including the playhead and the
    /// start of the timeline. Scans directly so dragging allocates nothing.
    pub fn nearest_snap(
        &self,
        time: f64,
        playhead: f64,
        exclude: Option<ClipId>,
        threshold: f64,
    ) -> f64 {
        let mut best = time;
        let mut best_distance = threshold;
        let mut consider = |edge: f64| {
            let distance = (edge - time).abs();
            if distance < best_distance {
                best_distance = distance;
                best = edge;
            }
        };
        consider(0.0);
        consider(playhead);
        for track in &self.tracks {
            for clip in &track.clips {
                if Some(clip.id) == exclude {
                    continue;
                }
                consider(clip.start);
                consider(clip.end());
            }
        }
        best
    }

    pub fn to_json_pretty(&self) -> Result<String> {
        serde_json::to_string_pretty(self).context("could not encode project")
    }

    pub fn save_with_thumbnail(&self, path: &Path, thumbnail: Option<&[u8]>) -> Result<()> {
        let is_json = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
        if is_json {
            let json = self.to_json_pretty()?;
            return std::fs::write(path, json)
                .with_context(|| format!("could not save {}", path.display()));
        }
        let bytes = self.to_binary(thumbnail)?;
        std::fs::write(path, bytes).with_context(|| format!("could not save {}", path.display()))
    }

    pub fn load(path: &Path) -> Result<Self> {
        Ok(Self::load_with_thumbnail(path)?.0)
    }

    /// Load either the legacy JSON format or the binary `.qdit` container.
    pub fn load_with_thumbnail(path: &Path) -> Result<(Self, Option<Vec<u8>>)> {
        let bytes =
            std::fs::read(path).with_context(|| format!("could not open {}", path.display()))?;
        Self::from_bytes(&bytes)
            .with_context(|| format!("could not read project {}", path.display()))
    }

    /// Encode the project as a self-contained binary container.
    ///
    /// Layout (little-endian):
    /// - 8-byte magic `QDITPRJ\\0`
    /// - format version (u32)
    /// - flags (u32): bit 0 = deflated JSON, bit 1 = BMP thumbnail
    /// - JSON byte length (u64)
    /// - thumbnail byte length (u64)
    /// - JSON payload (deflate-compressed)
    /// - optional BMP thumbnail
    pub fn to_binary(&self, thumbnail: Option<&[u8]>) -> Result<Vec<u8>> {
        let json = serde_json::to_vec(self).context("could not encode project")?;
        let compressed = deflate_bytes(&json)?;
        let thumbnail = thumbnail.filter(|bytes| !bytes.is_empty());
        let mut flags = PROJECT_FLAG_DEFLATED;
        if thumbnail.is_some() {
            flags |= PROJECT_FLAG_THUMBNAIL;
        }
        let thumb_len = thumbnail.map(|bytes| bytes.len()).unwrap_or(0) as u64;
        let mut out =
            Vec::with_capacity(PROJECT_HEADER_LEN + compressed.len() + thumb_len as usize);
        out.extend_from_slice(PROJECT_MAGIC);
        out.extend_from_slice(&PROJECT_FORMAT_VERSION.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u64).to_le_bytes());
        out.extend_from_slice(&thumb_len.to_le_bytes());
        out.extend_from_slice(&compressed);
        if let Some(thumbnail) = thumbnail {
            out.extend_from_slice(thumbnail);
        }
        Ok(out)
    }

    /// Read only the embedded BMP thumbnail from a `.qdit` file.
    pub fn read_embedded_thumbnail(path: &Path) -> Result<Option<Vec<u8>>> {
        let bytes =
            std::fs::read(path).with_context(|| format!("could not open {}", path.display()))?;
        Ok(embedded_thumbnail_bytes(&bytes))
    }

    /// Decode a binary `.qdit` container, falling back to legacy JSON bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<(Self, Option<Vec<u8>>)> {
        if !bytes.starts_with(PROJECT_MAGIC) {
            let project = serde_json::from_slice(bytes).context("invalid project file")?;
            return Ok((project, None));
        }
        if bytes.len() < PROJECT_HEADER_LEN {
            bail!("truncated project header");
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().expect("header slice"));
        if version != PROJECT_FORMAT_VERSION {
            bail!("unsupported project format version {version}");
        }
        let flags = u32::from_le_bytes(bytes[12..16].try_into().expect("header slice"));
        let json_len = u64::from_le_bytes(bytes[16..24].try_into().expect("header slice")) as usize;
        let thumb_len =
            u64::from_le_bytes(bytes[24..32].try_into().expect("header slice")) as usize;
        let json_start = PROJECT_HEADER_LEN;
        let json_end = json_start
            .checked_add(json_len)
            .context("project payload is too large")?;
        let thumb_end = json_end
            .checked_add(thumb_len)
            .context("project thumbnail is too large")?;
        if thumb_end > bytes.len() {
            bail!("truncated project payload");
        }
        let json = if flags & PROJECT_FLAG_DEFLATED != 0 {
            inflate_bytes(&bytes[json_start..json_end])?
        } else {
            bytes[json_start..json_end].to_vec()
        };
        let project =
            serde_json::from_slice(&json).context("invalid project JSON in binary file")?;
        let thumbnail = if flags & PROJECT_FLAG_THUMBNAIL != 0 && thumb_len > 0 {
            Some(bytes[json_end..thumb_end].to_vec())
        } else {
            None
        };
        Ok((project, thumbnail))
    }

    /// Media paths referenced by the project, in first-use order.
    pub fn media_paths(&self) -> Vec<PathBuf> {
        let mut seen = HashSet::new();
        let mut paths = Vec::new();
        for track in &self.tracks {
            for clip in &track.clips {
                if seen.insert(clip.path.as_path()) {
                    paths.push(clip.path.clone());
                }
            }
        }
        paths
    }
}

/// Format seconds as `HH:MM:SS:FF`.
pub fn timecode(seconds: f64, fps: f32) -> String {
    let seconds = seconds.max(0.0);
    let total = seconds as u64;
    let frames = ((seconds - total as f64) * fps.max(1.0) as f64).round() as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}:{frames:02}")
    } else {
        format!("{m:02}:{s:02}:{frames:02}")
    }
}

/// Compact duration like `1:23.4`.
pub fn short_duration(seconds: f64) -> String {
    let seconds = seconds.max(0.0);
    let total = seconds as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::MediaAsset;

    fn asset(kind: MediaKind, duration: f64) -> MediaAsset {
        MediaAsset {
            path: PathBuf::from("test.mp4"),
            name: "test.mp4".into(),
            kind,
            duration,
            width: 1920,
            height: 1080,
            fps: 30.0,
            has_video: kind == MediaKind::Video,
            has_audio: kind != MediaKind::Image,
            sample_rate: 48000,
            channels: 2,
            video_codec: "h264".into(),
            audio_codec: "aac".into(),
            bitrate: 8_000_000,
        }
    }

    #[test]
    fn looping_clips_can_be_extended_in_both_directions() {
        // A looping clip has endless material, so dragging either edge must
        // change its duration instead of stopping at the source boundaries.
        let mut project = Project::new("loop");
        let a = asset(MediaKind::Video, 2.0);
        let id = project.add_asset(&a, Some(1.0));
        let start = {
            let clip = project.clip_mut(id).unwrap();
            clip.repeat = true;
            clip.duration = 4.0;
            clip.start
        };
        // Extend to the left down to the start of the timeline: the in-point
        // walks backwards around the loop instead of clamping at zero.
        project.trim_clip(id, start - 1.0, start + 4.0);
        let (_, clip) = project.clip(id).unwrap();
        assert!(
            (clip.start - (start - 1.0)).abs() < 1e-9,
            "start {}",
            clip.start
        );
        assert!(
            (clip.duration - 5.0).abs() < 1e-9,
            "duration {}",
            clip.duration
        );
        assert!(
            (clip.source_in - 1.0).abs() < 1e-9,
            "in-point should wrap around the 2s loop, got {}",
            clip.source_in
        );
        // And the right edge is not limited by the source length either.
        project.trim_clip(id, clip.start, clip.start + 30.0);
        let (_, clip) = project.clip(id).unwrap();
        assert!(
            (clip.duration - 30.0).abs() < 1e-9,
            "duration {}",
            clip.duration
        );
        // A looping clip keeps sampling inside the loop.
        let mid = clip.source_time(clip.duration * 0.5);
        assert!(
            (0.0..2.0).contains(&mid),
            "source time {mid} escaped the loop"
        );
    }

    #[test]
    fn non_looping_clips_still_stop_at_their_source() {
        let mut project = Project::new("plain");
        let a = asset(MediaKind::Video, 2.0);
        let id = project.add_asset(&a, Some(0.0));
        let (_, clip) = project.clip(id).unwrap();
        let (start, end) = (clip.start, clip.end());
        project.trim_clip(id, start, start + 10.0);
        let (_, clip) = project.clip(id).unwrap();
        assert!(
            (clip.end() - end).abs() < 1e-6,
            "a plain clip must not grow past its source, duration {}",
            clip.duration
        );
    }

    #[test]
    fn split_and_duration() {
        let mut project = Project::new("t");
        let a = asset(MediaKind::Video, 10.0);
        let id = project.add_asset(&a, Some(0.0));
        let new_id = project.split_clip(id, 4.0).expect("split");
        assert!((project.duration() - 10.0).abs() < 1e-9);
        let (_, left) = project.clip(id).unwrap();
        let (_, right) = project.clip(new_id).unwrap();
        assert!((left.duration - 4.0).abs() < 1e-9);
        assert!((right.source_in - 4.0).abs() < 1e-9);
        assert!((right.duration - 6.0).abs() < 1e-9);
    }

    #[test]
    fn trim_respects_source() {
        let mut project = Project::new("t");
        let a = asset(MediaKind::Video, 5.0);
        let id = project.add_asset(&a, Some(0.0));
        project.trim_clip(id, 0.0, 100.0);
        let (_, clip) = project.clip(id).unwrap();
        assert!((clip.duration - 5.0).abs() < 1e-6);
        project.trim_clip(id, 2.0, 5.0);
        let (_, clip) = project.clip(id).unwrap();
        assert!((clip.source_in - 2.0).abs() < 1e-6);
        assert!((clip.duration - 3.0).abs() < 1e-6);
    }

    #[test]
    fn easing_accepts_legacy_bools_and_names() {
        let on: EaseType = serde_json::from_str("true").unwrap();
        assert_eq!(on, EaseType::EaseInOut);
        let off: EaseType = serde_json::from_str("false").unwrap();
        assert_eq!(off, EaseType::Linear);
        let named: EaseType = serde_json::from_str("\"bounce\"").unwrap();
        assert_eq!(named, EaseType::Bounce);
        assert_eq!(
            serde_json::to_string(&EaseType::EaseOut).unwrap().as_str(),
            "\"out\""
        );
    }

    #[test]
    fn ease_curves_cover_the_segment() {
        for ease in EaseType::ALL.iter().copied() {
            assert!(ease.apply(0.0).abs() < 1e-5, "{ease:?} start");
            assert!((ease.apply(1.0) - 1.0).abs() < 1e-5, "{ease:?} end");
        }
        // Hold stays on the outgoing key until the segment completes.
        assert_eq!(EaseType::Hold.apply(0.5), 0.0);
        assert_eq!(EaseType::Hold.apply(1.0), 1.0);
    }

    #[test]
    fn crop_window_maps_to_output_size() {
        let mut project = Project::new("crop");
        project.set_crop_pixels(100, 50, 800, 600);
        assert_eq!(project.crop_pixels(), (100, 50, 800, 600));
        assert_eq!(project.output_size(), (800, 600));
        project.set_crop_pixels(1900, 1000, 500, 500);
        let (x, y, w, h) = project.crop_pixels();
        assert!(x + w <= project.width);
        assert!(y + h <= project.height);
        project.crop = CropRect::default();
        assert_eq!(project.output_size(), (1920, 1080));
    }

    #[test]
    fn blur_kernel_sizes_are_odd_and_include_large_options() {
        assert!(BlurRegion::KERNEL_SIZES.contains(&99));
        assert!(BlurRegion::KERNEL_SIZES.contains(&61));
        assert!(
            BlurRegion::KERNEL_SIZES
                .iter()
                .all(|kernel| kernel % 2 == 1 && *kernel >= 3)
        );
    }

    #[test]
    fn blur_keys_interpolate_mask_and_kernel() {
        let mut project = Project::new("blur");
        let first = BlurRegion {
            x: 0.1,
            y: 0.2,
            w: 0.2,
            h: 0.3,
            kernel: 3,
            ..BlurRegion::default()
        };
        project.set_blur_at(0.0, first);
        assert!(project.add_blur_key(0.0));
        project.set_blur_at(
            2.0,
            BlurRegion {
                x: 0.7,
                y: 0.4,
                w: 0.2,
                h: 0.5,
                kernel: 41,
                kind: BlurType::Box,
                shape: BlurShape::Ellipse,
            },
        );
        assert_eq!(project.blur_keys.len(), 2);
        let middle = project.blur_at(1.0).unwrap();
        assert!((middle.x - 0.4).abs() < 1e-5);
        assert!((middle.y - 0.3).abs() < 1e-5);
        assert_eq!(middle.kernel, 23);
        assert_eq!(middle.kind, BlurType::Gaussian);
        assert_eq!(middle.shape, BlurShape::Rectangle);
        assert_eq!(project.blur_at(2.0).unwrap().kind, BlurType::Box);
        assert!(!project.has_blur_key(1.0));
        assert!(project.remove_blur_key(2.0));
        assert_eq!(project.blur_keys.len(), 1);
        project.clear_blur();
        assert!(project.blur.is_none());
        assert!(project.blur_keys.is_empty());
    }

    #[test]
    fn key_sync_maps_relative_and_absolute_times() {
        let mut project = Project::new("sync");
        let a = asset(MediaKind::Video, 10.0);
        let master = project.add_asset(&a, Some(0.0));
        let child = project.add_asset(&a, Some(5.0));
        project.add_transform_key(master, 1.0);
        project.add_transform_key(master, 6.0);
        assert!(project.set_key_sync_at(child, master, KeySyncMode::Relative, 0.0));
        let (_, clip) = project.clip(child).unwrap();
        assert!(clip.keys.iter().any(|key| (key.t - 1.0).abs() < 1e-6));
        assert!(clip.keys.iter().any(|key| (key.t - 6.0).abs() < 1e-6));

        project.set_key_sync_mode_at(master, KeySyncMode::Absolute, 0.0);
        let (_, clip) = project.clip(child).unwrap();
        // The key at absolute 1s sits before the child starts and is dropped;
        // the key at absolute 6s lands 1s into the child.
        assert_eq!(clip.keys.len(), 1);
        assert!((clip.keys[0].t - 1.0).abs() < 1e-6);

        // A clip cannot be its own ancestor.
        assert!(!project.set_key_sync_at(master, child, KeySyncMode::Relative, 0.0));
    }

    #[test]
    fn relative_sync_keeps_the_maintained_key_and_child_keys() {
        let mut project = Project::new("sync-relative");
        let a = asset(MediaKind::Video, 10.0);
        let master = project.add_asset(&a, Some(0.0));
        let child = project.add_asset(&a, Some(0.0));
        // Master animates its offset from 0 at t=0 to 0.4 at t=1.
        project.upsert_transform_key(master, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, EaseType::Linear);
        project.upsert_transform_key(master, 1.0, 1.0, 0.0, 0.4, 0.0, 1.0, EaseType::Linear);
        // The child starts 0.2 to the right and keeps a key at its initial spot.
        project.set_transform(child, 1.0, 0.0, 0.2, 0.0);
        project.add_transform_key(child, 0.0);

        assert!(project.set_key_sync_at(child, master, KeySyncMode::Relative, 0.0));
        let (_, clip) = project.clip(child).unwrap();
        let at0 = clip
            .keys
            .iter()
            .find(|key| (key.t - 0.0).abs() < 1e-6)
            .expect("maintained key");
        assert!((at0.offset_x - 0.2).abs() < 1e-4, "offset {}", at0.offset_x);
        assert!(!at0.synced);
        let at1 = clip
            .keys
            .iter()
            .find(|key| (key.t - 1.0).abs() < 1e-6)
            .expect("following key");
        assert!((at1.offset_x - 0.6).abs() < 1e-4, "offset {}", at1.offset_x);
        assert!(at1.synced);

        // A key authored on the child must survive later master changes.
        project.add_transform_key(child, 2.0);
        project.upsert_transform_key(master, 1.0, 1.0, 0.0, 0.8, 0.0, 1.0, EaseType::Linear);
        let (_, clip) = project.clip(child).unwrap();
        let local = clip
            .keys
            .iter()
            .find(|key| (key.t - 2.0).abs() < 1e-6)
            .expect("local key preserved");
        assert!(!local.synced);
        assert!(
            (local.offset_x - 0.6).abs() < 1e-4,
            "offset {}",
            local.offset_x
        );
        let derived = clip
            .keys
            .iter()
            .find(|key| (key.t - 1.0).abs() < 1e-6)
            .expect("synced key");
        assert!(
            (derived.offset_x - 1.0).abs() < 1e-4,
            "offset {}",
            derived.offset_x
        );

        // Removing a synced key also survives another master update.
        assert!(project.remove_transform_key(child, 1.0));
        project.upsert_transform_key(master, 1.0, 1.0, 0.0, 0.9, 0.0, 1.0, EaseType::Linear);
        let (_, clip) = project.clip(child).unwrap();
        assert!(
            !clip.keys.iter().any(|key| (key.t - 1.0).abs() < 1e-6),
            "removed synced key came back"
        );
    }

    #[test]
    fn pinned_clip_follows_tracked_motion() {
        let mut project = Project::new("pin");
        let a = asset(MediaKind::Video, 10.0);
        let target = project.add_asset(&a, Some(0.0));
        let child = project.add_asset(&a, Some(0.0));
        project.set_motion_track(
            target,
            Some(MotionTrack {
                region: MotionRegion::default(),
                fps: 8.0,
                source_start: 0.0,
                loop_source: 0.0,
                speed: 1.0,
                ease: EaseType::default(),
                samples: vec![
                    MotionSample {
                        t: 0.0,
                        dx: 0.0,
                        dy: 0.0,
                    },
                    MotionSample {
                        t: 2.0,
                        dx: 0.2,
                        dy: 0.0,
                    },
                ],
            }),
        );
        assert!(project.stick_clip(child, target, (0.5, 0.5), 0.0));
        let sample = project.transform_for(project.clip(child).unwrap().1, 1.0);
        assert!(
            (sample.offset_x - 0.1).abs() < 1e-4,
            "dx {}",
            sample.offset_x
        );
        assert!(sample.offset_y.abs() < 1e-4);
    }

    #[test]
    fn looping_motion_repeats_for_the_whole_clip() {
        let mut project = Project::new("loop-motion");
        let a = asset(MediaKind::Video, 2.0);
        let target = project.add_asset(&a, Some(0.0));
        {
            let clip = project.clip_mut(target).unwrap();
            clip.repeat = true;
            clip.duration = 10.0;
        }
        project.set_motion_track(
            target,
            Some(MotionTrack {
                region: MotionRegion::default(),
                fps: 8.0,
                source_start: 0.0,
                loop_source: 2.0,
                speed: 1.0,
                ease: EaseType::default(),
                samples: vec![
                    MotionSample {
                        t: 0.0,
                        dx: 0.0,
                        dy: 0.0,
                    },
                    MotionSample {
                        t: 1.0,
                        dx: 0.1,
                        dy: 0.0,
                    },
                    MotionSample {
                        t: 2.0,
                        dx: 0.2,
                        dy: 0.0,
                    },
                ],
            }),
        );
        let clip = project.clip(target).unwrap().1.clone();
        let track = clip.motion.as_ref().unwrap();
        assert!((track.offset_for_clip(&clip, 0.5).0 - 0.05).abs() < 1e-4);
        // The second and third loops replay the same one-cycle curve.
        assert!((track.offset_for_clip(&clip, 2.5).0 - 0.05).abs() < 1e-4);
        assert!((track.offset_for_clip(&clip, 3.5).0 - 0.15).abs() < 1e-4);
        assert!((track.offset_for_clip(&clip, 9.0).0 - 0.1).abs() < 1e-4);
    }

    #[test]
    fn motion_track_maps_source_time_with_speed() {
        let mut project = Project::new("speed-motion");
        let a = asset(MediaKind::Video, 10.0);
        let target = project.add_asset(&a, Some(0.0));
        {
            let clip = project.clip_mut(target).unwrap();
            clip.speed = 2.0;
        }
        project.set_motion_track(
            target,
            Some(MotionTrack {
                region: MotionRegion::default(),
                fps: 8.0,
                source_start: 0.0,
                loop_source: 0.0,
                speed: 2.0,
                ease: EaseType::default(),
                samples: vec![
                    MotionSample {
                        t: 0.0,
                        dx: 0.0,
                        dy: 0.0,
                    },
                    MotionSample {
                        t: 1.0,
                        dx: 0.2,
                        dy: 0.0,
                    },
                ],
            }),
        );
        let clip = project.clip(target).unwrap().1.clone();
        let track = clip.motion.as_ref().unwrap();
        // Half a timeline second consumes one source second at 2x speed.
        assert!((track.offset_for_clip(&clip, 0.5).0 - 0.1).abs() < 1e-4);
        assert!((track.offset_for_clip(&clip, 1.0).0 - 0.2).abs() < 1e-4);
    }

    #[test]
    fn motion_and_pin_survive_save_load() {
        let mut project = Project::new("motion");
        let a = asset(MediaKind::Video, 10.0);
        let target = project.add_asset(&a, Some(0.0));
        let child = project.add_asset(&a, Some(0.0));
        project.set_motion_track(
            target,
            Some(MotionTrack {
                region: MotionRegion::default(),
                fps: 8.0,
                source_start: 0.0,
                loop_source: 0.0,
                speed: 1.0,
                ease: EaseType::default(),
                samples: vec![MotionSample {
                    t: 0.0,
                    dx: 0.0,
                    dy: 0.0,
                }],
            }),
        );
        assert!(project.stick_clip(child, target, (0.25, 0.75), 0.0));
        let json = serde_json::to_string(&project).unwrap();
        let back: Project = serde_json::from_str(&json).unwrap();
        let (_, clip) = back.clip(child).unwrap();
        assert!(clip.pin.is_some());
        assert!(back.clip(target).unwrap().1.motion.is_some());
        // The loaded pin resolves to the same transform as the original.
        let a = project.transform_for(project.clip(child).unwrap().1, 1.0);
        let b = back.transform_for(back.clip(child).unwrap().1, 1.0);
        assert!((a.offset_x - b.offset_x).abs() < 1e-6);
        assert!((a.offset_y - b.offset_y).abs() < 1e-6);
    }

    #[test]
    fn replacing_media_keeps_every_clip_edit() {
        let mut project = Project::new("replace");
        let original = asset(MediaKind::Video, 12.0);
        let id = project.add_asset(&original, Some(2.0));
        {
            let clip = project.clip_mut(id).unwrap();
            clip.source_in = 1.25;
            clip.duration = 6.0;
            clip.speed = 1.5;
            clip.repeat = true;
            clip.opacity = 0.42;
            clip.gain = 0.75;
            clip.fit = FitMode::Cover;
            clip.scale = 1.3;
            clip.rotation = 18.0;
            clip.offset_x = 0.2;
            clip.offset_y = -0.15;
            clip.key_ease = EaseType::Bounce;
            clip.keys.push(TransformKey {
                t: 1.0,
                scale: 1.1,
                rotation: 4.0,
                offset_x: 0.05,
                offset_y: 0.0,
                opacity: 0.8,
                skew: 6.0,
                morph_x: 1.1,
                morph_y: 0.9,
                gain: Some(0.6),
                ease: EaseType::EaseInOut,
                synced: false,
            });
            clip.hidden_synced.push(0.5);
            clip.blend = BlendMode::Screen;
            clip.brightness = 0.2;
            clip.contrast = 1.4;
            clip.saturation = 0.8;
            clip.chroma_key = true;
            clip.key_color = [1, 2, 3];
            clip.key_tolerance = 0.3;
            clip.key_softness = 0.05;
        }
        let before = project.clip(id).unwrap().1.clone();

        let mut replacement = asset(MediaKind::Image, 0.0);
        replacement.path = PathBuf::from("replacement.png");
        replacement.name = "replacement.png".into();
        replacement.width = 640;
        replacement.height = 480;
        replacement.fps = 0.0;
        replacement.has_audio = false;

        assert!(project.replace_clip_media(id, &replacement));
        let after = project.clip(id).unwrap().1.clone();

        // The clip points at the new file and carries its probed facts.
        assert_eq!(after.path, replacement.path);
        assert_eq!(after.name, replacement.name);
        assert_eq!(after.kind, MediaKind::Image);
        assert_eq!(after.source_width, 640);
        assert_eq!(after.source_height, 480);
        assert_eq!(after.source_fps, 0.0);
        assert_eq!(after.source_duration, 0.0);
        assert!(!after.has_audio);

        // Every other field (trim, speed, keys, effects, ...) is untouched.
        let mut expected = serde_json::to_value(&before).unwrap();
        let actual = serde_json::to_value(&after).unwrap();
        for field in [
            "path",
            "name",
            "kind",
            "source_duration",
            "has_audio",
            "source_width",
            "source_height",
            "source_fps",
        ] {
            expected[field] = actual[field].clone();
        }
        assert_eq!(expected, actual);
    }

    #[test]
    fn replacement_respects_audio_and_visual_lanes() {
        let mut project = Project::new("replace-kind");
        let audio = asset(MediaKind::Audio, 5.0);
        let id = project.add_asset(&audio, Some(0.0));
        let mut video = asset(MediaKind::Video, 5.0);
        video.path = PathBuf::from("video.mp4");
        video.name = "video.mp4".into();

        assert!(!project.replace_clip_media(id, &video));
        assert_eq!(project.clip(id).unwrap().1.path, audio.path);

        let mut audio_replacement = asset(MediaKind::Audio, 9.0);
        audio_replacement.path = PathBuf::from("other.wav");
        audio_replacement.name = "other.wav".into();
        assert!(project.replace_clip_media(id, &audio_replacement));
        assert_eq!(project.clip(id).unwrap().1.path, audio_replacement.path);
        assert_eq!(project.clip(id).unwrap().1.kind, MediaKind::Audio);
    }

    #[test]
    fn binary_container_roundtrips_with_thumbnail() {
        let mut project = Project::new("binary");
        project.width = 1280;
        project.height = 720;
        project.add_asset(&asset(MediaKind::Video, 4.0), Some(0.5));
        let thumbnail = b"BMfake-thumbnail-bytes".to_vec();
        let bytes = project.to_binary(Some(&thumbnail)).unwrap();
        assert!(bytes.starts_with(PROJECT_MAGIC));
        let (restored, embedded) = Project::from_bytes(&bytes).unwrap();
        assert_eq!(restored.name, project.name);
        assert_eq!(restored.width, 1280);
        assert_eq!(restored.tracks.len(), project.tracks.len());
        assert_eq!(embedded.as_deref(), Some(thumbnail.as_slice()));

        // Legacy JSON bytes still load through the same entry point.
        let json = serde_json::to_vec(&project).unwrap();
        let (legacy, thumb) = Project::from_bytes(&json).unwrap();
        assert_eq!(legacy.name, project.name);
        assert!(thumb.is_none());
    }

    #[test]
    fn skew_and_morph_mix_cleanly_with_other_keys() {
        let mut project = Project::new("transforms");
        let id = project.add_asset(&asset(MediaKind::Video, 10.0), Some(0.0));
        let key = |t: f64, skew: f32, morph_x: f32, morph_y: f32, gain: f32| TransformKey {
            t,
            scale: 1.0,
            rotation: 0.0,
            offset_x: 0.0,
            offset_y: 0.0,
            opacity: 1.0,
            skew,
            morph_x,
            morph_y,
            gain: Some(gain),
            ease: EaseType::Linear,
            synced: false,
        };
        project.clip_mut(id).unwrap().keys =
            vec![key(0.0, 0.0, 1.0, 1.0, 1.0), key(2.0, 20.0, 1.5, 0.5, 0.5)];

        let mid = project.clip(id).unwrap().1.transform_at(1.0);
        assert!((mid.skew - 10.0).abs() < 1e-4);
        assert!((mid.morph_x - 1.25).abs() < 1e-4);
        assert!((mid.morph_y - 0.75).abs() < 1e-4);

        // Adding a transform key at the playhead must not disturb the gain
        // curve on the surrounding keys.
        project.upsert_transform_key_full(
            id,
            1.0,
            1.0,
            0.0,
            0.0,
            0.0,
            0.8,
            30.0,
            2.0,
            2.0,
            EaseType::Linear,
        );
        let keys = project.clip(id).unwrap().1.keys.clone();
        assert_eq!(keys.len(), 3);
        assert!((keys[0].gain.unwrap() - 1.0).abs() < 1e-6);
        assert!((keys[1].skew - 30.0).abs() < 1e-6);
        assert!((keys[1].morph_x - 2.0).abs() < 1e-6);
        assert!((keys[2].gain.unwrap() - 0.5).abs() < 1e-6);
        assert!((keys[2].morph_y - 0.5).abs() < 1e-6);

        // A gain edit only touches the gain field of the key it lands on.
        project.set_gain_at(id, 1.0, 0.25);
        let keys = project.clip(id).unwrap().1.keys.clone();
        let edited = keys.iter().find(|key| (key.t - 1.0).abs() < 0.02).unwrap();
        assert!((edited.gain.unwrap() - 0.25).abs() < 1e-6);
        assert!((edited.skew - 30.0).abs() < 1e-6);
        assert!((edited.morph_x - 2.0).abs() < 1e-6);
        assert!((edited.morph_y - 2.0).abs() < 1e-6);
    }

    #[test]
    fn json_roundtrip() {
        let mut project = Project::new("roundtrip");
        project.set_blur_at(0.0, BlurRegion::default());
        assert!(project.add_blur_key(0.0));
        let json = serde_json::to_string(&project).unwrap();
        let back: Project = serde_json::from_str(&json).unwrap();
        assert_eq!(back.name, project.name);
        assert_eq!(back.tracks.len(), project.tracks.len());
        assert_eq!(back.blur_keys.len(), 1);
        assert_eq!(back.blur_at(0.0).unwrap().kernel, 15);

        // Projects written before viewport blur continue to load.
        let legacy = serde_json::json!({
            "name": "legacy",
            "width": 1920,
            "height": 1080,
            "fps": 30.0,
            "sample_rate": 48000,
            "background": [0, 0, 0],
            "tracks": [],
            "next_id": 1
        });
        let legacy: Project = serde_json::from_value(legacy).unwrap();
        assert!(legacy.blur.is_none());
        assert!(legacy.blur_keys.is_empty());
    }
}
