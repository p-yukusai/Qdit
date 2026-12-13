//! Timeline audio mixing.
//!
//! Every clip that carries audio is decoded in parallel (one FFmpeg process per
//! clip segment), then summed in parallel into a stereo WAV file. Mixing is
//! block based so memory stays bounded regardless of timeline length.

use crate::assets::AssetCache;
use crate::ff;
use crate::model::{EaseType, Project, TrackKind};
use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use rayon::prelude::*;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const BLOCK_SECONDS: f64 = 2.0;
/// Meter resolution for the audio visualizer.
const LEVEL_SECONDS: f64 = 0.02;
const FADE_SECONDS: f64 = 0.008;
/// Pre-roll / post-roll decoded around each block so joins are sample exact.
const PAD_SECONDS: f64 = 0.05;

/// How long the audio device may take to report its first position before the
/// preview falls back to a wall clock (happens when there is no output device).
const CLOCK_START_TIMEOUT: Duration = Duration::from_millis(1200);

/// Playback position of the audio device, fed from the audio player's status
/// output.
///
/// The preview used to guess how long the player needs to start and delay the
/// picture by that constant. The guess was always wrong by whatever the process
/// startup, seek and device open cost that time, which is what made audio and
/// video drift apart. The video pipeline now follows this clock instead, so the
/// picture is paced by what is actually audible.
pub struct PlaybackClock {
    inner: Mutex<ClockInner>,
}

struct ClockInner {
    created: Instant,
    /// Position of the first report, which defines playback time zero.
    anchor: Option<f64>,
    /// Newest device position relative to the anchor, and when it arrived.
    sample: Option<(f64, Instant)>,
    /// Armed when the device never reports, so playback still runs.
    fallback: Option<Instant>,
}

impl PlaybackClock {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(ClockInner {
                created: Instant::now(),
                anchor: None,
                sample: None,
                fallback: None,
            }),
        }
    }

    /// Record a device position, in seconds from the start of the mixed file.
    ///
    /// The player reports absolute stream time, so the first report doubles as
    /// the anchor: playback time zero is wherever the mix was seeked to.
    pub fn report(&self, position: f64) {
        if !position.is_finite() {
            return;
        }
        let mut inner = self.inner.lock();
        match inner.anchor {
            Some(anchor) => inner.sample = Some((position - anchor, Instant::now())),
            None => {
                inner.anchor = Some(position);
                inner.sample = Some((0.0, Instant::now()));
            }
        }
    }

    /// Current playback position in seconds, extrapolated from the last report.
    pub fn position(&self) -> Option<f64> {
        let inner = self.inner.lock();
        match inner.sample {
            Some((position, at)) => Some(position + at.elapsed().as_secs_f64()),
            None => inner.fallback.map(|origin| origin.elapsed().as_secs_f64()),
        }
    }

    /// Block until playback reaches `target` seconds.
    ///
    /// Returns `false` when `stop` was raised, so the caller can bail out.
    pub fn wait_until(&self, target: f64, stop: &AtomicBool) -> bool {
        loop {
            if stop.load(Ordering::Relaxed) {
                return false;
            }
            let position = {
                let mut inner = self.inner.lock();
                if inner.sample.is_none()
                    && inner.fallback.is_none()
                    && inner.created.elapsed() > CLOCK_START_TIMEOUT
                {
                    // Nothing ever reported: pace from the wall clock so
                    // playback still runs on a machine without audio output.
                    inner.fallback = Some(Instant::now());
                }
                match inner.sample {
                    Some((position, at)) => Some(position + at.elapsed().as_secs_f64()),
                    None => inner.fallback.map(|origin| origin.elapsed().as_secs_f64()),
                }
            };
            let Some(position) = position else {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            };
            let remaining = target - position;
            if remaining <= 0.0 {
                return true;
            }
            // Small sleeps keep the picture locked to the device clock without
            // burning a core while waiting for the next frame.
            std::thread::sleep(Duration::from_secs_f64(remaining.min(0.004).max(0.001)));
        }
    }
}

impl Default for PlaybackClock {
    fn default() -> Self {
        Self::new()
    }
}

/// One metering window of the mixed timeline.
#[derive(Clone, Copy, Default)]
pub struct AudioLevel {
    pub peak_l: f32,
    pub peak_r: f32,
    pub rms_l: f32,
    pub rms_r: f32,
}

/// Metering envelope for the mixed timeline (stereo).
#[derive(Default)]
pub struct AudioLevels {
    pub window_secs: f64,
    pub frames: Vec<AudioLevel>,
}

/// Result of a mix: the WAV file plus its metering envelope.
pub struct RenderedAudio {
    pub path: PathBuf,
    pub levels: Arc<AudioLevels>,
}

#[derive(Clone)]
struct AudioSegment {
    path: PathBuf,
    source_in: f64,
    /// Absolute timeline position of the segment start.
    start: f64,
    duration: f64,
    gain: f32,
    /// Audio level keyframes as (seconds from clip start, gain, ease).
    gain_keys: Vec<(f64, f32, EaseType)>,
    speed: f32,
    repeat: bool,
    source_duration: f64,
}

impl AudioSegment {
    /// Volume envelope at a timeline offset from the clip start.
    ///
    /// `cursor` remembers the active keyframe segment. Samples are requested in
    /// increasing timeline order, so the envelope only ever walks forward
    /// instead of restarting the search for every sample.
    fn gain_at(&self, elapsed: f64, cursor: &mut usize) -> f32 {
        if self.gain_keys.is_empty() {
            return self.gain;
        }
        let keys = &self.gain_keys;
        if keys.len() < 2 {
            return keys[0].1;
        }
        if elapsed <= keys[0].0 {
            return keys[0].1;
        }
        let last = keys.len() - 1;
        if elapsed >= keys[last].0 {
            return keys[last].1;
        }
        if *cursor >= last {
            *cursor = 0;
        }
        while *cursor + 1 < last && elapsed > keys[*cursor + 1].0 {
            *cursor += 1;
        }
        let (a, b) = (keys[*cursor], keys[*cursor + 1]);
        if elapsed >= a.0 && elapsed <= b.0 {
            let span = (b.0 - a.0).max(1e-9);
            let u = ((elapsed - a.0) / span).clamp(0.0, 1.0);
            let eased = a.2.apply(u as f32);
            a.1 + (b.1 - a.1) * eased
        } else {
            self.gain
        }
    }
}

fn collect_segments(project: &Project) -> Vec<AudioSegment> {
    let mut segments = Vec::new();
    let any_solo = project.tracks.iter().any(|track| track.solo);
    for track in &project.tracks {
        if track.muted || (any_solo && !track.solo) {
            continue;
        }
        let allow = match track.kind {
            TrackKind::Video | TrackKind::Audio => true,
        };
        if !allow {
            continue;
        }
        for clip in &track.clips {
            if !clip.has_audio {
                continue;
            }
            segments.push(AudioSegment {
                path: clip.path.clone(),
                source_in: clip.source_in,
                start: clip.start,
                duration: clip.duration,
                gain: clip.gain,
                gain_keys: clip
                    .keys
                    .iter()
                    .filter_map(|key| key.gain.map(|gain| (key.t, gain, key.ease)))
                    .collect(),
                speed: clip.speed(),
                repeat: clip.repeat,
                source_duration: clip.source_duration,
            });
        }
    }
    segments.sort_by(|a, b| {
        a.start
            .partial_cmp(&b.start)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    segments
}

/// True when the project has at least one audible clip with audio.
pub fn has_audio(project: &Project, _assets: &AssetCache) -> bool {
    !collect_segments(project).is_empty()
}

/// Signature of everything that changes the rendered mix.
///
/// Visual-only edits bump the project revision but leave this key untouched,
/// so their cached mix stays valid. Gain, timing, speed and track state all
/// contribute, which lets the app avoid pointless full re-mixes.
pub fn mix_key(project: &Project) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    project.sample_rate.hash(&mut hasher);
    project.duration().to_bits().hash(&mut hasher);
    for segment in collect_segments(project) {
        segment.path.hash(&mut hasher);
        segment.source_in.to_bits().hash(&mut hasher);
        segment.start.to_bits().hash(&mut hasher);
        segment.duration.to_bits().hash(&mut hasher);
        segment.gain.to_bits().hash(&mut hasher);
        segment.speed.to_bits().hash(&mut hasher);
        segment.repeat.hash(&mut hasher);
        segment.source_duration.to_bits().hash(&mut hasher);
        segment.gain_keys.len().hash(&mut hasher);
        for (t, gain, ease) in &segment.gain_keys {
            t.to_bits().hash(&mut hasher);
            gain.to_bits().hash(&mut hasher);
            ease.key().hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// Mix the whole timeline into a stereo WAV file.
///
/// Returns `None` when there is nothing to mix.
pub fn render_audio(
    project: &Project,
    _assets: &AssetCache,
    sample_rate: u32,
    out_path: &Path,
    cancel: &AtomicBool,
    mut progress: impl FnMut(f32),
) -> Result<Option<RenderedAudio>> {
    let segments = collect_segments(project);
    let duration = project.duration();
    if segments.is_empty() || duration <= 0.0 {
        return Ok(None);
    }
    let sample_rate = sample_rate.max(8000);
    let total_frames = (duration * sample_rate as f64).ceil() as u64;
    if total_frames == 0 {
        return Ok(None);
    }

    let file = std::fs::File::create(out_path)
        .with_context(|| format!("could not create {}", out_path.display()))?;
    let mut writer = BufWriter::with_capacity(1 << 20, file);
    ff::write_wav_header(&mut writer, sample_rate)?;

    let block_frames = (sample_rate as f64 * BLOCK_SECONDS) as u64;
    let total_blocks = total_frames.div_ceil(block_frames).max(1);
    let fade_frames = ((sample_rate as f64 * FADE_SECONDS) as u64).max(1) as usize;
    let mut written_frames = 0u64;
    let level_window = ((sample_rate as f64 * LEVEL_SECONDS).round() as usize).max(1);
    let mut levels = AudioLevels {
        window_secs: level_window as f64 / sample_rate as f64,
        frames: Vec::new(),
    };
    let mut acc_peak = (0.0f32, 0.0f32);
    let mut acc_sum = (0.0f64, 0.0f64);
    let mut acc_count = 0usize;

    for block in 0..total_blocks {
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let block_start = (block * block_frames) as f64 / sample_rate as f64;
        let block_end =
            (((block + 1) * block_frames).min(total_frames)) as f64 / sample_rate as f64;
        let frames = ((block_end - block_start) * sample_rate as f64).round() as u64;
        if frames == 0 {
            break;
        }

        // Decode every clip that overlaps this block, with a little padding on
        // both sides so block boundaries do not introduce discontinuities.
        // Fades are applied only at true clip edges, never at block edges.
        struct Job<'a> {
            segment: &'a AudioSegment,
            source: f64,
            decode_dur: f64,
            skip: usize,
            want: usize,
            offset: usize,
            /// Timeline position of the first output frame in this job.
            start: f64,
            fade_in: bool,
            fade_out: bool,
            phase: f64,
        }

        let jobs: Vec<Job> = segments
            .iter()
            .filter_map(|segment| {
                let seg_end = segment.start + segment.duration;
                let start = segment.start.max(block_start);
                let end = seg_end.min(block_end);
                if end <= start + 1e-9 {
                    return None;
                }
                let sr = sample_rate as f64;
                let speed = segment.speed.clamp(0.25, 8.0) as f64;
                let source = segment.source_in + (start - segment.start) * speed;
                // Pre-roll is expressed in output seconds, so convert it back
                // to source seconds for the decoder.
                let pad_out = PAD_SECONDS.min((source / speed).max(0.0));
                let decode_start = (source - pad_out * speed).max(0.0);
                let skip = ((source - decode_start) / speed * sr).round() as usize;
                let want = ((end - start) * sr).round() as usize;
                let offset = ((start - block_start) * sr).round() as usize;
                let fade_in = (start - segment.start).abs() < 1e-6;
                let fade_out = (end - seg_end).abs() < 1e-6;
                let phase = if segment.repeat && segment.source_duration > 0.01 {
                    ((start - segment.start) * speed).rem_euclid(segment.source_duration)
                } else {
                    0.0
                };
                Some(Job {
                    segment,
                    source: decode_start,
                    decode_dur: (source - decode_start)
                        + (end - start) * speed
                        + PAD_SECONDS * speed,
                    skip,
                    want,
                    offset,
                    start,
                    fade_in,
                    fade_out,
                    phase,
                })
            })
            .collect();

        let decoded: Vec<(Vec<f32>, usize)> = jobs
            .par_iter()
            .map(|job| {
                let mut samples = if job.segment.repeat && job.segment.source_duration > 0.01 {
                    // Loop the source to fill this block, starting at the right
                    // phase within the media.
                    let sr = sample_rate as f64;
                    let source_duration = job.segment.source_duration;
                    let speed = job.segment.speed.clamp(0.25, 8.0) as f64;
                    let mut position = job.phase;
                    // Avoid decoding a sliver at the very end of the media (the
                    // decoder can return nothing there).
                    if source_duration - position < 0.05 {
                        position = 0.0;
                    }
                    let mut collected: Vec<f32> = Vec::with_capacity(job.want * 2);
                    let mut guard = 0;
                    let mut empty_chunks = 0;
                    while collected.len() / 2 < job.want && guard < 64 {
                        guard += 1;
                        let need = job.want - collected.len() / 2;
                        // How many source seconds this chunk must cover.
                        let span =
                            (source_duration - position).min((need as f64 / sr + 0.001) * speed);
                        // Pre-roll the decode so encoder priming / seek rounding
                        // cannot punch a hole at the loop seam.
                        let lead_secs = (0.15f64.min(position / speed.max(0.01))) * speed;
                        let decode_start = position - lead_secs;
                        let lead_out = (lead_secs / speed * sr).round() as usize;
                        let mut chunk = ff::decode_audio_speed(
                            &job.segment.path,
                            decode_start,
                            lead_secs + span + 0.1 * speed,
                            sample_rate,
                            speed as f32,
                        )
                        .unwrap_or_default();
                        let skip = (lead_out * 2).min(chunk.len());
                        if skip > 0 {
                            chunk.drain(..skip);
                        }
                        let take = need.min(chunk.len() / 2);
                        chunk.truncate(take * 2);
                        collected.extend_from_slice(&chunk);
                        position = 0.0;
                        if take == 0 {
                            empty_chunks += 1;
                            if empty_chunks > 2 {
                                break;
                            }
                        } else {
                            empty_chunks = 0;
                        }
                    }
                    collected.resize(job.want * 2, 0.0);
                    collected.truncate(job.want * 2);
                    collected
                } else {
                    let mut decoded = ff::decode_audio_speed(
                        &job.segment.path,
                        job.source,
                        job.decode_dur,
                        sample_rate,
                        job.segment.speed,
                    )
                    .unwrap_or_default();
                    // Drop the pre-roll and keep exactly the samples for this block.
                    let skip_samples = (job.skip * 2).min(decoded.len());
                    if skip_samples > 0 {
                        decoded.drain(..skip_samples);
                    }
                    decoded.resize(job.want * 2, 0.0);
                    decoded.truncate(job.want * 2);
                    decoded
                };

                let frame_count = samples.len() / 2;
                let fade = fade_frames.min(frame_count / 2);
                let speed = job.segment.speed.clamp(0.25, 8.0) as f64;
                let sr = sample_rate as f64;
                let mut gain_cursor = 0usize;
                for frame in 0..frame_count {
                    // Volume keyframes are stored against timeline time.
                    let elapsed = (job.start - job.segment.start) + (frame as f64 / sr) * speed;
                    let mut factor = job
                        .segment
                        .gain_at(elapsed, &mut gain_cursor)
                        .clamp(0.0, 4.0);
                    if fade > 0 {
                        if job.fade_in && frame < fade {
                            factor *= frame as f32 / fade as f32;
                        }
                        if job.fade_out && frame + fade >= frame_count {
                            factor *= (frame_count - frame) as f32 / fade as f32;
                        }
                    }
                    samples[frame * 2] *= factor;
                    samples[frame * 2 + 1] *= factor;
                }
                (samples, job.offset)
            })
            .collect();

        let mut mixed = vec![0.0f32; frames as usize * 2];
        // Chunks are sized in frames (two interleaved samples each); mixing
        // offsets are frame based, so keep the units aligned.
        mixed
            .par_chunks_mut(4096 * 2)
            .enumerate()
            .for_each(|(chunk_index, chunk)| {
                let chunk_start = chunk_index * 4096;
                let chunk_frames = chunk.len() / 2;
                for (samples, offset) in &decoded {
                    let seg_frames = samples.len() / 2;
                    let first = chunk_start.max(*offset);
                    let last = (chunk_start + chunk_frames).min(*offset + seg_frames);
                    if first >= last {
                        continue;
                    }
                    for frame in first..last {
                        let local = frame - offset;
                        let out = (frame - chunk_start) * 2;
                        if out + 1 < chunk.len() {
                            chunk[out] += samples[local * 2];
                            chunk[out + 1] += samples[local * 2 + 1];
                        }
                    }
                }
            });

        // Meter and serialise in one pass: both walk the block, so keeping them
        // together saves a second streaming pass over up to two seconds of
        // audio on every block.
        let mut bytes = vec![0u8; mixed.len() * 2];
        for (frame, out) in bytes.chunks_exact_mut(4).enumerate() {
            let left_sample = mixed[frame * 2];
            let right_sample = mixed[frame * 2 + 1];

            let left = left_sample.abs() * 0.85;
            let right = right_sample.abs() * 0.85;
            acc_peak.0 = acc_peak.0.max(left);
            acc_peak.1 = acc_peak.1.max(right);
            acc_sum.0 += (left as f64) * (left as f64);
            acc_sum.1 += (right as f64) * (right as f64);
            acc_count += 1;
            if acc_count >= level_window {
                let n = acc_count as f64;
                levels.frames.push(AudioLevel {
                    peak_l: acc_peak.0,
                    peak_r: acc_peak.1,
                    rms_l: (acc_sum.0 / n).sqrt() as f32,
                    rms_r: (acc_sum.1 / n).sqrt() as f32,
                });
                acc_peak = (0.0, 0.0);
                acc_sum = (0.0, 0.0);
                acc_count = 0;
            }

            // Interleave to 16-bit PCM.
            let left = (left_sample.clamp(-1.0, 1.0) * i16::MAX as f32 * 0.85) as i16;
            let right = (right_sample.clamp(-1.0, 1.0) * i16::MAX as f32 * 0.85) as i16;
            out[..2].copy_from_slice(&left.to_le_bytes());
            out[2..].copy_from_slice(&right.to_le_bytes());
        }
        writer.write_all(&bytes)?;
        written_frames += frames;
        progress((block + 1) as f32 / total_blocks as f32);
    }

    writer.flush()?;
    let data_bytes = written_frames * 4; // 2 channels * 2 bytes
    let mut file = writer.into_inner().context("flushing audio file")?;
    file.seek(SeekFrom::Start(4))?;
    file.write_all(&((36 + data_bytes) as u32).to_le_bytes())?;
    file.seek(SeekFrom::Start(40))?;
    file.write_all(&(data_bytes as u32).to_le_bytes())?;
    file.flush()?;
    if acc_count > 0 {
        let n = acc_count as f64;
        levels.frames.push(AudioLevel {
            peak_l: acc_peak.0,
            peak_r: acc_peak.1,
            rms_l: (acc_sum.0 / n).sqrt() as f32,
            rms_r: (acc_sum.1 / n).sqrt() as f32,
        });
    }
    Ok(Some(RenderedAudio {
        path: out_path.to_path_buf(),
        levels: Arc::new(levels),
    }))
}

#[cfg(test)]
mod equiv_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{MediaAsset, MediaKind};
    use std::path::PathBuf;

    fn asset() -> MediaAsset {
        MediaAsset {
            path: PathBuf::from("tone.mp4"),
            name: "tone.mp4".into(),
            kind: MediaKind::Video,
            duration: 8.0,
            width: 1920,
            height: 1080,
            fps: 30.0,
            has_video: true,
            has_audio: true,
            sample_rate: 48000,
            channels: 2,
            video_codec: "h264".into(),
            audio_codec: "aac".into(),
            bitrate: 8_000_000,
        }
    }

    #[test]
    fn mix_key_ignores_visual_edits_and_tracks_gain() {
        let mut project = Project::new("cache");
        let id = project.add_asset(&asset(), Some(0.0));
        let before = mix_key(&project);

        project.set_opacity(id, 0.4);
        assert_eq!(mix_key(&project), before);

        project.set_gain(id, 0.5);
        assert_ne!(mix_key(&project), before);
    }
}
