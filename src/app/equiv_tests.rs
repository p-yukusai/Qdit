//! Tests for the viewport backdrop helpers.
//!
//! `backdrop_blur` and its box passes run on the UI thread for every presented
//! preview frame, so they are parallelised and the backdrop resolution is
//! deliberately low. The box passes are checked byte for byte against the
//! sequential implementation; the backdrop itself is checked for the properties
//! that matter (smooth gradients, no mosaic, content and colour preserved)
//! because its resolution is a free parameter.

use super::{backdrop_blur, box_blur_h, box_blur_v};

fn frame(w: u32, h: u32) -> Vec<u8> {
    let mut seed = 12345u64;
    let mut out = vec![0u8; (w * h * 4) as usize];
    for px in out.chunks_exact_mut(4) {
        for c in 0..4 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            px[c] = (seed >> 33) as u8;
        }
    }
    out
}

fn reference_backdrop_blur(width: u32, height: u32, bgra: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if width < 4 || height < 4 {
        return None;
    }
    let stride = width as usize * 4;
    if bgra.len() < stride * height as usize {
        return None;
    }
    let scale = (192.0 / width.max(height) as f32).min(1.0);
    let sw = ((width as f32 * scale).round() as u32).clamp(16, 192);
    let sh = ((height as f32 * scale).round() as u32).clamp(16, 192);
    let mut small = vec![0u8; sw as usize * sh as usize * 4];
    for sy in 0..sh {
        let y0 = (sy as u64 * height as u64 / sh as u64) as usize;
        let y1 = (((sy as u64 + 1) * height as u64 / sh as u64) as usize)
            .max(y0 + 1)
            .min(height as usize);
        for sx in 0..sw {
            let x0 = (sx as u64 * width as u64 / sw as u64) as usize;
            let x1 = (((sx as u64 + 1) * width as u64 / sw as u64) as usize)
                .max(x0 + 1)
                .min(width as usize);
            let (mut b, mut g, mut r, mut n) = (0u32, 0u32, 0u32, 0u32);
            for ky in 0..3 {
                let y = y0 + (y1 - y0) * ky / 3;
                let row = &bgra[y * stride..(y + 1) * stride];
                for kx in 0..3 {
                    let x = x0 + (x1 - x0) * kx / 3;
                    let i = x * 4;
                    b += row[i] as u32;
                    g += row[i + 1] as u32;
                    r += row[i + 2] as u32;
                    n += 1;
                }
            }
            let o = (sy as usize * sw as usize + sx as usize) * 4;
            small[o] = (b / n) as u8;
            small[o + 1] = (g / n) as u8;
            small[o + 2] = (r / n) as u8;
            small[o + 3] = 255;
        }
    }
    let mut tmp = vec![0u8; small.len()];
    for _ in 0..2 {
        reference_box_blur_h(&small, &mut tmp, sw, sh);
        reference_box_blur_v(&tmp, &mut small, sw, sh);
    }
    Some((sw, sh, small))
}

fn reference_box_blur_h(src: &[u8], dst: &mut [u8], width: u32, height: u32) {
    for y in 0..height {
        for x in 0..width {
            let x0 = x.saturating_sub(1);
            let x1 = (x + 1).min(width - 1);
            let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
            for xx in x0..=x1 {
                let i = ((y * width + xx) * 4) as usize;
                b += src[i] as u32;
                g += src[i + 1] as u32;
                r += src[i + 2] as u32;
            }
            let n = (x1 - x0 + 1) as u32;
            let o = ((y * width + x) * 4) as usize;
            dst[o] = (b / n) as u8;
            dst[o + 1] = (g / n) as u8;
            dst[o + 2] = (r / n) as u8;
            dst[o + 3] = 255;
        }
    }
}

fn reference_box_blur_v(src: &[u8], dst: &mut [u8], width: u32, height: u32) {
    for y in 0..height {
        let y0 = y.saturating_sub(1);
        let y1 = (y + 1).min(height - 1);
        for x in 0..width {
            let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
            for yy in y0..=y1 {
                let i = ((yy * width + x) * 4) as usize;
                b += src[i] as u32;
                g += src[i + 1] as u32;
                r += src[i + 2] as u32;
            }
            let n = (y1 - y0 + 1) as u32;
            let o = ((y * width + x) * 4) as usize;
            dst[o] = (b / n) as u8;
            dst[o + 1] = (g / n) as u8;
            dst[o + 2] = (r / n) as u8;
            dst[o + 3] = 255;
        }
    }
}

fn time<F: FnMut()>(iters: usize, mut f: F) -> f64 {
    f();
    let mut best = f64::MAX;
    for _ in 0..3 {
        let started = std::time::Instant::now();
        for _ in 0..iters {
            f();
        }
        best = best.min(started.elapsed().as_secs_f64() / iters as f64);
    }
    best
}

#[test]
#[ignore = "timing harness: run with --ignored --nocapture"]
fn bench_backdrop() {
    let (w, h) = (1920u32, 1080u32);
    let src = frame(w, h);
    let old = time(30, || {
        let _ = reference_backdrop_blur(w, h, &src);
    });
    let new = time(30, || {
        let _ = backdrop_blur(w, h, &src);
    });
    println!(
        "backdrop_blur 1080p: old {:.3} ms -> new {:.3} ms",
        old * 1e3,
        new * 1e3
    );
}

/// Left half warm, right half cool, with an 8-pixel checkerboard of brightness
/// swings on top: the worst case for a blocky downscale, because neighbouring
/// output texels land on very different patches.
fn hard_edge_frame(w: u32, h: u32) -> Vec<u8> {
    let mut out = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            let warm = x < w / 2;
            let light = ((x / 8) + (y / 8)) % 2 == 0;
            let shift = if light { 70u8 } else { 0u8 };
            let (b, g, r) = if warm {
                (
                    60u8.saturating_add(shift),
                    20u8.saturating_add(shift),
                    10u8.saturating_add(shift),
                )
            } else {
                (
                    20u8.saturating_add(shift),
                    90u8.saturating_add(shift),
                    200u8.saturating_add(shift),
                )
            };
            out[i] = b;
            out[i + 1] = g;
            out[i + 2] = r;
            out[i + 3] = 255;
        }
    }
    out
}

/// Columns whose worst horizontal step exceeds `threshold`, i.e. the count of
/// hard vertical boundaries. A mosaic has one per cell boundary; a smooth
/// gradient only has a handful where the content actually changes.
fn stepped_columns(w: u32, h: u32, data: &[u8], threshold: i32) -> usize {
    let mut count = 0;
    for x in 1..w {
        let mut worst = 0;
        for y in 0..h {
            let i = ((y * w + x) * 4) as usize;
            let j = ((y * w + x - 1) * 4) as usize;
            for c in 0..3 {
                worst = worst.max((data[i + c] as i32 - data[j + c] as i32).abs());
            }
        }
        if worst > threshold {
            count += 1;
        }
    }
    count
}

/// Nearest-neighbour downscale: what "blocky" looks like, for comparison.
fn blocky_reference(w: u32, h: u32, src: &[u8], sw: u32, sh: u32) -> Vec<u8> {
    let stride = w as usize * 4;
    let mut out = vec![0u8; (sw * sh * 4) as usize];
    for y in 0..sh {
        let sy = ((y as u64 * h as u64) / sh as u64) as usize;
        let row = &src[sy * stride..(sy + 1) * stride];
        for x in 0..sw {
            let sx = ((x as u64 * w as u64) / sw as u64) as usize;
            let o = ((y * sw + x) * 4) as usize;
            out[o..o + 4].copy_from_slice(&row[sx * 4..sx * 4 + 4]);
        }
    }
    out
}

#[test]
fn backdrop_rejects_tiny_or_short_inputs() {
    let tiny = vec![0u8; 3 * 3 * 4];
    assert!(backdrop_blur(3, 3, &tiny).is_none());
    let short = vec![0u8; 10];
    assert!(backdrop_blur(64, 64, &short).is_none());
}

#[test]
fn backdrop_keeps_the_source_aspect_and_caps_the_resolution() {
    for &(w, h) in &[(1920u32, 1080u32), (1280, 720), (1000, 1000), (3840, 1600)] {
        let src = frame(w, h);
        let (sw, sh, _) = backdrop_blur(w, h, &src).unwrap();
        assert!(sw.max(sh) <= 128, "{w}x{h} -> {sw}x{sh}");
        let expected = w as f32 / h as f32;
        let actual = sw as f32 / sh as f32;
        assert!(
            (expected - actual).abs() < 0.06,
            "{w}x{h} -> {sw}x{sh} breaks the aspect ratio"
        );
    }
    // A source smaller than the cap is not upscaled.
    let small = frame(100, 60);
    let (sw, sh, _) = backdrop_blur(100, 60, &small).unwrap();
    assert_eq!((sw, sh), (100, 60));
}

#[test]
fn backdrop_is_smooth_and_not_blocky() {
    let (w, h) = (1920u32, 1080u32);
    let src = hard_edge_frame(w, h);
    let (sw, sh, data) = backdrop_blur(w, h, &src).unwrap();

    // Opaque everywhere: the backdrop is painted over the stage.
    assert!(data.chunks_exact(4).all(|px| px[3] == 255));

    let smooth_steps = stepped_columns(sw, sh, &data, 48);
    let blocky = blocky_reference(w, h, &src, sw, sh);
    let blocky_steps = stepped_columns(sw, sh, &blocky, 48);
    assert!(
        smooth_steps * 3 < blocky_steps.max(1),
        "backdrop should ramp instead of stepping: {smooth_steps} hard columns vs {blocky_steps} when blocky"
    );
    // Only the real content boundary (plus its ramp) may be steep.
    assert!(smooth_steps <= 8, "{smooth_steps} hard columns is blocky");

    // And the texture must still carry the frame's brightness, not flatten out.
    let mean = |bytes: &[u8]| -> f32 {
        bytes
            .chunks_exact(4)
            .map(|px| (px[0] as f32 + px[1] as f32 + px[2] as f32) / 3.0)
            .sum::<f32>()
            / (bytes.len() / 4) as f32
    };
    let source_mean = mean(&src);
    let backdrop_mean = mean(&data);
    assert!(
        (source_mean - backdrop_mean).abs() < 12.0,
        "backdrop drifts from the frame: {source_mean} vs {backdrop_mean}"
    );
}

#[test]
fn backdrop_preserves_flat_colours_and_content_side() {
    // A flat frame must come back flat: the average and the blur both preserve
    // constants, so any drift would show as a tint in the viewport.
    let (w, h) = (640u32, 360u32);
    let flat = vec![255u8, 60, 20, 255].repeat((w * h) as usize);
    let (_, _, data) = backdrop_blur(w, h, &flat).unwrap();
    for px in data.chunks_exact(4) {
        assert_eq!([px[0], px[1], px[2]], [255, 60, 20]);
    }

    // A two-tone frame keeps its left/right colour split.
    let (w, h) = (960u32, 540u32);
    let mut split = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            let colour: [u8; 4] = if x < w / 2 {
                [220, 40, 20, 255]
            } else {
                [20, 60, 230, 255]
            };
            split[i..i + 4].copy_from_slice(&colour);
        }
    }
    let (sw, sh, data) = backdrop_blur(w, h, &split).unwrap();
    let row = (sh / 2) as usize;
    let left = &data[(row * sw as usize) * 4..];
    let right = &data[(row * sw as usize + sw as usize - 1) * 4..];
    assert!(left[0] > 200 && left[2] < 80, "left stays warm: {left:?}");
    assert!(
        right[2] > 200 && right[0] < 80,
        "right stays cool: {right:?}"
    );
}

#[test]
fn box_blur_matches_previous_implementation() {
    for &(w, h) in &[(192u32, 108u32), (33, 17), (1, 1), (8, 300)] {
        let src = frame(w, h);
        let mut a = vec![0u8; src.len()];
        let mut b = vec![0u8; src.len()];
        reference_box_blur_h(&src, &mut a, w, h);
        box_blur_h(&src, &mut b, w, h);
        assert_eq!(a, b, "h {w}x{h}");

        let mut a = vec![0u8; src.len()];
        let mut b = vec![0u8; src.len()];
        reference_box_blur_v(&src, &mut a, w, h);
        box_blur_v(&src, &mut b, w, h);
        assert_eq!(a, b, "v {w}x{h}");
    }
}

/// Visual dump harness for the viewport backdrop: writes the source, the
/// current backdrop and candidate variants (all stretched to viewport size the
/// same way the paint code does) so quality can be judged, not just timed.
#[test]
#[ignore = "manual visual check, needs /tmp/qdittest/frame.png"]
fn dump_backdrop_variants() {
    use image::{ImageBuffer, RgbaImage};
    let Ok(img) = image::open("C:/Users/yukusai/AppData/Local/Temp/qdittest/frame.png") else {
        eprintln!("no source frame");
        return;
    };
    let img = img.to_rgba8();
    let (w, h) = img.dimensions();
    // Convert to BGRA, which is what the renderer produces.
    let mut bgra = img.into_raw();
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2);
    }

    let stretch = |sw: u32, sh: u32, data: &[u8]| -> RgbaImage {
        let (dw, dh) = (1200u32, 675u32);
        let small: ImageBuffer<image::Rgba<u8>, _> =
            ImageBuffer::from_raw(sw, sh, data.to_vec()).unwrap();
        let mut small = small;
        for px in small.pixels_mut() {
            let p = px.0;
            *px = image::Rgba([p[2], p[1], p[0], 255]);
        }
        image::imageops::resize(&small, dw, dh, image::imageops::FilterType::Triangle)
    };

    let (sw, sh, data) = backdrop_blur(w, h, &bgra).unwrap();
    stretch(sw, sh, &data)
        .save("C:/Users/yukusai/AppData/Local/Temp/qdittest/backdrop_current.png")
        .unwrap();

    // Blocky reference: nearest-neighbour downscale, no blur.
    let small_src = image::imageops::resize(
        &image::DynamicImage::ImageRgba8({
            let mut src: RgbaImage = ImageBuffer::from_raw(w, h, bgra.clone()).unwrap();
            for px in src.pixels_mut() {
                let p = px.0;
                *px = image::Rgba([p[2], p[1], p[0], 255]);
            }
            src
        })
        .to_rgba8(),
        192,
        108,
        image::imageops::FilterType::Nearest,
    );
    image::imageops::resize(&small_src, 1200, 675, image::imageops::FilterType::Nearest)
        .save("C:/Users/yukusai/AppData/Local/Temp/qdittest/backdrop_blocky.png")
        .unwrap();
    println!("dumped current backdrop {sw}x{sh}");
}

#[test]
fn motion_space_mapping_roundtrips_through_transforms() {
    use super::{project_to_source_point, source_to_project_point};
    use crate::media::{MediaAsset, MediaKind};
    use crate::model::{Clip, FitMode};
    use std::path::PathBuf;

    let media = MediaAsset {
        path: PathBuf::from("tracked.mp4"),
        name: "tracked.mp4".into(),
        kind: MediaKind::Video,
        duration: 5.0,
        width: 1600,
        height: 900,
        fps: 25.0,
        has_video: true,
        has_audio: false,
        sample_rate: 0,
        channels: 0,
        video_codec: "h264".into(),
        audio_codec: String::new(),
        bitrate: 0,
    };
    let mut clip = Clip::from_asset(1, &media, 0.0, 5.0);
    clip.fit = FitMode::Contain;
    clip.scale = 1.3;
    clip.rotation = 22.0;
    clip.offset_x = -0.12;
    clip.offset_y = 0.08;
    clip.skew = 11.0;
    clip.morph_x = 1.2;
    clip.morph_y = 0.8;
    let sample = clip.transform_at(0.0);
    let source = (0.23f32, 0.71f32);
    let project = source_to_project_point(&clip, sample, 1920, 1080, source);
    let back = project_to_source_point(&clip, sample, 1920, 1080, project);
    assert!(
        (back.0 - source.0).abs() < 1e-4,
        "x {} vs {}",
        back.0,
        source.0
    );
    assert!(
        (back.1 - source.1).abs() < 1e-4,
        "y {} vs {}",
        back.1,
        source.1
    );
}
