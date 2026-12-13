//! Parallel frame compositor.
//!
//! Each video track streams its source through its own decoder thread (see
//! `ff::VideoStream`), so decoding overlaps compositing instead of running on the
//! calling thread. Tracks are composited in parallel with rayon, then blended
//! bottom-up into a single BGRA frame. Frames are BGRA because that is what GPUI
//! uploads to the GPU and what FFmpeg's rawvideo encoder input accepts
//! (`-pix_fmt bgra`), so no extra conversion is needed on either side.

use crate::assets::AssetCache;
use crate::ff::{StreamSpec, VideoFrame, VideoStream, decoder_pool};
use crate::model::{
    BlendMode, BlurRegion, BlurShape, BlurType, Clip, ClipId, FitMode, Project, Track, TrackKind,
    TransformSample,
};
use anyhow::Result;
use rayon::prelude::*;
use std::sync::Arc;

pub type Rect = (i32, i32, u32, u32);

/// Resampling filter used when scaling source media into the project frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ScaleFilter {
    Nearest,
    Bilinear,
    Bicubic,
    Lanczos,
    Spline,
    Area,
}

impl Default for ScaleFilter {
    fn default() -> Self {
        ScaleFilter::Bilinear
    }
}

impl ScaleFilter {
    pub const ALL: &'static [ScaleFilter] = &[
        ScaleFilter::Lanczos,
        ScaleFilter::Bicubic,
        ScaleFilter::Bilinear,
        ScaleFilter::Nearest,
        ScaleFilter::Spline,
        ScaleFilter::Area,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ScaleFilter::Nearest => "Nearest",
            ScaleFilter::Bilinear => "Bilinear",
            ScaleFilter::Bicubic => "Bicubic",
            ScaleFilter::Lanczos => "Lanczos",
            ScaleFilter::Spline => "Spline",
            ScaleFilter::Area => "Area",
        }
    }

    /// FFmpeg `scale` filter flag.
    pub fn ffmpeg_flag(self) -> &'static str {
        match self {
            ScaleFilter::Nearest => "neighbor",
            ScaleFilter::Bilinear => "bilinear",
            ScaleFilter::Bicubic => "bicubic",
            ScaleFilter::Lanczos => "lanczos",
            ScaleFilter::Spline => "spline",
            ScaleFilter::Area => "area",
        }
    }

    /// Closest equivalent for CPU-side still image resizing.
    pub fn image_filter(self) -> image::imageops::FilterType {
        match self {
            ScaleFilter::Nearest => image::imageops::FilterType::Nearest,
            ScaleFilter::Bilinear | ScaleFilter::Area => image::imageops::FilterType::Triangle,
            ScaleFilter::Bicubic | ScaleFilter::Spline => image::imageops::FilterType::CatmullRom,
            ScaleFilter::Lanczos => image::imageops::FilterType::Lanczos3,
        }
    }
}

fn even(value: f32) -> u32 {
    ((value.round() as u32) & !1).max(2)
}

/// Compute where a source of `sw`x`sh` lands inside a `dw`x`dh` frame.
/// Returns the destination rectangle and whether the source must be cropped.
pub fn layout(fit: FitMode, sw: u32, sh: u32, dw: u32, dh: u32) -> (Rect, bool) {
    let dw = dw.max(2);
    let dh = dh.max(2);
    if sw == 0 || sh == 0 {
        return ((0, 0, dw, dh), false);
    }
    match fit {
        FitMode::Stretch => ((0, 0, dw, dh), false),
        FitMode::Cover => ((0, 0, dw, dh), true),
        FitMode::Contain => {
            let scale = (dw as f32 / sw as f32).min(dh as f32 / sh as f32);
            let w = even(sw as f32 * scale);
            let h = even(sh as f32 * scale);
            ((((dw - w) / 2) as i32, ((dh - h) / 2) as i32, w, h), false)
        }
    }
}

/// FFmpeg filter chain that produces a frame of exactly the destination rect.
pub fn scale_chain(
    fit: FitMode,
    sw: u32,
    sh: u32,
    dw: u32,
    dh: u32,
    filter: ScaleFilter,
) -> String {
    let (rect, crop) = layout(fit, sw, sh, dw, dh);
    let flags = filter.ffmpeg_flag();
    if crop {
        format!(
            "scale={}:{}:force_original_aspect_ratio=increase:flags={flags},crop={}:{}",
            dw.max(2),
            dh.max(2),
            dw.max(2),
            dh.max(2)
        )
    } else {
        format!("scale={}:{}:flags={flags}", rect.2, rect.3)
    }
}

/// Per-clip chroma key settings (green screen removal).
#[derive(Debug, Clone, Copy)]
pub struct Chroma {
    pub enabled: bool,
    pub key: [u8; 3],
    pub tolerance: f32,
    pub softness: f32,
}

impl Default for Chroma {
    fn default() -> Self {
        Self {
            enabled: false,
            key: [0, 177, 64],
            tolerance: 0.18,
            softness: 0.08,
        }
    }
}

impl Chroma {
    pub fn from_clip(clip: &Clip) -> Self {
        Self {
            enabled: clip.chroma_key,
            key: clip.key_color,
            tolerance: clip.key_tolerance.clamp(0.0, 1.0),
            softness: clip.key_softness.clamp(0.0, 1.0),
        }
    }

    /// Coverage of a source pixel: 0 where it matches the key colour, 1 where it
    /// is clearly something else.
    ///
    /// The distance is measured in YCbCr with the chroma axes dominating, so the
    /// key colour and its shadows are removed. Luma is part of the distance on
    /// purpose: hue alone would also erase everything that merely *shares* the
    /// key's hue (a grey wall against a black key, a skin tone against a warm
    /// key), which is what made keying wipe out unrelated parts of a picture.
    #[inline]
    fn alpha(&self, b: f32, g: f32, r: f32) -> f32 {
        if !self.enabled {
            return 1.0;
        }
        /// How much luma differences count against a hue match.
        const LUMA_WEIGHT: f32 = 0.35;
        let y = 0.299 * r + 0.587 * g + 0.114 * b;
        let cb = -0.168_736 * r - 0.331_264 * g + 0.5 * b + 128.0;
        let cr = 0.5 * r - 0.418_688 * g - 0.081_312 * b + 128.0;
        let (kb, kg, kr) = (self.key[2] as f32, self.key[1] as f32, self.key[0] as f32);
        let ky = 0.299 * kr + 0.587 * kg + 0.114 * kb;
        let kcb = -0.168_736 * kr - 0.331_264 * kg + 0.5 * kb + 128.0;
        let kcr = 0.5 * kr - 0.418_688 * kg - 0.081_312 * kb + 128.0;
        let dy = (y - ky) * LUMA_WEIGHT;
        let distance = (dy * dy + (cb - kcb).powi(2) + (cr - kcr).powi(2)).sqrt() / 128.0;
        let tol = self.tolerance.max(0.0);
        let soft = self.softness.max(1e-4);
        ((distance - tol) / soft).clamp(0.0, 1.0)
    }
}

/// Maps full-project coordinates into the cropped output frame.
#[derive(Clone, Copy)]
struct FrameView {
    full_w: u32,
    full_h: u32,
    crop_x: f32,
    crop_y: f32,
    scale_x: f32,
    scale_y: f32,
    out_w: u32,
    out_h: u32,
}

impl FrameView {
    fn new(project: &Project, out_w: u32, out_h: u32) -> Self {
        let (x, y, w, h) = project.crop_pixels();
        Self {
            full_w: project.width.max(2),
            full_h: project.height.max(2),
            crop_x: x as f32,
            crop_y: y as f32,
            scale_x: out_w as f32 / w.max(1) as f32,
            scale_y: out_h as f32 / h.max(1) as f32,
            out_w,
            out_h,
        }
    }

    #[cfg(test)]
    fn map_rect(self, rect: Rect) -> Rect {
        (
            ((rect.0 as f32 - self.crop_x) * self.scale_x).round() as i32,
            ((rect.1 as f32 - self.crop_y) * self.scale_y).round() as i32,
            (rect.2 as f32 * self.scale_x).round().max(1.0) as u32,
            (rect.3 as f32 * self.scale_y).round().max(1.0) as u32,
        )
    }

    fn visible(self, bounds: (f32, f32, f32, f32)) -> bool {
        let (x0, y0, x1, y1) = bounds;
        let x0 = (x0 - self.crop_x) * self.scale_x;
        let y0 = (y0 - self.crop_y) * self.scale_y;
        let x1 = (x1 - self.crop_x) * self.scale_x;
        let y1 = (y1 - self.crop_y) * self.scale_y;
        x1 > 0.0 && y1 > 0.0 && x0 < self.out_w as f32 && y0 < self.out_h as f32
    }
}

/// Pixels for one layer.
///
/// Stills are shared, immutable BGRA buffers. Frames come from a live decoder,
/// so they carry the buffer back to it when the last user lets go: during
/// playback the same two allocations cycle for the whole session.
#[derive(Clone)]
enum Pixels {
    Still(Arc<Vec<u8>>),
    Frame(Arc<VideoFrame>),
}

impl Pixels {
    fn bytes(&self) -> &[u8] {
        match self {
            Pixels::Still(data) => data.as_slice(),
            Pixels::Frame(frame) => frame.as_slice(),
        }
    }
}

struct Overlay {
    data: Pixels,
    sw: u32,
    sh: u32,
    rect: Rect,
    opacity: f32,
    opaque: bool,
    scale: f32,
    rotation: f32,
    offset_x: f32,
    offset_y: f32,
    skew: f32,
    morph_x: f32,
    morph_y: f32,
    blend: BlendMode,
    brightness: f32,
    contrast: f32,
    saturation: f32,
    chroma: Chroma,
}

/// Where a clip lands in the output frame, plus the FFmpeg chain that scales it
/// there. Computed once per clip per frame and shared by rendering, the decoder
/// spec and the prefetcher so they always agree.
struct LayerGeometry {
    rect: Rect,
    chain: String,
}

fn layer_geometry(clip: &Clip, view: FrameView, filter: ScaleFilter) -> LayerGeometry {
    let full_scaled_w = (view.full_w as f32 * view.scale_x).round().max(2.0) as u32 & !1;
    let full_scaled_h = (view.full_h as f32 * view.scale_y).round().max(2.0) as u32 & !1;
    // Use the exact layout the decoder will produce, then shift it by the crop
    // origin. This keeps the overlay rect and the decoded frame size in sync
    // even when `even()` rounding nudges the full frame by a pixel.
    let (scaled_rect, _crop) = layout(
        clip.fit,
        clip.source_width,
        clip.source_height,
        full_scaled_w,
        full_scaled_h,
    );
    LayerGeometry {
        rect: (
            (scaled_rect.0 as f32 - view.crop_x * view.scale_x).round() as i32,
            (scaled_rect.1 as f32 - view.crop_y * view.scale_y).round() as i32,
            scaled_rect.2,
            scaled_rect.3,
        ),
        chain: scale_chain(
            clip.fit,
            clip.source_width,
            clip.source_height,
            full_scaled_w,
            full_scaled_h,
            filter,
        ),
    }
}

/// A decoder positioned for a request that has not arrived yet: the next clip
/// in the timeline, or the start of the loop for a repeating clip.
///
/// Priming costs a process start, but it happens ahead of time on the decoder's
/// own thread. Swapping it in is free, which is what keeps clip boundaries and
/// loop wraps from stalling playback.
struct Standby {
    spec: StreamSpec,
    at: f64,
    stream: VideoStream,
}

/// How far ahead of a clip boundary or loop wrap the next decoder is primed.
const PREFETCH_LEAD: f64 = 0.5;

/// Loops at most this long are decoded as a looping source inside FFmpeg
/// (`-stream_loop -1`): one process, no seek at the wrap. Longer loops keep the
/// seek-based wrap, where restarting costs nothing relative to the loop itself.
const LOOP_INPUT_MAX: f64 = 3.0;

/// Loop period FFmpeg can repeat on its own for this clip, if any.
///
/// FFmpeg loops the *whole file*, so the clip's loop must be the file, and the
/// period must land exactly on an output frame: otherwise the decoder's frame
/// grid and the clip's loop drift apart and the animation would judder. When
/// these do not hold the wrap is served by a primed decoder instead.
fn loop_input_period(clip: &Clip, decode_fps: f32, file_duration: Option<f64>) -> Option<f64> {
    if !clip.repeat {
        return None;
    }
    let period = clip.source_duration;
    if !(0.05..=LOOP_INPUT_MAX).contains(&period) {
        return None;
    }
    let file = file_duration?;
    if (period - file).abs() > 0.05f64.max(period * 0.01) {
        return None;
    }
    let frames = period * decode_fps as f64;
    if frames < 2.0 || frames > 96.0 {
        // A very long loop would make a scrub inside it decode a whole loop, so
        // those keep the primed-decoder wrap instead. Fractional frame counts
        // are fine: looping the demuxer still avoids a process restart at every
        // wrap, which is what sped-up GIFs need.
        return None;
    }
    Some(period)
}

/// One video track's decoder.
///
/// The decoder itself lives on its own thread and streams the source from disk;
/// this type only remembers which stream it belongs to so a sequential render
/// keeps reading the same decoder instead of restarting it.
#[derive(Default)]
pub struct TrackDecoder {
    clip_id: Option<ClipId>,
    spec: Option<StreamSpec>,
    stream: Option<VideoStream>,
    standby: Option<Standby>,
    hw_disabled: bool,
}

impl TrackDecoder {
    /// Put the active decoder back in the pool.
    ///
    /// The spare is kept: it is primed for a clip that has not started yet, and
    /// a gap or a still between two video clips must not throw that away.
    fn release_stream(&mut self) {
        if let Some(stream) = self.stream.take() {
            decoder_pool().release(stream);
        }
        self.clip_id = None;
        self.spec = None;
    }

    /// Put both decoders back, for when this track stops rendering.
    fn release(&mut self) {
        self.release_stream();
        if let Some(standby) = self.standby.take() {
            decoder_pool().release(standby.stream);
        }
    }

    /// Drop the decoders entirely (used when hardware decoding turned out to be
    /// unusable for this stream, so it must not be handed out again).
    fn discard(&mut self) {
        self.stream = None;
        self.standby = None;
        self.clip_id = None;
        self.spec = None;
    }

    fn spec_for(
        &self,
        clip: &Clip,
        geometry: &LayerGeometry,
        fps: f32,
        hw: Option<&[String]>,
        file_duration: Option<f64>,
    ) -> StreamSpec {
        let speed = clip.speed() as f64;
        // Sample the source at `fps * speed` frames per second so one decoded
        // frame is consumed per timeline frame at the requested rate.
        let decode_fps = ((fps as f64 / speed.max(0.01)) as f32).clamp(1.0, 240.0);
        let decode_hw = if self.hw_disabled { None } else { hw };
        let spec = StreamSpec::new(
            &clip.path,
            geometry.rect.2,
            geometry.rect.3,
            &geometry.chain,
            decode_fps,
            decode_hw,
        );
        // A short looping clip (GIF, stinger, background) is looped by the
        // decoder itself, so its wrap never costs a process start.
        match loop_input_period(clip, decode_fps, file_duration) {
            Some(period) => spec.with_loop(period),
            None => spec,
        }
    }

    /// Take the primed decoder when it covers `target` and matches the spec.
    fn take_primed(&mut self, spec: &StreamSpec, target: f64) -> Option<VideoStream> {
        let standby = self.standby.as_ref()?;
        if &standby.spec != spec {
            return None;
        }
        if (standby.at - target).abs() > spec.step() * 2.0 {
            return None;
        }
        self.standby.take().map(|standby| standby.stream)
    }

    /// Make `stream` the active decoder and retire the previous one.
    ///
    /// A repeating clip keeps the outgoing decoder as the next standby, steered
    /// back to the loop start on its own thread (a seek is free here); a plain
    /// clip boundary hands it back to the pool.
    fn install(&mut self, clip: &Clip, spec: &StreamSpec, stream: VideoStream) {
        let outgoing = self.stream.replace(stream);
        self.spec = Some(spec.clone());
        self.clip_id = Some(clip.id);
        let Some(outgoing) = outgoing else {
            return;
        };
        if clip.repeat && spec.loop_ms.is_none() && outgoing.spec() == spec {
            let at = clip.loop_start();
            let mut outgoing = outgoing;
            let _ = outgoing.seek(at);
            let stale = self.standby.replace(Standby {
                spec: spec.clone(),
                at,
                stream: outgoing,
            });
            if let Some(stale) = stale {
                decoder_pool().release(stale.stream);
            }
        } else {
            decoder_pool().release(outgoing);
        }
    }

    /// Start a decoder for `spec` at `source_time`, falling back to software
    /// decoding when the hardware decoder cannot handle the stream.
    fn open_at(&mut self, clip: &Clip, spec: &StreamSpec, source_time: f64) -> Result<()> {
        match decoder_pool().acquire(spec, source_time) {
            Ok(stream) => {
                self.install(clip, spec, stream);
                Ok(())
            }
            Err(err) => {
                if !self.hw_disabled && !spec.hw.is_empty() {
                    // Hardware decode can be listed but unusable for this
                    // stream; fall back to software for the whole track.
                    self.hw_disabled = true;
                    let software = spec.without_hardware();
                    let stream = decoder_pool().acquire(&software, source_time)?;
                    self.install(clip, &software, stream);
                    Ok(())
                } else {
                    Err(err)
                }
            }
        }
    }

    /// Prime a decoder for `spec` at `at` without disturbing the active one.
    fn prime(&mut self, spec: StreamSpec, at: f64) {
        if let Some(standby) = &self.standby
            && standby.spec == spec
            && (standby.at - at).abs() <= spec.step() * 2.0
        {
            return;
        }
        // Steer the existing spare when the configuration matches; otherwise
        // hand it back and take another from the pool.
        if let Some(standby) = self.standby.take() {
            if standby.spec == spec {
                let mut stream = standby.stream;
                if !stream.can_serve(at) {
                    let _ = stream.seek(at);
                }
                self.standby = Some(Standby { spec, at, stream });
                return;
            }
            decoder_pool().release(standby.stream);
        }
        let Ok(mut stream) = decoder_pool().acquire(&spec, at) else {
            return;
        };
        if !stream.can_serve(at) {
            let _ = stream.seek(at);
        }
        self.standby = Some(Standby { spec, at, stream });
    }

    /// Prime a decoder for whatever this track shows next: the start of the loop
    /// for a repeating clip, or the first frame of the next clip.
    fn prefetch(
        &mut self,
        track: &Track,
        t: f64,
        view: FrameView,
        fps: f32,
        filter: ScaleFilter,
        hw: Option<&[String]>,
        assets: &AssetCache,
    ) {
        let showing = track.clip_at(t);
        let current = showing.filter(|clip| !clip.is_still());
        let speed = current.map(|clip| clip.speed() as f64).unwrap_or(1.0);
        let frame_seconds = 1.0 / fps.max(1.0) as f64;

        if let Some(current) = current
            && current.repeat
            && current.source_duration > 0.001
        {
            // A loop wrap restarts at its own start; prime that position shortly
            // before the wrap so the picture never stops. Decoders that loop the
            // file themselves need nothing here.
            let loop_start = current.loop_start();
            let elapsed = (t - current.start).max(0.0) * speed;
            let phase = (loop_start + elapsed).rem_euclid(current.source_duration);
            let left = (current.source_duration - phase) / speed.max(0.01);
            if left <= PREFETCH_LEAD && left >= 0.0 {
                let geometry = layer_geometry(current, view, filter);
                let file_duration = assets.get(&current.path).map(|asset| asset.media.duration);
                let spec = self.spec_for(current, &geometry, fps, hw, file_duration);
                if spec.loop_ms.is_none() {
                    self.prime(spec, loop_start);
                }
                return;
            }
            // Not near a wrap: fall through so the clip that follows this one is
            // still primed when it starts.
        }

        // The next clip on this track, primed at its first frame on the render
        // grid so the boundary hands over exactly what a fresh seek would show.
        // `anchor` is where the current material ends (or now, when the track is
        // empty and the next clip is about to start).
        let anchor = showing.map(|clip| clip.end()).unwrap_or(t);
        if anchor - t > PREFETCH_LEAD {
            return;
        }
        let Some(next) = track
            .clips
            .iter()
            .filter(|clip| clip.start >= anchor - 1e-9 && !clip.is_still())
            .min_by(|a, b| a.start.total_cmp(&b.start))
        else {
            return;
        };
        if next.start - t > PREFETCH_LEAD {
            return;
        }
        let frames_ahead = ((next.start - t) / frame_seconds).ceil().max(0.0);
        let first_render = t + frames_ahead * frame_seconds;
        let elapsed = (first_render - next.start).max(0.0);
        let geometry = layer_geometry(next, view, filter);
        let file_duration = assets.get(&next.path).map(|asset| asset.media.duration);
        let spec = self.spec_for(next, &geometry, fps, hw, file_duration);
        self.prime(spec, next.source_time(elapsed));
    }

    fn overlay_for(
        &mut self,
        clip: &Clip,
        t: f64,
        sample: TransformSample,
        view: FrameView,
        fps: f32,
        assets: &AssetCache,
        hw: Option<&[String]>,
        filter: ScaleFilter,
    ) -> Result<Option<Overlay>> {
        let geometry = layer_geometry(clip, view, filter);
        let rect = geometry.rect;

        if clip.is_still() {
            self.release_stream();
            let Some(img) = assets.still_fit(&clip.path, rect.2, rect.3, clip.fit, filter) else {
                return Ok(None);
            };
            return Ok(Some(Overlay {
                data: Pixels::Still(img.bgra.clone()),
                sw: img.width,
                sh: img.height,
                rect,
                opacity: sample.opacity,
                opaque: false,
                scale: sample.scale,
                rotation: sample.rotation,
                offset_x: sample.offset_x,
                offset_y: sample.offset_y,
                skew: sample.skew,
                morph_x: sample.morph_x,
                morph_y: sample.morph_y,
                blend: clip.blend,
                brightness: clip.brightness,
                contrast: clip.contrast,
                saturation: clip.saturation,
                chroma: Chroma::from_clip(clip),
            }));
        }

        let elapsed = (t - clip.start).max(0.0);
        let source_time = clip.source_time(elapsed);
        let file_duration = assets.get(&clip.path).map(|asset| asset.media.duration);
        let spec = self.spec_for(clip, &geometry, fps, hw, file_duration);

        // A sequential render keeps its decoder: the stream is already at the
        // right place and decoding forward is cheaper than any restart.
        let sequential = self.spec.as_ref() == Some(&spec)
            && self
                .stream
                .as_ref()
                .is_some_and(|s| s.can_serve(source_time));
        if !sequential {
            match self.take_primed(&spec, source_time) {
                // The decoder prepared for this moment costs nothing to adopt.
                Some(primed) => self.install(clip, &spec, primed),
                // Nothing primed: start one here (the pool may already have a
                // warm decoder for this stream).
                None => self.open_at(clip, &spec, source_time)?,
            }
        }

        let mut decoded = match self.stream.as_mut() {
            Some(stream) => stream.frame_at(source_time),
            None => Ok(None),
        };
        if decoded.is_err() && !self.hw_disabled && !spec.hw.is_empty() {
            // Hardware decoding is listed but this stream cannot use it.
            self.hw_disabled = true;
            self.discard();
            self.open_at(clip, &spec.without_hardware(), source_time)?;
            decoded = match self.stream.as_mut() {
                Some(stream) => stream.frame_at(source_time),
                None => Ok(None),
            };
        }
        let Some(frame) = decoded? else {
            return Ok(None);
        };

        Ok(Some(Overlay {
            data: Pixels::Frame(frame),
            sw: rect.2,
            sh: rect.3,
            rect,
            opacity: sample.opacity,
            opaque: true,
            scale: sample.scale,
            rotation: sample.rotation,
            offset_x: sample.offset_x,
            offset_y: sample.offset_y,
            skew: sample.skew,
            morph_x: sample.morph_x,
            morph_y: sample.morph_y,
            blend: clip.blend,
            brightness: clip.brightness,
            contrast: clip.contrast,
            saturation: clip.saturation,
            chroma: Chroma::from_clip(clip),
        }))
    }
}

/// Reusable, stateful renderer for one output resolution.
pub struct TimelineRenderer {
    pub width: u32,
    pub height: u32,
    pub scale_filter: ScaleFilter,
    decoders: Vec<TrackDecoder>,
}

impl TimelineRenderer {
    pub fn new(track_count: usize, width: u32, height: u32) -> Self {
        Self {
            width: width.max(2),
            height: height.max(2),
            scale_filter: ScaleFilter::Bilinear,
            decoders: (0..track_count).map(|_| TrackDecoder::default()).collect(),
        }
    }

    pub fn reset(&mut self) {
        for decoder in &mut self.decoders {
            decoder.release();
        }
    }

    pub fn set_size(&mut self, width: u32, height: u32) {
        if self.width != width || self.height != height {
            self.width = width.max(2);
            self.height = height.max(2);
            self.reset();
        }
    }

    pub fn render(
        &mut self,
        project: &Project,
        assets: &AssetCache,
        t: f64,
        hw: Option<&[String]>,
    ) -> Result<Vec<u8>> {
        self.render_reusing(project, assets, t, hw, None)
    }

    /// Render one frame, optionally adopting a recycled buffer of the right
    /// size. Export recycles the buffers the encoder is done with, which keeps
    /// a multi-megabyte allocation (and its zero fill) out of every frame.
    pub fn render_reusing(
        &mut self,
        project: &Project,
        assets: &AssetCache,
        t: f64,
        hw: Option<&[String]>,
        reuse: Option<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        let (w, h) = (self.width, self.height);
        let view = FrameView::new(project, w, h);
        let fps = project.fps.max(1.0);
        let filter = self.scale_filter;
        let any_solo = project.tracks.iter().any(|track| track.solo);
        let cull = project.cull_offscreen;
        let bg = project.background;
        let stride = (w as usize) * 4;
        let total = stride * h as usize;
        let mut frame = match reuse {
            Some(buffer) if buffer.len() == total && total > 0 => buffer,
            _ => vec![0u8; total],
        };
        // Every row is identical, so build one and copy it: a parallel memcpy
        // beats per-pixel stores in a path that runs for every preview frame.
        if total >= stride {
            let (first, rest) = frame.split_at_mut(stride);
            for pixel in first.chunks_exact_mut(4) {
                pixel[0] = bg[2];
                pixel[1] = bg[1];
                pixel[2] = bg[0];
                pixel[3] = project.background_alpha;
            }
            let template: &[u8] = first;
            rest.par_chunks_mut(stride)
                .for_each(|row| row.copy_from_slice(template));
        }

        if self.decoders.len() != project.tracks.len() {
            self.decoders = (0..project.tracks.len())
                .map(|_| TrackDecoder::default())
                .collect();
        }

        let overlays: Vec<Result<Option<Overlay>>> = self
            .decoders
            .par_iter_mut()
            .enumerate()
            .map(|(index, decoder)| {
                let Some(track) = project.tracks.get(index) else {
                    return Ok(None);
                };
                let allow =
                    track.kind == TrackKind::Video && !track.hidden && (!any_solo || track.solo);
                let clip = if allow { track.clip_at(t) } else { None };
                let Some(clip) = clip else {
                    decoder.release_stream();
                    return Ok(None);
                };
                // Layer fully outside the camera frame: skip the decode too.
                let sample = project.transform_for(clip, t);
                if cull
                    && !clip_screen_bounds(clip, sample, view.full_w, view.full_h)
                        .map(|bounds| view.visible(bounds))
                        .unwrap_or(false)
                {
                    decoder.release_stream();
                    return Ok(None);
                }
                decoder.overlay_for(clip, t, sample, view, fps, assets, hw, filter)
            })
            .collect();

        // Bottom track first: tracks are stored top-down, so iterate in reverse.
        for result in overlays.into_iter().rev() {
            if let Some(overlay) = result? {
                blit_transformed_full(
                    &mut frame,
                    w,
                    h,
                    overlay.data.bytes(),
                    overlay.sw,
                    overlay.sh,
                    overlay.rect,
                    overlay.opacity,
                    overlay.opaque,
                    overlay.scale,
                    overlay.rotation,
                    overlay.offset_x * w as f32,
                    overlay.offset_y * h as f32,
                    overlay.skew,
                    overlay.morph_x,
                    overlay.morph_y,
                    overlay.blend,
                    overlay.brightness,
                    overlay.contrast,
                    overlay.saturation,
                    overlay.chroma,
                );
            }
        }
        if let Some(region) = project.blur_at(t) {
            apply_viewport_blur(&mut frame, w, h, region, view);
        }
        // Prepare the decoders for whatever each track shows next. This is done
        // after the frame is composited and runs on the decoder threads, so a
        // clip boundary or a loop wrap no longer stalls when it arrives.
        for (track, decoder) in project.tracks.iter().zip(self.decoders.iter_mut()) {
            let allow =
                track.kind == TrackKind::Video && !track.hidden && (!any_solo || track.solo);
            if allow {
                decoder.prefetch(track, t, view, fps, filter, hw, assets);
            }
        }
        Ok(frame)
    }
}

/// Axis-aligned bounds of a clip after its fit, scale, rotation and offset.
fn clip_screen_bounds(
    clip: &Clip,
    sample: TransformSample,
    w: u32,
    h: u32,
) -> Option<(f32, f32, f32, f32)> {
    let (rect, _) = layout(clip.fit, clip.source_width, clip.source_height, w, h);
    let (rx, ry, rw, rh) = rect;
    if rw == 0 || rh == 0 {
        return None;
    }
    if sample.opacity <= 0.001 {
        return Some((0.0, 0.0, 0.0, 0.0));
    }
    let center_x = rx as f32 + rw as f32 * 0.5 + sample.offset_x * w as f32;
    let center_y = ry as f32 + rh as f32 * 0.5 + sample.offset_y * h as f32;
    let (sin, cos) = sample.rotation.to_radians().sin_cos();
    let skew_tan = sample.skew.to_radians().tan();
    let half_w = rw as f32 * sample.scale.max(0.0) * sample.morph_x.max(0.0) * 0.5;
    let half_h = rh as f32 * sample.scale.max(0.0) * sample.morph_y.max(0.0) * 0.5;
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    for (cx, cy) in [
        (-half_w, -half_h),
        (half_w, -half_h),
        (half_w, half_h),
        (-half_w, half_h),
    ] {
        let sx = cx + cy * skew_tan;
        let px = center_x + sx * cos - cy * sin;
        let py = center_y + sx * sin + cy * cos;
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    Some((min_x, min_y, max_x, max_y))
}

/// True when any part of the (transformed) clip lands inside the frame.
#[cfg(test)]
pub fn clip_on_screen(clip: &Clip, t: f64, w: u32, h: u32) -> bool {
    let sample = clip.transform_at((t - clip.start).max(0.0));
    match clip_screen_bounds(clip, sample, w, h) {
        Some((x0, y0, x1, y1)) => x1 > 0.0 && y1 > 0.0 && x0 < w as f32 && y0 < h as f32,
        None => false,
    }
}

/// Blend `src` into `dst` at `rect`, with bilinear scaling when needed.
#[allow(clippy::too_many_arguments)]
pub fn blit(
    dst: &mut [u8],
    dw: u32,
    dh: u32,
    src: &[u8],
    sw: u32,
    sh: u32,
    rect: Rect,
    opacity: f32,
    opaque: bool,
    blend_mode: BlendMode,
    brightness: f32,
    contrast: f32,
    saturation: f32,
    chroma: Chroma,
) {
    let (rx, ry, rw, rh) = rect;
    if rw == 0 || rh == 0 || sw == 0 || sh == 0 || opacity <= 0.001 {
        return;
    }
    let x0 = rx.max(0);
    let y0 = ry.max(0);
    let x1 = (rx + rw as i32).min(dw as i32);
    let y1 = (ry + rh as i32).min(dh as i32);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let visible_w = (x1 - x0) as usize;
    let stride = (dw as usize) * 4;
    let opacity = opacity.clamp(0.0, 1.0);
    let exact = rw == sw && rh == sh;

    // Per-pixel classification is decided once per call, not once per pixel.
    let plain = blend_mode == BlendMode::Normal
        && brightness.abs() < 1e-4
        && (contrast - 1.0).abs() < 1e-4
        && (saturation - 1.0).abs() < 1e-4;
    let chroma_on = chroma.enabled;

    // Straight copy path: unscaled, unkeyed, unmodified and fully opaque. This
    // is the common case for a full-frame layer, and it only needs a row copy
    // plus an opaque alpha fill instead of per-pixel float work.
    if exact && plain && !chroma_on && opaque && opacity >= 0.999 {
        let src_rows = sh as usize;
        let src_stride = sw as usize * 4;
        let src_x = (x0 - rx) as usize;
        let start_row = y0 as usize;
        let end_row = y1 as usize;
        dst.par_chunks_mut(stride)
            .enumerate()
            .skip(start_row)
            .take(end_row - start_row)
            .for_each(|(dy, row)| {
                let sy = (dy as i32 - ry).max(0) as usize;
                if sy >= src_rows {
                    return;
                }
                let dst_byte = x0 as usize * 4;
                let len = visible_w * 4;
                if dst_byte + len > row.len() {
                    return;
                }
                let src_byte = sy * src_stride + src_x * 4;
                if src_byte + len > src.len() {
                    return;
                }
                let pixels = &mut row[dst_byte..dst_byte + len];
                pixels.copy_from_slice(&src[src_byte..src_byte + len]);
                for pixel in pixels.chunks_exact_mut(4) {
                    pixel[3] = 255;
                }
            });
        return;
    }

    // Precompute horizontal source mapping once.
    let xmap: Vec<(usize, usize, f32)> = if exact {
        (0..visible_w)
            .map(|i| {
                let sx = ((x0 - rx) as usize + i).min(sw as usize - 1);
                (sx, sx, 0.0)
            })
            .collect()
    } else {
        (0..visible_w)
            .map(|i| {
                let u = (x0 - rx) as f32 + i as f32 + 0.5;
                let sx = (u / rw as f32) * sw as f32 - 0.5;
                let sx = sx.clamp(0.0, sw as f32 - 1.0);
                let sx0 = sx.floor() as usize;
                let sx1 = (sx0 + 1).min(sw as usize - 1);
                (sx0, sx1, sx - sx0 as f32)
            })
            .collect()
    };

    let start_row = y0 as usize;
    let end_row = y1 as usize;
    dst.par_chunks_mut(stride)
        .enumerate()
        .skip(start_row)
        .take(end_row - start_row)
        .for_each(|(dy, row)| {
            let dst_x_start = x0 as usize;
            let dst_pixels = row.len() / 4;
            // Vertical mapping.
            let (sy0, sy1, wy) = if exact {
                let sy = ((dy as i32 - ry) as usize).min(sh as usize - 1);
                (sy, sy, 0.0f32)
            } else {
                let v = (dy as f32 - ry as f32 + 0.5) / rh as f32;
                let sy = (v * sh as f32 - 0.5).clamp(0.0, sh as f32 - 1.0);
                let sy0 = sy.floor() as usize;
                let sy1 = (sy0 + 1).min(sh as usize - 1);
                (sy0, sy1, sy - sy0 as f32)
            };

            for (i, &(sx0, sx1, wx)) in xmap.iter().enumerate() {
                let dx = dst_x_start + i;
                // Horizontal bounds are already clipped, so this only guards a
                // short destination row.
                if dx >= dst_pixels {
                    break;
                }
                let out_idx = dx * 4;
                let (b, g, r, a) = if exact && sy0 == sy1 {
                    let idx = (sy0 * sw as usize + sx0) * 4;
                    if idx + 3 >= src.len() {
                        continue;
                    }
                    (
                        src[idx] as f32,
                        src[idx + 1] as f32,
                        src[idx + 2] as f32,
                        src[idx + 3] as f32,
                    )
                } else {
                    let i00 = (sy0 * sw as usize + sx0) * 4;
                    let i10 = (sy0 * sw as usize + sx1) * 4;
                    let i01 = (sy1 * sw as usize + sx0) * 4;
                    let i11 = (sy1 * sw as usize + sx1) * 4;
                    if i11 + 3 >= src.len() {
                        continue;
                    }
                    let mut out = [0.0f32; 4];
                    for c in 0..4 {
                        let top = src[i00 + c] as f32 * (1.0 - wx) + src[i10 + c] as f32 * wx;
                        let bottom = src[i01 + c] as f32 * (1.0 - wx) + src[i11 + c] as f32 * wx;
                        out[c] = top * (1.0 - wy) + bottom * wy;
                    }
                    (out[0], out[1], out[2], out[3])
                };

                let keyed = if chroma_on {
                    chroma.alpha(b, g, r)
                } else {
                    1.0
                };
                let src_alpha = if opaque { 1.0 } else { a / 255.0 };
                let alpha = src_alpha * opacity * keyed;
                if alpha <= 0.001 {
                    continue;
                }
                if alpha >= 0.999 && plain {
                    row[out_idx] = b as u8;
                    row[out_idx + 1] = g as u8;
                    row[out_idx + 2] = r as u8;
                    row[out_idx + 3] = 255;
                    continue;
                }
                let (b, g, r) = apply_effects(b, g, r, brightness, contrast, saturation);
                composite_pixel(row, out_idx, b, g, r, alpha, blend_mode);
            }
        });
}

/// Compatibility wrapper for the original uniform transform path.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)]
pub fn blit_transformed(
    dst: &mut [u8],
    dw: u32,
    dh: u32,
    src: &[u8],
    sw: u32,
    sh: u32,
    rect: Rect,
    opacity: f32,
    opaque: bool,
    scale: f32,
    rotation: f32,
    offset_x: f32,
    offset_y: f32,
    blend_mode: BlendMode,
    brightness: f32,
    contrast: f32,
    saturation: f32,
    chroma: Chroma,
) {
    blit_transformed_full(
        dst, dw, dh, src, sw, sh, rect, opacity, opaque, scale, rotation, offset_x, offset_y, 0.0,
        1.0, 1.0, blend_mode, brightness, contrast, saturation, chroma,
    );
}

/// Draw a source frame into `rect` with scale, rotation, offset, shear and
/// non-uniform morph scales. Falls back to the fast blit for identity.
#[allow(clippy::too_many_arguments)]
pub fn blit_transformed_full(
    dst: &mut [u8],
    dw: u32,
    dh: u32,
    src: &[u8],
    sw: u32,
    sh: u32,
    rect: Rect,
    opacity: f32,
    opaque: bool,
    scale: f32,
    rotation: f32,
    offset_x: f32,
    offset_y: f32,
    skew: f32,
    morph_x: f32,
    morph_y: f32,
    blend_mode: BlendMode,
    brightness: f32,
    contrast: f32,
    saturation: f32,
    chroma: Chroma,
) {
    let identity = (scale - 1.0).abs() < 1e-3
        && rotation.abs() < 0.01
        && offset_x.abs() < 0.01
        && offset_y.abs() < 0.01
        && skew.abs() < 0.01
        && (morph_x - 1.0).abs() < 1e-3
        && (morph_y - 1.0).abs() < 1e-3;
    if identity {
        blit(
            dst, dw, dh, src, sw, sh, rect, opacity, opaque, blend_mode, brightness, contrast,
            saturation, chroma,
        );
        return;
    }
    if sw == 0
        || sh == 0
        || rect.2 == 0
        || rect.3 == 0
        || scale <= 0.0
        || morph_x <= 0.0
        || morph_y <= 0.0
        || opacity <= 0.001
    {
        return;
    }
    let (rx, ry, rw, rh) = rect;
    let center_x = rx as f32 + rw as f32 * 0.5 + offset_x;
    let center_y = ry as f32 + rh as f32 * 0.5 + offset_y;
    let theta = rotation.to_radians();
    let cos = theta.cos();
    let sin = theta.sin();
    let skew_tan = skew.to_radians().tan();
    let half_w = rw as f32 * scale * morph_x * 0.5;
    let half_h = rh as f32 * scale * morph_y * 0.5;

    // Bounding box of the morphed, skewed and rotated rect.
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    for (cx, cy) in [
        (-half_w, -half_h),
        (half_w, -half_h),
        (half_w, half_h),
        (-half_w, half_h),
    ] {
        let sx = cx + cy * skew_tan;
        let px = center_x + sx * cos - cy * sin;
        let py = center_y + sx * sin + cy * cos;
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    let x0 = (min_x.floor().max(0.0) as i32).min(dw as i32);
    let y0 = (min_y.floor().max(0.0) as i32).min(dh as i32);
    let x1 = (max_x.ceil().min(dw as f32) as i32).max(0);
    let y1 = (max_y.ceil().min(dh as f32) as i32).max(0);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = dw as usize * 4;
    let opacity = opacity.clamp(0.0, 1.0);
    let inv_scale_x = 1.0 / (scale * morph_x);
    let inv_scale_y = 1.0 / (scale * morph_y);
    // Decided once per call rather than once per pixel.
    let plain = blend_mode == BlendMode::Normal
        && brightness.abs() < 1e-4
        && (contrast - 1.0).abs() < 1e-4
        && (saturation - 1.0).abs() < 1e-4;
    let chroma_on = chroma.enabled;

    dst.par_chunks_mut(stride)
        .enumerate()
        .skip(y0 as usize)
        .take((y1 - y0) as usize)
        .for_each(|(dy, row)| {
            let py = dy as f32 + 0.5;
            for dx in x0..x1 {
                let px = dx as f32 + 0.5;
                let ox = px - center_x;
                let oy = py - center_y;
                // Inverse rotation, then undo the shear.
                let rotated_x = ox * cos + oy * sin;
                let ly = -ox * sin + oy * cos;
                let sx = rotated_x - ly * skew_tan;
                let u = sx * inv_scale_x + rw as f32 * 0.5;
                let v = ly * inv_scale_y + rh as f32 * 0.5;
                if u < 0.0 || v < 0.0 || u >= rw as f32 || v >= rh as f32 {
                    continue;
                }
                let sx = (u / rw as f32) * sw as f32 - 0.5;
                let sy = (v / rh as f32) * sh as f32 - 0.5;
                let sx0 = sx.clamp(0.0, sw as f32 - 1.0);
                let sy0 = sy.clamp(0.0, sh as f32 - 1.0);
                let ix0 = sx0.floor() as usize;
                let iy0 = sy0.floor() as usize;
                let ix1 = (ix0 + 1).min(sw as usize - 1);
                let iy1 = (iy0 + 1).min(sh as usize - 1);
                let fx = sx0 - ix0 as f32;
                let fy = sy0 - iy0 as f32;
                let i00 = (iy0 * sw as usize + ix0) * 4;
                let i10 = (iy0 * sw as usize + ix1) * 4;
                let i01 = (iy1 * sw as usize + ix0) * 4;
                let i11 = (iy1 * sw as usize + ix1) * 4;
                if i11 + 3 >= src.len() {
                    continue;
                }
                let mut sample = [0.0f32; 4];
                for c in 0..4 {
                    let top = src[i00 + c] as f32 * (1.0 - fx) + src[i10 + c] as f32 * fx;
                    let bottom = src[i01 + c] as f32 * (1.0 - fx) + src[i11 + c] as f32 * fx;
                    sample[c] = top * (1.0 - fy) + bottom * fy;
                }
                let keyed = if chroma_on {
                    chroma.alpha(sample[0], sample[1], sample[2])
                } else {
                    1.0
                };
                let alpha = if opaque {
                    opacity * keyed
                } else {
                    (sample[3] / 255.0) * opacity * keyed
                };
                if alpha <= 0.001 {
                    continue;
                }
                let out = dx as usize * 4;
                if alpha >= 0.999 && plain {
                    row[out] = sample[0] as u8;
                    row[out + 1] = sample[1] as u8;
                    row[out + 2] = sample[2] as u8;
                    row[out + 3] = 255;
                    continue;
                }
                let (b, g, r) = apply_effects(
                    sample[0], sample[1], sample[2], brightness, contrast, saturation,
                );
                composite_pixel(row, out, b, g, r, alpha, blend_mode);
            }
        });
}

/// Blur a post-composite mask. Coordinates are authored in full-project space
/// and mapped through the same crop/scale view as the video layers, so preview
/// and export use identical geometry.
fn apply_viewport_blur(
    frame: &mut [u8],
    width: u32,
    height: u32,
    region: BlurRegion,
    view: FrameView,
) {
    if width < 2 || height < 2 {
        return;
    }
    let region = region.clamped();
    let x0 = ((region.x * view.full_w as f32 - view.crop_x) * view.scale_x)
        .floor()
        .max(0.0) as i32;
    let y0 = ((region.y * view.full_h as f32 - view.crop_y) * view.scale_y)
        .floor()
        .max(0.0) as i32;
    let x1 = (((region.x + region.w) * view.full_w as f32 - view.crop_x) * view.scale_x)
        .ceil()
        .min(width as f32) as i32;
    let y1 = (((region.y + region.h) * view.full_h as f32 - view.crop_y) * view.scale_y)
        .ceil()
        .min(height as f32) as i32;
    if x0 >= x1 || y0 >= y1 || x1 <= 0 || y1 <= 0 || x0 >= width as i32 || y0 >= height as i32 {
        return;
    }
    let rect = (x0 as u32, y0 as u32, x1 as u32, y1 as u32);
    // Kernel sizes are authored in project pixels. Scale them for a smaller
    // preview while retaining an odd, symmetric kernel.
    let kernel_x = ((region.kernel as f32 * view.scale_x).round() as u32).clamp(3, 99) | 1;
    let kernel_y = ((region.kernel as f32 * view.scale_y).round() as u32).clamp(3, 99) | 1;
    let blurred = match region.kind {
        BlurType::Box => box_blur(frame, width, height, rect, kernel_x, kernel_y),
        BlurType::Gaussian => gaussian_blur(frame, width, height, rect, kernel_x, kernel_y),
    };
    let stride = width as usize * 4;
    let rw = (x1 - x0) as f32;
    let rh = (y1 - y0) as f32;
    let shape = region.shape;
    // Mask geometry is per-row or per-mask, not per-pixel.
    let half_w = (rw * 0.5).max(0.5);
    let half_h = (rh * 0.5).max(0.5);
    let center_x = x0 as f32 + rw * 0.5;
    let center_y = y0 as f32 + rh * 0.5;
    let feather = rw.min(rh) * 0.5;
    frame
        .par_chunks_mut(stride)
        .enumerate()
        .skip(y0 as usize)
        .take((y1 - y0) as usize)
        .for_each(|(y, row)| {
            let ny = (y as f32 + 0.5 - center_y) / half_h;
            for x in x0..x1 {
                let coverage = match shape {
                    BlurShape::Rectangle => 1.0,
                    BlurShape::Ellipse => {
                        let nx = (x as f32 + 0.5 - center_x) / half_w;
                        let distance = (nx * nx + ny * ny).sqrt();
                        // Approximately one pixel of antialiasing at the edge.
                        ((1.0 - distance) * feather + 0.5).clamp(0.0, 1.0)
                    }
                };
                if coverage <= 0.0 {
                    continue;
                }
                let index = (y as usize * width as usize + x as usize) * 4;
                for channel in 0..4 {
                    let original = row[x as usize * 4 + channel] as f32;
                    let value = blurred[index + channel] as f32;
                    row[x as usize * 4 + channel] =
                        (original + (value - original) * coverage).round() as u8;
                }
            }
        });
}

/// Separable box blur with prefix sums, restricted to the mask and the pixels
/// its kernel can sample. Edge kernels are truncated and renormalised.
fn box_blur(
    source: &[u8],
    width: u32,
    height: u32,
    rect: (u32, u32, u32, u32),
    kernel_x: u32,
    kernel_y: u32,
) -> Vec<u8> {
    let mut output = source.to_vec();
    box_blur_into(source, &mut output, width, height, rect, kernel_x, kernel_y);
    output
}

/// In-place variant used by the multi-pass Gaussian approximation. Scratch
/// rows are restricted to the mask plus its kernel halo, and the horizontal
/// pass keeps one row at a time, so memory stays proportional to the mask.
fn box_blur_into(
    source: &[u8],
    output: &mut [u8],
    width: u32,
    height: u32,
    rect: (u32, u32, u32, u32),
    kernel_x: u32,
    kernel_y: u32,
) {
    let (x0, y0, x1, y1) = rect;
    let (rx, ry) = ((kernel_x / 2) as i32, (kernel_y / 2) as i32);
    // Vertical output needs x +- rx, horizontal output with those columns
    // samples a further rx, and the vertical source rows a further ry.
    let vx0 = (x0 as i32 - rx).max(0) as u32;
    let vx1 = (x1 as i32 + rx).min(width as i32) as u32;
    let vy0 = (y0 as i32 - ry).max(0) as u32;
    let vy1 = (y1 as i32 + ry).min(height as i32) as u32;
    let hy0 = (vy0 as i32 - ry).max(0) as u32;
    let hy1 = (vy1 as i32 + ry).min(height as i32) as u32;
    if vx0 >= vx1 || vy0 >= vy1 || hy0 >= hy1 {
        return;
    }
    let stride = width as usize * 4;
    let row_w = width as usize;
    let hh = (hy1 - hy0) as usize;

    let mut temp = vec![0u8; row_w * hh * 4];
    // The prefix sum only has to cover the columns the horizontal kernel can
    // reach, not the whole row: a small mask on a wide frame used to scan every
    // pixel of every row in its halo.
    let sum_lo = (vx0 as i32 - rx).max(0) as usize;
    let sum_hi = ((vx1 as i32 + rx).max(0) as usize).min(row_w);
    if sum_lo >= sum_hi {
        return;
    }
    let sum_len = sum_hi - sum_lo;
    // One prefix-sum scratch row per worker, reused across rows: allocating it
    // per row made the horizontal pass an allocator benchmark.
    temp.par_chunks_mut(row_w * 4).enumerate().for_each_init(
        || vec![[0u32; 4]; sum_len + 1],
        |prefix, (row, out_row)| {
            let y = hy0 as usize + row;
            let src_row = &source[y * stride..(y + 1) * stride];
            let mut running = [0u32; 4];
            prefix[0] = running;
            for (i, slot) in prefix[1..].iter_mut().enumerate() {
                let base = (sum_lo + i) * 4;
                running[0] += src_row[base] as u32;
                running[1] += src_row[base + 1] as u32;
                running[2] += src_row[base + 2] as u32;
                running[3] += src_row[base + 3] as u32;
                *slot = running;
            }
            for x in vx0..vx1 {
                let left = (x as i32 - rx).max(0) as usize;
                let right = (x as i32 + rx).min(width as i32 - 1) as usize;
                let count = (right - left + 1) as u32;
                let out = x as usize * 4;
                let lo = prefix[left - sum_lo];
                let hi = prefix[right + 1 - sum_lo];
                for channel in 0..4 {
                    out_row[out + channel] = ((hi[channel] - lo[channel]) / count) as u8;
                }
            }
        },
    );

    let mask_w = (vx1 - vx0) as usize;
    let mask_h = (vy1 - vy0) as usize;
    let column_stride = mask_h * 4;
    let mut columns = vec![0u8; mask_w * column_stride];
    columns
        .par_chunks_mut(column_stride)
        .enumerate()
        .for_each(|(column, out_column)| {
            let x = vx0 as usize + column;
            let top = (vy0 as i32 - ry).max(0) as usize;
            let bottom = (vy0 as i32 + ry).min(height as i32 - 1) as usize;
            let mut sum = [0u32; 4];
            for y in top..=bottom {
                let input = ((y - hy0 as usize) * row_w + x) * 4;
                for channel in 0..4 {
                    sum[channel] += temp[input + channel] as u32;
                }
            }
            let mut previous_bottom = bottom;
            let mut count = (bottom - top + 1) as u32;
            for channel in 0..4 {
                out_column[channel] = (sum[channel] / count) as u8;
            }
            for row in 1..mask_h {
                let y = vy0 as usize + row;
                let previous_y = y - 1;
                if previous_y as i32 >= ry {
                    let remove_y = (previous_y as i32 - ry) as usize;
                    let input = ((remove_y - hy0 as usize) * row_w + x) * 4;
                    for channel in 0..4 {
                        sum[channel] -= temp[input + channel] as u32;
                    }
                }
                let next_bottom = (y as i32 + ry).min(height as i32 - 1) as usize;
                if next_bottom > previous_bottom {
                    for add_y in previous_bottom + 1..=next_bottom {
                        let input = ((add_y - hy0 as usize) * row_w + x) * 4;
                        for channel in 0..4 {
                            sum[channel] += temp[input + channel] as u32;
                        }
                    }
                }
                previous_bottom = next_bottom;
                let next_top = (y as i32 - ry).max(0) as usize;
                count = (next_bottom - next_top + 1) as u32;
                for channel in 0..4 {
                    out_column[row * 4 + channel] = (sum[channel] / count) as u8;
                }
            }
        });
    output
        .par_chunks_mut(stride)
        .enumerate()
        .skip(vy0 as usize)
        .take(mask_h)
        .for_each(|(y, out_row)| {
            for x in vx0..vx1 {
                let column = (x - vx0) as usize;
                let input = (column * mask_h + (y - vy0 as usize)) * 4;
                let out = x as usize * 4;
                out_row[out..out + 4].copy_from_slice(&columns[input..input + 4]);
            }
        });
}

/// Gaussian blur approximated by three box passes. Three separable box
/// blurs converge closely on a true Gaussian while staying O(1) per pixel, so
/// large kernels (up to 99) remain practical during playback.
fn gaussian_blur(
    source: &[u8],
    width: u32,
    height: u32,
    rect: (u32, u32, u32, u32),
    kernel_x: u32,
    kernel_y: u32,
) -> Vec<u8> {
    let box_for = |kernel: u32| {
        let radius = (kernel / 6).max(1);
        (radius * 2 + 1).min(kernel.max(3))
    };
    let (box_x, box_y) = (box_for(kernel_x), box_for(kernel_y));
    let mut first = source.to_vec();
    let mut second = source.to_vec();
    box_blur_into(source, &mut first, width, height, rect, box_x, box_y);
    box_blur_into(&first, &mut second, width, height, rect, box_x, box_y);
    box_blur_into(&second, &mut first, width, height, rect, box_x, box_y);
    first
}

/// Brightness / contrast / saturation, operating on 0..255 channel values.
fn apply_effects(
    b: f32,
    g: f32,
    r: f32,
    brightness: f32,
    contrast: f32,
    saturation: f32,
) -> (f32, f32, f32) {
    let mut r = r;
    let mut g = g;
    let mut b = b;
    if brightness.abs() > 1e-4 {
        let offset = brightness * 128.0;
        r += offset;
        g += offset;
        b += offset;
    }
    if (contrast - 1.0).abs() > 1e-4 {
        r = (r - 128.0) * contrast + 128.0;
        g = (g - 128.0) * contrast + 128.0;
        b = (b - 128.0) * contrast + 128.0;
    }
    if (saturation - 1.0).abs() > 1e-4 {
        let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        r = luma + (r - luma) * saturation;
        g = luma + (g - luma) * saturation;
        b = luma + (b - luma) * saturation;
    }
    (
        b.clamp(0.0, 255.0),
        g.clamp(0.0, 255.0),
        r.clamp(0.0, 255.0),
    )
}

fn blend_channel(mode: BlendMode, dst: f32, src: f32) -> f32 {
    let d = dst / 255.0;
    let s = src / 255.0;
    let value = match mode {
        BlendMode::Normal => s,
        BlendMode::Add => (d + s).min(1.0),
        BlendMode::Screen => 1.0 - (1.0 - d) * (1.0 - s),
        BlendMode::Multiply => d * s,
        BlendMode::Overlay => {
            if d < 0.5 {
                2.0 * d * s
            } else {
                1.0 - 2.0 * (1.0 - d) * (1.0 - s)
            }
        }
        BlendMode::Darken => d.min(s),
        BlendMode::Lighten => d.max(s),
    };
    (value * 255.0).clamp(0.0, 255.0)
}

#[allow(clippy::too_many_arguments)]
fn composite_pixel(
    row: &mut [u8],
    out: usize,
    b: f32,
    g: f32,
    r: f32,
    alpha: f32,
    mode: BlendMode,
) {
    if out + 3 >= row.len() {
        return;
    }
    if mode == BlendMode::Normal && alpha >= 0.999 {
        row[out] = b as u8;
        row[out + 1] = g as u8;
        row[out + 2] = r as u8;
        row[out + 3] = 255;
        return;
    }
    let dst_b = row[out] as f32;
    let dst_g = row[out + 1] as f32;
    let dst_r = row[out + 2] as f32;
    let dst_a = row[out + 3] as f32 / 255.0;
    let blend_b = blend_channel(mode, dst_b, b);
    let blend_g = blend_channel(mode, dst_g, g);
    let blend_r = blend_channel(mode, dst_r, r);
    let out_a = alpha + dst_a * (1.0 - alpha);
    if out_a <= 0.0001 {
        row[out + 3] = 0;
        return;
    }
    // Composite in straight alpha so keyed regions stay transparent.
    row[out] = ((blend_b * alpha + dst_b * dst_a * (1.0 - alpha)) / out_a).clamp(0.0, 255.0) as u8;
    row[out + 1] =
        ((blend_g * alpha + dst_g * dst_a * (1.0 - alpha)) / out_a).clamp(0.0, 255.0) as u8;
    row[out + 2] =
        ((blend_r * alpha + dst_r * dst_a * (1.0 - alpha)) / out_a).clamp(0.0, 255.0) as u8;
    row[out + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::MediaKind;
    use std::path::PathBuf;

    fn clip(scale: f32, offset_x: f32, opacity: f32) -> Clip {
        Clip {
            id: 1,
            path: PathBuf::new(),
            name: String::new(),
            kind: MediaKind::Video,
            start: 0.0,
            duration: 10.0,
            source_in: 0.0,
            speed: 1.0,
            opacity,
            gain: 1.0,
            fit: FitMode::Contain,
            repeat: false,
            scale,
            rotation: 0.0,
            offset_x,
            offset_y: 0.0,
            skew: 0.0,
            morph_x: 1.0,
            morph_y: 1.0,
            keys: Vec::new(),
            key_ease: crate::model::EaseType::default(),
            key_sync: None,
            hidden_synced: Vec::new(),
            motion: None,
            pin: None,
            blend: BlendMode::Normal,
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            chroma_key: false,
            key_color: [0, 177, 64],
            key_tolerance: 0.18,
            key_softness: 0.08,
            source_duration: 10.0,
            has_audio: false,
            source_width: 100,
            source_height: 100,
            source_fps: 30.0,
        }
    }

    #[test]
    fn crop_view_maps_project_space_to_output() {
        let mut project = Project::new("crop");
        project.set_crop_pixels(100, 50, 400, 300);
        let view = FrameView::new(&project, 800, 600);
        // The crop itself maps to the full output frame.
        assert_eq!(view.map_rect((100, 50, 400, 300)), (0, 0, 800, 600));
        // A layer at the top-left is partly outside the crop.
        let rect = view.map_rect((0, 0, 100, 100));
        assert!(rect.0 < 0);
        assert!(rect.1 < 0);
        assert!(view.visible((0.0, 0.0, 150.0, 150.0)));
        assert!(!view.visible((0.0, 0.0, 10.0, 10.0)));
    }

    #[test]
    fn chroma_key_removes_the_key_colour() {
        let key = Chroma {
            enabled: true,
            key: [0, 177, 64],
            tolerance: 0.18,
            softness: 0.08,
        };
        // Key colour is fully transparent (alpha takes b, g, r).
        assert!(key.alpha(64.0, 177.0, 0.0) < 0.05);
        // A clearly different colour stays opaque.
        assert!(key.alpha(200.0, 40.0, 30.0) > 0.95);
        // Disabled keys leave everything untouched.
        let off = Chroma {
            enabled: false,
            ..key
        };
        assert_eq!(off.alpha(64.0, 177.0, 0.0), 1.0);
    }

    #[test]
    fn chroma_key_does_not_erase_unrelated_content() {
        let green = Chroma {
            enabled: true,
            key: [0, 177, 64],
            tolerance: 0.18,
            softness: 0.08,
        };
        // The key colour itself is fully transparent (alpha takes b, g, r).
        assert!(green.alpha(64.0, 177.0, 0.0) < 0.05);
        // A shadow on the screen keeps the same hue and should still key out.
        assert!(green.alpha(51.0, 142.0, 0.0) < 0.5);
        // Everything else stays: white, a skin tone, and a blue sky.
        assert!(green.alpha(255.0, 255.0, 255.0) > 0.95);
        assert!(green.alpha(180.0, 200.0, 230.0) > 0.95);
        assert!(green.alpha(200.0, 40.0, 30.0) > 0.95);
        // Keying a black background must not erase the whole dark half of the
        // frame: only genuinely dark pixels go.
        let black = Chroma {
            enabled: true,
            key: [0, 0, 0],
            tolerance: 0.18,
            softness: 0.08,
        };
        assert!(
            black.alpha(8.0, 8.0, 8.0) < 0.2,
            "a black background should key"
        );
        assert!(
            black.alpha(120.0, 120.0, 120.0) > 0.9,
            "mid grey must survive keying black"
        );
        assert!(black.alpha(240.0, 240.0, 240.0) > 0.99);
    }

    #[test]
    fn alpha_background_composites_transparency() {
        // Transparent destination stays transparent when nothing is drawn.
        let mut row = vec![0u8, 0, 0, 0];
        composite_pixel(&mut row, 0, 200.0, 40.0, 30.0, 1.0, BlendMode::Normal);
        assert_eq!(row[3], 255);
        // Half-opacity over transparent keeps a 50% alpha.
        let mut row = vec![0u8, 0, 0, 0];
        composite_pixel(&mut row, 0, 200.0, 40.0, 30.0, 0.5, BlendMode::Normal);
        assert!((row[3] as i32 - 128).abs() <= 2);
    }

    #[test]
    fn recycled_frame_buffer_is_fully_rewritten() {
        // An empty project renders as pure background, so a recycled buffer that
        // still holds the previous frame would show up immediately. Export hands
        // buffers back to the renderer, so this must never happen.
        let project = {
            let mut project = Project::new("recycle");
            project.background = [10, 20, 30];
            project.background_alpha = 128;
            project
        };
        let assets = AssetCache::new();
        let (w, h) = (64u32, 32u32);
        let mut renderer = TimelineRenderer::new(project.tracks.len(), w, h);
        let fresh = renderer.render(&project, &assets, 0.0, None).unwrap();
        let dirty = vec![0xABu8; (w * h * 4) as usize];
        let recycled = renderer
            .render_reusing(&project, &assets, 0.0, None, Some(dirty))
            .unwrap();
        assert_eq!(fresh, recycled);
        // A wrongly sized buffer is ignored rather than trusted.
        let short = renderer
            .render_reusing(&project, &assets, 0.0, None, Some(vec![0u8; 16]))
            .unwrap();
        assert_eq!(fresh, short);
    }

    #[test]
    fn culls_layers_outside_the_camera() {
        // Centred layer covers the frame.
        assert!(clip_on_screen(&clip(1.0, 0.0, 1.0), 1.0, 100, 100));
        // Pushed past the right edge: nothing of it remains in frame.
        assert!(!clip_on_screen(&clip(1.0, 1.5, 1.0), 1.0, 100, 100));
        // Partially visible still renders.
        assert!(clip_on_screen(&clip(1.0, 0.6, 1.0), 1.0, 100, 100));
        // Scaled down and offset far away is culled.
        assert!(!clip_on_screen(&clip(0.2, 1.0, 1.0), 1.0, 100, 100));
        // Fully transparent layers are skipped too.
        assert!(!clip_on_screen(&clip(1.0, 0.0, 0.0), 1.0, 100, 100));
    }

    #[test]
    fn viewport_blur_changes_only_the_drawn_mask() {
        let project = Project::new("blur");
        let view = FrameView::new(&project, 12, 12);
        for kind in BlurType::ALL.iter().copied() {
            let mut frame = vec![40u8; 12 * 12 * 4];
            for pixel in frame.chunks_exact_mut(4) {
                pixel[3] = 255;
            }
            for y in 0..12 {
                let index = (y * 12 + 6) * 4;
                frame[index..index + 3].fill(255);
            }
            apply_viewport_blur(
                &mut frame,
                12,
                12,
                BlurRegion {
                    x: 0.25,
                    y: 0.0,
                    w: 0.5,
                    h: 1.0,
                    kind,
                    kernel: 3,
                    shape: BlurShape::Rectangle,
                },
                view,
            );
            let outside = (6 * 12 + 1) * 4;
            let centre = (6 * 12 + 6) * 4;
            assert_eq!(frame[outside], 40, "{kind:?} escaped its mask");
            assert!(
                frame[centre] > 40 && frame[centre] < 255,
                "{kind:?} did not blur"
            );
            assert_eq!(frame[centre + 3], 255);
        }
    }

    #[test]
    fn ellipse_blur_preserves_corners() {
        let project = Project::new("ellipse");
        let view = FrameView::new(&project, 12, 12);
        let mut frame = vec![0u8; 12 * 12 * 4];
        for (index, pixel) in frame.chunks_exact_mut(4).enumerate() {
            pixel[0] = if index % 12 == 6 { 255 } else { 20 };
            pixel[3] = 255;
        }
        let original = frame.clone();
        apply_viewport_blur(
            &mut frame,
            12,
            12,
            BlurRegion {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0,
                kernel: 5,
                shape: BlurShape::Ellipse,
                ..BlurRegion::default()
            },
            view,
        );
        assert_eq!(frame[0], original[0]);
        let centre = (6 * 12 + 6) * 4;
        assert!(frame[centre] < original[centre]);
    }

    /// A tiny project with one video clip, backed by a generated source file.
    fn video_project(name: &str) -> Option<(Project, AssetCache)> {
        let path = crate::ff::test_source(name, 4, 25)?;
        let media = crate::media::MediaAsset {
            path,
            name: name.to_string(),
            kind: MediaKind::Video,
            duration: 4.0,
            width: 160,
            height: 96,
            fps: 25.0,
            has_video: true,
            has_audio: false,
            sample_rate: 48_000,
            channels: 2,
            video_codec: "mpeg4".to_string(),
            audio_codec: String::new(),
            bitrate: 0,
        };
        let mut project = Project::new("scrubbing");
        project.width = 320;
        project.height = 192;
        project.fps = 25.0;
        let clip = Clip::from_asset(11, &media, 0.0, 4.0);
        let track = project
            .tracks
            .iter_mut()
            .find(|track| track.kind == TrackKind::Video)
            .expect("a video track");
        track.clips.push(clip);
        let assets = AssetCache::new();
        assets.insert(crate::assets::Asset {
            media,
            thumb: None,
            filmstrip: Vec::new(),
        });
        Some((project, assets))
    }

    #[test]
    fn scrubbing_a_reused_renderer_matches_a_fresh_decode() {
        // The preview worker keeps one renderer and asks it for frames out of
        // order while the user scrubs. Every frame must be identical to what a
        // renderer that never saw the earlier frames produces: the decoders must
        // never drift, hold a stale frame or mix up positions.
        let Some((project, assets)) = video_project("scrub") else {
            return;
        };
        let (w, h) = (160u32, 96u32);
        let mut reused = TimelineRenderer::new(project.tracks.len(), w, h);
        let times = [
            0.0, 0.04, 0.08, 1.0, 1.04, 0.52, 0.0, 2.4, 2.36, 3.8, 1.6, 1.6,
        ];
        for t in times {
            let stateful = reused.render(&project, &assets, t, None).unwrap();
            let mut fresh = TimelineRenderer::new(project.tracks.len(), w, h);
            let seeked = fresh.render(&project, &assets, t, None).unwrap();
            assert_eq!(
                stateful, seeked,
                "frame at {t}s differs from a freshly seeked decode"
            );
        }
    }

    #[test]
    fn fractional_frame_counts_still_use_the_internal_looper() {
        // Sped-up GIFs often produce a fractional number of decoder frames per
        // loop (0.5s at 12.5 fps = 6.25). Restarting the decoder at each wrap
        // made those clips stutter and look slow.
        let media = crate::media::MediaAsset {
            path: PathBuf::from("animated.gif"),
            name: "animated.gif".into(),
            kind: MediaKind::Video,
            duration: 0.5,
            width: 128,
            height: 128,
            fps: 25.0,
            has_video: true,
            has_audio: false,
            sample_rate: 0,
            channels: 0,
            video_codec: "gif".into(),
            audio_codec: String::new(),
            bitrate: 0,
        };
        let mut clip = Clip::from_asset(1, &media, 0.0, 4.0);
        clip.repeat = true;
        clip.speed = 2.0;
        clip.source_duration = 0.5;
        assert_eq!(loop_input_period(&clip, 12.5, Some(0.5)), Some(0.5));
    }

    #[test]
    fn looping_and_sped_up_clips_keep_matching_fresh_decodes() {
        let Some((mut project, assets)) = video_project("loop") else {
            return;
        };
        let clip = project
            .tracks
            .iter_mut()
            .flat_map(|track| track.clips.iter_mut())
            .next()
            .expect("a clip");
        // Twice speed: two source frames per timeline frame, and a source that
        // is shorter than the clip so it wraps around.
        clip.speed = 2.0;
        clip.repeat = true;
        clip.duration = 8.0;
        clip.source_duration = 2.0;
        let (w, h) = (160u32, 96u32);
        let mut reused = TimelineRenderer::new(project.tracks.len(), w, h);
        for t in [0.0, 0.08, 0.16, 0.8, 1.92, 2.0, 2.08, 4.16, 1.2, 5.6, 3.92] {
            let stateful = reused.render(&project, &assets, t, None).unwrap();
            let mut fresh = TimelineRenderer::new(project.tracks.len(), w, h);
            let seeked = fresh.render(&project, &assets, t, None).unwrap();
            assert_eq!(stateful, seeked, "frame at {t}s differs for a looping clip");
        }
    }
}

/// Dev-only harness: replay a project exactly like playback does and report
/// per-frame render time plus a frame hash, so stutter at clip boundaries and
/// frame-to-frame determinism can be measured without the GUI.
///
///     QDIT_SEQ_PROJECT=project.json QDIT_SEQ_OUT=seq.csv \
///         cargo test --release --locked scratch_render_sequence -- --ignored --nocapture
#[cfg(test)]
#[test]
#[ignore]
fn scratch_render_sequence() {
    use std::io::Write as _;
    use std::time::Instant;
    let Ok(project_path) = std::env::var("QDIT_SEQ_PROJECT") else {
        return;
    };
    let out = std::env::var("QDIT_SEQ_OUT").unwrap_or_else(|_| "seq.csv".to_string());
    let project = Project::load(std::path::Path::new(&project_path)).unwrap();
    let assets = AssetCache::new();
    let _ = assets.load_batch(&project.media_paths(), None);
    let scale = (1280.0 / project.width.max(1) as f32)
        .min(720.0 / project.height.max(1) as f32)
        .min(1.0);
    let w = ((project.width as f32 * scale) as u32 & !1).max(2);
    let h = ((project.height as f32 * scale) as u32 & !1).max(2);
    let mut renderer = TimelineRenderer::new(project.tracks.len(), w, h);
    let fps = project.fps.max(1.0) as f64;
    let duration = project.duration();
    let mut file = std::fs::File::create(&out).unwrap();
    writeln!(file, "frame,t,ms,hash").unwrap();
    // `QDIT_SEQ_REALTIME=1` replays at the project frame rate, which is how
    // playback actually runs (and the only way prefetching can warm up).
    let realtime = std::env::var_os("QDIT_SEQ_REALTIME").is_some();
    let wall_start = Instant::now();
    let mut index = 0u64;
    while index as f64 / fps < duration {
        let t = index as f64 / fps;
        if realtime {
            let due = std::time::Duration::from_secs_f64(t);
            loop {
                let elapsed = wall_start.elapsed();
                if elapsed >= due {
                    break;
                }
                std::thread::sleep((due - elapsed).min(std::time::Duration::from_millis(2)));
            }
        }
        let started = Instant::now();
        let frame = renderer.render(&project, &assets, t, None).unwrap();
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&frame, &mut hasher);
        writeln!(
            file,
            "{index},{t:.4},{ms:.2},{:016x}",
            std::hash::Hasher::finish(&hasher)
        )
        .unwrap();
        index += 1;
    }
}

#[cfg(test)]
mod equiv_tests;
