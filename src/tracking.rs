//! Region motion tracking.
//!
//! The user paints a rectangle on a clip and Qdit follows the texture inside
//! it across the source footage. Tracking runs ahead of playback on a worker
//! thread at a small resolution, and the resulting displacement curve is both
//! cached on disk and stored on the clip, so scrubbing and export never have to
//! compute it again.
//!
//! The matcher is a normalised cross-correlation (NCC) search around the
//! previous position. NCC ignores global brightness changes, which makes it far
//! steadier than a plain pixel difference on real footage.

use crate::ff;
use crate::model::{MotionRegion, MotionSample, MotionTrack};
use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

/// Resolution tracking runs at. Small enough to be fast, large enough to keep
/// a hand-sized feature distinct.
pub const TRACK_WIDTH: u32 = 160;
pub const TRACK_HEIGHT: u32 = 90;

const MAX_PATCH: f32 = 48.0;
const MIN_PATCH: f32 = 8.0;
const MAX_SEARCH: f32 = 22.0;

/// Tracking sample rate for a clip: long clips are followed less densely,
/// since movement between adjacent frames is still small.
pub fn target_fps(duration: f64) -> f32 {
    if duration > 60.0 {
        4.0
    } else if duration > 25.0 {
        6.0
    } else {
        8.0
    }
}

fn cache_path(
    path: &Path,
    source_start: f64,
    duration: f64,
    loop_source: f64,
    speed: f32,
    region: MotionRegion,
    fps: f32,
) -> Option<PathBuf> {
    let fingerprint = crate::dirs::file_fingerprint(path)?;
    let region = region.clamped();
    let key = crate::dirs::hash_key(&format!(
        "{fingerprint}|{source_start:.3}|{duration:.3}|{loop_source:.3}|{speed:.3}|\
         {:.4},{:.4},{:.4},{:.4}|{fps:.3}",
        region.x, region.y, region.w, region.h
    ));
    Some(
        crate::dirs::cache_dir()
            .join("motion")
            .join(format!("{key:016x}.bin")),
    )
}

/// Follow `region` through the source segment `[source_start, +duration)`.
///
/// `speed` converts the decoded source time into timeline time. When
/// `loop_source` is non-zero the segment is one full loop and the resulting
/// samples repeat for the whole clip. The stored samples are anchored to
/// source time so a speed change does not invalidate them.
pub fn track_region(
    path: &Path,
    source_start: f64,
    duration: f64,
    loop_source: f64,
    speed: f32,
    region: MotionRegion,
) -> Result<MotionTrack> {
    let duration = duration.max(0.01);
    let speed = speed.clamp(0.25, 8.0) as f64;
    let region = region.clamped();
    let loop_source = loop_source.max(0.0);
    // Bound the number of decoded samples so a very long clip cannot hold
    // hundreds of megabytes of grayscale frames in memory.
    let max_samples = 900.0f64;
    let fps = (target_fps(duration) as f64)
        .min((max_samples / duration.max(0.01)).max(0.2))
        .max(0.2) as f32;
    if let Some(track) = load_cached(
        path,
        source_start,
        duration,
        loop_source,
        speed as f32,
        region,
        fps,
    ) {
        return Ok(track);
    }
    // `fps` is the desired number of timeline samples per second, so decode
    // `fps / speed` source frames per source second.
    let decode_fps = (fps as f64 / speed).clamp(0.1, 60.0) as f32;
    let frames = ff::extract_gray_frames(
        path,
        source_start,
        duration * speed,
        decode_fps,
        TRACK_WIDTH,
        TRACK_HEIGHT,
    )?;
    if frames.is_empty() {
        bail!("no frames could be decoded for motion tracking");
    }
    let samples = follow(&frames, region, decode_fps as f64, speed);
    let track = MotionTrack {
        region,
        fps,
        source_start,
        loop_source,
        speed: speed as f32,
        ease: Default::default(),
        samples,
    };
    store_cached(
        path,
        source_start,
        duration,
        loop_source,
        speed as f32,
        region,
        fps,
        &track,
    );
    Ok(track)
}

fn follow(
    frames: &[Vec<u8>],
    region: MotionRegion,
    decode_fps: f64,
    speed: f64,
) -> Vec<MotionSample> {
    let width = TRACK_WIDTH as usize;
    let height = TRACK_HEIGHT as usize;
    let Some(first) = frames.first() else {
        return Vec::new();
    };
    // Patch geometry in tracking pixels.
    let region = region.clamped();
    let centre_x = (region.x + region.w * 0.5) * width as f32;
    let centre_y = (region.y + region.h * 0.5) * height as f32;
    let patch_w = (((region.w * width as f32)
        .clamp(MIN_PATCH, MAX_PATCH)
        .floor() as i32)
        & !1)
        .max(2);
    let patch_h = (((region.h * height as f32)
        .clamp(MIN_PATCH, MAX_PATCH)
        .floor() as i32)
        & !1)
        .max(2);
    let half_w = patch_w / 2;
    let half_h = patch_h / 2;
    let step = if patch_w.min(patch_h) < 20 { 1 } else { 2 };
    let search = ((patch_w.min(patch_h) as f32) * 0.6).clamp(6.0, MAX_SEARCH) as i32;

    let mut template = Vec::with_capacity(((patch_w / step + 1) * (patch_h / step + 1)) as usize);
    let mut sum = 0.0f32;
    for py in (0..patch_h).step_by(step as usize) {
        for px in (0..patch_w).step_by(step as usize) {
            let x = (centre_x as i32 - half_w + px).clamp(0, width as i32 - 1) as usize;
            let y = (centre_y as i32 - half_h + py).clamp(0, height as i32 - 1) as usize;
            let value = first[y * width + x] as f32;
            template.push(value);
            sum += value;
        }
    }
    let n = template.len() as f32;
    if n <= 0.0 {
        return Vec::new();
    }
    let mean_t = sum / n;
    let mut var_t = 0.0f32;
    for value in &template {
        let d = value - mean_t;
        var_t += d * d;
    }

    let mut samples = Vec::with_capacity(frames.len());
    // `decode_fps` counts source frames; `speed` converts the source offset of
    // each sample into timeline seconds.
    let timeline_fps = (decode_fps * speed).max(0.001);
    samples.push(MotionSample {
        t: 0.0,
        dx: 0.0,
        dy: 0.0,
    });
    if var_t <= 1e-3 {
        // Featureless area: report no movement instead of tracking noise.
        for index in 1..frames.len() {
            samples.push(MotionSample {
                t: index as f64 / timeline_fps,
                dx: 0.0,
                dy: 0.0,
            });
        }
        return samples;
    }
    let mut centre = (
        (centre_x.round() as i32).clamp(half_w, width as i32 - half_w - 1),
        (centre_y.round() as i32).clamp(half_h, height as i32 - half_h - 1),
    );

    for (index, frame) in frames.iter().enumerate().skip(1) {
        let (best, _) = search_patch(
            frame, width, height, &template, mean_t, var_t, centre, half_w, half_h, step, search,
        );
        centre = best;
        samples.push(MotionSample {
            t: index as f64 / timeline_fps,
            dx: (centre.0 as f32 - centre_x) / width as f32,
            dy: (centre.1 as f32 - centre_y) / height as f32,
        });
    }
    samples
}

#[allow(clippy::too_many_arguments)]
fn search_patch(
    frame: &[u8],
    width: usize,
    height: usize,
    template: &[f32],
    mean_t: f32,
    var_t: f32,
    centre: (i32, i32),
    half_w: i32,
    half_h: i32,
    step: i32,
    search: i32,
) -> ((i32, i32), f32) {
    let mut best = (centre, f32::NEG_INFINITY);
    let evaluate = |cx: i32, cy: i32| -> Option<f32> {
        let cx = cx.clamp(half_w, width as i32 - half_w - 1);
        let cy = cy.clamp(half_h, height as i32 - half_h - 1);
        let x0 = cx - half_w;
        let y0 = cy - half_h;
        if x0 < 0 || y0 < 0 || x0 + half_w * 2 >= width as i32 || y0 + half_h * 2 >= height as i32 {
            return None;
        }
        let mut index = 0usize;
        let mut sum_c = 0.0f32;
        let mut sum_cc = 0.0f32;
        let mut sum_tc = 0.0f32;
        let mut py = 0;
        while py < half_h * 2 {
            let row = (y0 + py) as usize * width;
            let mut px = 0;
            while px < half_w * 2 {
                let value = frame[row + (x0 + px) as usize] as f32;
                let t = template[index] - mean_t;
                sum_c += value;
                sum_cc += value * value;
                sum_tc += t * value;
                index += 1;
                px += step;
            }
            py += step;
        }
        let count = index as f32;
        if count <= 0.0 {
            return None;
        }
        let var_c = (sum_cc - sum_c * sum_c / count).max(0.0);
        if var_c <= 1e-3 {
            return Some(0.0);
        }
        Some(sum_tc / (var_t.max(1e-6) * var_c).sqrt())
    };

    // Coarse pass over a sparse grid.
    let coarse = (search / 3).max(1);
    let mut cy = -search;
    while cy <= search {
        let mut cx = -search;
        while cx <= search {
            if let Some(score) = evaluate(centre.0 + cx, centre.1 + cy)
                && score > best.1
            {
                best = ((centre.0 + cx, centre.1 + cy), score);
            }
            cx += coarse;
        }
        cy += coarse;
    }
    // Fine pass around the coarse winner.
    let (bx, by) = best.0;
    for dy in -2..=2 {
        for dx in -2..=2 {
            if let Some(score) = evaluate(bx + dx, by + dy)
                && score > best.1
            {
                best = ((bx + dx, by + dy), score);
            }
        }
    }
    (
        (
            best.0.0.clamp(half_w, width as i32 - half_w - 1),
            best.0.1.clamp(half_h, height as i32 - half_h - 1),
        ),
        best.1,
    )
}

fn load_cached(
    path: &Path,
    source_start: f64,
    duration: f64,
    loop_source: f64,
    speed: f32,
    region: MotionRegion,
    fps: f32,
) -> Option<MotionTrack> {
    let file = cache_path(
        path,
        source_start,
        duration,
        loop_source,
        speed,
        region,
        fps,
    )?;
    let bytes = std::fs::read(file).ok()?;
    if bytes.len() < 52 || &bytes[0..4] != b"QDMT" {
        return None;
    }
    let version = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    if version != 2 {
        return None;
    }
    let stored_fps = f32::from_le_bytes(bytes[8..12].try_into().ok()?);
    let stored_source_start = f64::from_le_bytes(bytes[12..20].try_into().ok()?);
    let stored_loop = f64::from_le_bytes(bytes[20..28].try_into().ok()?);
    let stored_speed = f32::from_le_bytes(bytes[28..32].try_into().ok()?);
    let mut offset = 32usize;
    let mut read_f32 = || -> Option<f32> {
        let value = f32::from_le_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?);
        offset += 4;
        Some(value)
    };
    let stored_region = MotionRegion {
        x: read_f32()?,
        y: read_f32()?,
        w: read_f32()?,
        h: read_f32()?,
    };
    let count = u32::from_le_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?) as usize;
    offset += 4;
    if stored_region.x != region.x
        || stored_region.y != region.y
        || stored_region.w != region.w
        || stored_region.h != region.h
        || (stored_source_start - source_start).abs() > 1e-9
        || (stored_loop - loop_source).abs() > 1e-9
        || (stored_speed - speed).abs() > 1e-6
    {
        return None;
    }
    let mut samples = Vec::with_capacity(count);
    for _ in 0..count {
        let t = f64::from_le_bytes(bytes.get(offset..offset + 8)?.try_into().ok()?);
        offset += 8;
        let dx = f32::from_le_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?);
        offset += 4;
        let dy = f32::from_le_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?);
        offset += 4;
        samples.push(MotionSample { t, dx, dy });
    }
    Some(MotionTrack {
        region: stored_region,
        fps: stored_fps,
        source_start: stored_source_start,
        loop_source: stored_loop,
        speed: stored_speed,
        ease: Default::default(),
        samples,
    })
}

fn store_cached(
    path: &Path,
    source_start: f64,
    duration: f64,
    loop_source: f64,
    speed: f32,
    region: MotionRegion,
    fps: f32,
    track: &MotionTrack,
) {
    let Some(file) = cache_path(
        path,
        source_start,
        duration,
        loop_source,
        speed,
        region,
        fps,
    ) else {
        return;
    };
    if let Some(parent) = file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut bytes = Vec::with_capacity(56 + track.samples.len() * 16);
    bytes.extend_from_slice(b"QDMT");
    bytes.extend_from_slice(&2u32.to_le_bytes());
    bytes.extend_from_slice(&track.fps.to_le_bytes());
    bytes.extend_from_slice(&track.source_start.to_le_bytes());
    bytes.extend_from_slice(&track.loop_source.to_le_bytes());
    bytes.extend_from_slice(&track.speed.to_le_bytes());
    bytes.extend_from_slice(&track.region.x.to_le_bytes());
    bytes.extend_from_slice(&track.region.y.to_le_bytes());
    bytes.extend_from_slice(&track.region.w.to_le_bytes());
    bytes.extend_from_slice(&track.region.h.to_le_bytes());
    bytes.extend_from_slice(&(track.samples.len() as u32).to_le_bytes());
    for sample in &track.samples {
        bytes.extend_from_slice(&sample.t.to_le_bytes());
        bytes.extend_from_slice(&sample.dx.to_le_bytes());
        bytes.extend_from_slice(&sample.dy.to_le_bytes());
    }
    let _ = std::fs::write(file, bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracking_follows_a_moving_block() {
        // A bright block on a dark background, moving four pixels per frame.
        let (w, h) = (TRACK_WIDTH as usize, TRACK_HEIGHT as usize);
        let mut frames = Vec::new();
        for index in 0..8 {
            let mut frame = vec![0u8; w * h];
            let x0 = 20 + index * 4;
            let y0 = 30;
            for y in y0..y0 + 16 {
                for x in x0..x0 + 16 {
                    frame[y * w + x] = 255;
                }
            }
            frames.push(frame);
        }
        let region = MotionRegion {
            x: 14.0 / w as f32,
            y: 24.0 / h as f32,
            w: 32.0 / w as f32,
            h: 32.0 / h as f32,
        };
        let samples = follow(&frames, region, 8.0, 1.0);
        assert_eq!(samples.len(), 8);
        assert!(samples[7].dx > 0.12, "dx {}", samples[7].dx);
        assert!(samples[7].dx < 0.23, "dx {}", samples[7].dx);
        assert!(samples[7].dy.abs() < 0.01, "dy {}", samples[7].dy);
    }

    #[test]
    fn motion_offsets_apply_every_editor_easing() {
        for ease in crate::model::EaseType::ALL.iter().copied() {
            let track = MotionTrack {
                region: MotionRegion::default(),
                fps: 8.0,
                source_start: 0.0,
                loop_source: 0.0,
                speed: 1.0,
                ease,
                samples: vec![
                    MotionSample {
                        t: 0.0,
                        dx: 0.0,
                        dy: 0.0,
                    },
                    MotionSample {
                        t: 1.0,
                        dx: 0.2,
                        dy: -0.1,
                    },
                ],
            };
            let (dx, dy) = track.offset_at(0.5);
            let expected = ease.apply(0.5);
            assert!(
                (dx - 0.2 * expected).abs() < 1e-6,
                "{ease:?} dx {dx} expected {}",
                0.2 * expected
            );
            assert!(
                (dy + 0.1 * expected).abs() < 1e-6,
                "{ease:?} dy {dy} expected {}",
                -0.1 * expected
            );
        }
    }

    #[test]
    fn motion_offset_interpolates() {
        let track = MotionTrack {
            region: MotionRegion::default(),
            fps: 8.0,
            source_start: 0.0,
            loop_source: 0.0,
            speed: 1.0,
            ease: Default::default(),
            samples: vec![
                MotionSample {
                    t: 0.0,
                    dx: 0.0,
                    dy: 0.0,
                },
                MotionSample {
                    t: 1.0,
                    dx: 0.1,
                    dy: -0.2,
                },
            ],
        };
        let (dx, dy) = track.offset_at(0.5);
        assert!((dx - 0.05).abs() < 1e-5);
        assert!((dy + 0.1).abs() < 1e-5);
        assert_eq!(track.last_time(), 1.0);
        assert!(!track.samples.is_empty());
    }
}
