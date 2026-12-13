//! Byte-for-byte equivalence tests for the compositor hot paths.
//!
//! Each test keeps a copy of the pre-optimisation implementation and asserts
//! the optimised one produces identical output. These are the guard rails for
//! the fast paths in `blit`, `blit_transformed` and the box blur, which are easy
//! to get subtly wrong while looking correct.
use super::*;

fn lcg(seed: &mut u64) -> u8 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (*seed >> 33) as u8
}

fn src_frame(w: u32, h: u32, seed: u64, alpha: bool) -> Vec<u8> {
    let mut seed = seed;
    let mut out = vec![0u8; (w * h * 4) as usize];
    for px in out.chunks_exact_mut(4) {
        px[0] = lcg(&mut seed);
        px[1] = lcg(&mut seed);
        px[2] = lcg(&mut seed);
        px[3] = if alpha { lcg(&mut seed) } else { 255 };
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn reference_blit(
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
                let out_idx = dx * 4;
                if out_idx + 3 >= row.len() {
                    continue;
                }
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
                let keyed = chroma.alpha(b, g, r);
                let src_alpha = if opaque { 1.0 } else { a / 255.0 };
                let alpha = src_alpha * opacity * keyed;
                if alpha <= 0.001 {
                    continue;
                }
                if alpha >= 0.999
                    && blend_mode == BlendMode::Normal
                    && (brightness.abs() < 1e-4)
                    && (contrast - 1.0).abs() < 1e-4
                    && (saturation - 1.0).abs() < 1e-4
                {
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

fn time<F: FnMut()>(iters: usize, mut f: F) -> f64 {
    // Warm up, then take the best of three runs to reduce scheduler noise.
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
fn bench_hot_paths() {
    let (dw, dh) = (1920u32, 1080u32);
    let src = src_frame(dw, dh, 5, false);
    let ch = chroma(false, [0, 255, 0], 0.2, 0.05);
    let rect = (0, 0, dw, dh);
    let mut dst = vec![0u8; (dw * dh * 4) as usize];
    let old = time(20, || {
        reference_blit(
            &mut dst,
            dw,
            dh,
            &src,
            dw,
            dh,
            rect,
            1.0,
            true,
            BlendMode::Normal,
            0.0,
            1.0,
            1.0,
            ch,
        )
    });
    let new = time(20, || {
        blit(
            &mut dst,
            dw,
            dh,
            &src,
            dw,
            dh,
            rect,
            1.0,
            true,
            BlendMode::Normal,
            0.0,
            1.0,
            1.0,
            ch,
        )
    });
    println!(
        "blit 1080p opaque plain: old {:.2} ms -> new {:.2} ms",
        old * 1e3,
        new * 1e3
    );

    let old = time(20, || {
        reference_blit(
            &mut dst,
            dw,
            dh,
            &src,
            dw,
            dh,
            rect,
            0.6,
            true,
            BlendMode::Overlay,
            0.2,
            1.2,
            0.7,
            ch,
        )
    });
    let new = time(20, || {
        blit(
            &mut dst,
            dw,
            dh,
            &src,
            dw,
            dh,
            rect,
            0.6,
            true,
            BlendMode::Overlay,
            0.2,
            1.2,
            0.7,
            ch,
        )
    });
    println!(
        "blit 1080p blended+fx:   old {:.2} ms -> new {:.2} ms",
        old * 1e3,
        new * 1e3
    );

    // Half-size source scaled up, the "preview at reduced resolution" case.
    let src_small = src_frame(960, 540, 6, false);
    let old = time(20, || {
        reference_blit(
            &mut dst,
            dw,
            dh,
            &src_small,
            960,
            540,
            rect,
            1.0,
            true,
            BlendMode::Normal,
            0.0,
            1.0,
            1.0,
            ch,
        )
    });
    let new = time(20, || {
        blit(
            &mut dst,
            dw,
            dh,
            &src_small,
            960,
            540,
            rect,
            1.0,
            true,
            BlendMode::Normal,
            0.0,
            1.0,
            1.0,
            ch,
        )
    });
    println!(
        "blit 1080p upscaled:     old {:.2} ms -> new {:.2} ms",
        old * 1e3,
        new * 1e3
    );

    let small = src_frame(640, 360, 7, true);
    let rect = (80u32, 40u32, 480u32, 300u32);
    let mut a = small.clone();
    let mut b = small.clone();
    let old = time(6, || {
        reference_box_blur_into(&small, &mut a, 640, 360, rect, 31, 31);
    });
    let new = time(6, || {
        box_blur_into(&small, &mut b, 640, 360, rect, 31, 31);
    });
    println!(
        "box blur 480x300 k31:    old {:.2} ms -> new {:.2} ms",
        old * 1e3,
        new * 1e3
    );

    // Small mask on a wide frame: this is the case the restricted prefix sum
    // is for (a blur gizmo over a small part of a 1080p frame).
    let wide = src_frame(1920, 1080, 8, true);
    let mut a = wide.clone();
    let mut b = wide.clone();
    let rect = (600u32, 400u32, 700u32, 500u32);
    let old = time(6, || {
        reference_box_blur_into(&wide, &mut a, 1920, 1080, rect, 25, 25);
    });
    let new = time(6, || {
        box_blur_into(&wide, &mut b, 1920, 1080, rect, 25, 25);
    });
    assert_eq!(a, b);
    println!(
        "box blur 100x100/1080p:  old {:.2} ms -> new {:.2} ms",
        old * 1e3,
        new * 1e3
    );
}

fn chroma(enabled: bool, colour: [u8; 3], tol: f32, soft: f32) -> Chroma {
    Chroma {
        enabled,
        key: colour,
        tolerance: tol,
        softness: soft,
    }
}

#[test]
fn blit_matches_previous_implementation() {
    let (dw, dh) = (64u32, 48u32);
    let cases: Vec<Rect> = vec![
        (0, 0, 64, 48),
        (0, 0, 32, 24),
        (8, 4, 40, 30),
        (-10, -6, 40, 30),
        (20, 10, 60, 50),
        (0, 0, 128, 96),
    ];
    let blends = [
        BlendMode::Normal,
        BlendMode::Add,
        BlendMode::Screen,
        BlendMode::Multiply,
        BlendMode::Overlay,
        BlendMode::Darken,
        BlendMode::Lighten,
    ];
    for &rect in &cases {
        for &src_w in &[32u32, 40, 64, 128] {
            let src_h = (src_w as f32 * rect.3 as f32 / rect.2.max(1) as f32) as u32;
            for &alpha in &[true, false] {
                let src = src_frame(src_w, src_h.max(1), 12345 + src_w as u64, alpha);
                for &opacity in &[1.0f32, 0.6, 0.25] {
                    for &opaque in &[true, false] {
                        for &blend in &blends {
                            for &(bri, con, sat) in &[(0.0f32, 1.0f32, 1.0f32), (0.2, 1.4, 0.5)] {
                                for &key in &[None, Some([10u8, 200, 30])] {
                                    let ch = key
                                        .map(|k| chroma(true, k, 0.25, 0.1))
                                        .unwrap_or(chroma(false, [0, 255, 0], 0.2, 0.05));
                                    let mut a = vec![7u8; (dw * dh * 4) as usize];
                                    let mut b = a.clone();
                                    for (i, px) in a.chunks_exact_mut(4).enumerate() {
                                        px[3] = (i % 251) as u8;
                                    }
                                    b.copy_from_slice(&a);
                                    reference_blit(
                                        &mut a,
                                        dw,
                                        dh,
                                        &src,
                                        src_w,
                                        src_h.max(1),
                                        rect,
                                        opacity,
                                        opaque,
                                        blend,
                                        bri,
                                        con,
                                        sat,
                                        ch,
                                    );
                                    blit(
                                        &mut b,
                                        dw,
                                        dh,
                                        &src,
                                        src_w,
                                        src_h.max(1),
                                        rect,
                                        opacity,
                                        opaque,
                                        blend,
                                        bri,
                                        con,
                                        sat,
                                        ch,
                                    );
                                    assert_eq!(
                                        a, b,
                                        "rect {:?} src {}x{} blend {:?}",
                                        rect, src_w, src_h, blend
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn reference_blit_transformed(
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
    let (rx, ry, rw, rh) = rect;
    if sw == 0 || sh == 0 || rw == 0 || rh == 0 || scale <= 0.0 || opacity <= 0.001 {
        return;
    }
    let center_x = rx as f32 + rw as f32 * 0.5 + offset_x;
    let center_y = ry as f32 + rh as f32 * 0.5 + offset_y;
    let theta = rotation.to_radians();
    let cos = theta.cos();
    let sin = theta.sin();
    let half_w = rw as f32 * scale * 0.5;
    let half_h = rh as f32 * scale * 0.5;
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
        let px = center_x + cx * cos - cy * sin;
        let py = center_y + cx * sin + cy * cos;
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
    let inv_scale = 1.0 / scale;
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
                let lx = ox * cos + oy * sin;
                let ly = -ox * sin + oy * cos;
                let u = lx * inv_scale + rw as f32 * 0.5;
                let v = ly * inv_scale + rh as f32 * 0.5;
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
                let keyed = chroma.alpha(sample[0], sample[1], sample[2]);
                let alpha = if opaque {
                    opacity * keyed
                } else {
                    (sample[3] / 255.0) * opacity * keyed
                };
                if alpha <= 0.001 {
                    continue;
                }
                let out = dx as usize * 4;
                if alpha >= 0.999
                    && blend_mode == BlendMode::Normal
                    && brightness.abs() < 1e-4
                    && (contrast - 1.0).abs() < 1e-4
                    && (saturation - 1.0).abs() < 1e-4
                {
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

#[test]
fn transformed_blit_matches_previous_implementation() {
    let (dw, dh) = (64u32, 48u32);
    let (sw, sh) = (48u32, 36u32);
    let src = src_frame(sw, sh, 999, true);
    let mut base = vec![9u8; (dw * dh * 4) as usize];
    for (i, px) in base.chunks_exact_mut(4).enumerate() {
        px[3] = (i * 7 % 256) as u8;
    }
    for &(scale, rot, ox, oy) in &[
        (1.0f32, 0.0f32, 0.0f32, 0.0f32),
        (1.3, 25.0, 4.0, -3.0),
        (0.6, -70.0, -6.0, 8.0),
        (2.2, 180.0, 0.0, 0.0),
        (1.0, 8.0, 2.0, 2.0),
    ] {
        for &(bri, con, sat) in &[(0.0f32, 1.0f32, 1.0f32), (-0.15, 0.8, 1.6)] {
            for &blend in &[BlendMode::Normal, BlendMode::Screen] {
                for &opacity in &[1.0f32, 0.4] {
                    let mut a = base.clone();
                    let mut b = base.clone();
                    let ch = chroma(false, [0, 255, 0], 0.2, 0.05);
                    let rect = (6, 5, 40, 30);
                    reference_blit_transformed(
                        &mut a, dw, dh, &src, sw, sh, rect, opacity, false, scale, rot, ox, oy,
                        blend, bri, con, sat, ch,
                    );
                    blit_transformed(
                        &mut b, dw, dh, &src, sw, sh, rect, opacity, false, scale, rot, ox, oy,
                        blend, bri, con, sat, ch,
                    );
                    assert_eq!(a, b, "scale {scale} rot {rot} blend {blend:?}");
                }
            }
        }
    }
}

fn reference_box_blur_into(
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
    temp.par_chunks_mut(row_w * 4)
        .enumerate()
        .for_each(|(row, out_row)| {
            let y = hy0 as usize + row;
            let src_row = &source[y * stride..(y + 1) * stride];
            let mut prefix = vec![[0u64; 4]; row_w + 1];
            let mut running = [0u64; 4];
            for i in 0..row_w {
                for channel in 0..4 {
                    running[channel] += src_row[i * 4 + channel] as u64;
                    prefix[i + 1][channel] = running[channel];
                }
            }
            for x in vx0..vx1 {
                let left = (x as i32 - rx).max(0) as usize;
                let right = (x as i32 + rx).min(width as i32 - 1) as usize;
                let count = (right - left + 1) as u64;
                let out = x as usize * 4;
                for channel in 0..4 {
                    out_row[out + channel] =
                        ((prefix[right + 1][channel] - prefix[left][channel]) / count) as u8;
                }
            }
        });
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
            let mut sum = [0u64; 4];
            for y in top..=bottom {
                let input = ((y - hy0 as usize) * row_w + x) * 4;
                for channel in 0..4 {
                    sum[channel] += temp[input + channel] as u64;
                }
            }
            let mut previous_bottom = bottom;
            let mut count = (bottom - top + 1) as u64;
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
                        sum[channel] -= temp[input + channel] as u64;
                    }
                }
                let next_bottom = (y as i32 + ry).min(height as i32 - 1) as usize;
                if next_bottom > previous_bottom {
                    for add_y in previous_bottom + 1..=next_bottom {
                        let input = ((add_y - hy0 as usize) * row_w + x) * 4;
                        for channel in 0..4 {
                            sum[channel] += temp[input + channel] as u64;
                        }
                    }
                }
                previous_bottom = next_bottom;
                let next_top = (y as i32 - ry).max(0) as usize;
                count = (next_bottom - next_top + 1) as u64;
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

#[test]
fn box_blur_matches_previous_implementation() {
    let (w, h) = (96u32, 72u32);
    let src = src_frame(w, h, 424242, true);
    for &(kx, ky) in &[(3u32, 3u32), (5, 9), (11, 15), (33, 3), (99, 99)] {
        for &rect in &[
            (0u32, 0u32, w, h),
            (10, 8, 60, 50),
            (0, 0, 30, 20),
            (w - 12, h - 10, w, h),
        ] {
            let mut a = src.clone();
            let mut b = src.clone();
            reference_box_blur_into(&src, &mut a, w, h, rect, kx, ky);
            box_blur_into(&src, &mut b, w, h, rect, kx, ky);
            assert_eq!(a, b, "rect {rect:?} kernel {kx}x{ky}");
        }
    }
}

#[test]
fn viewport_blur_matches_previous_implementation() {
    let (w, h) = (80u32, 60u32);
    let mut project = Project::new("t");
    project.width = 160;
    project.height = 120;
    let view = FrameView::new(&project, w, h);
    for &shape in &[BlurShape::Rectangle, BlurShape::Ellipse] {
        for &kind in &[BlurType::Box, BlurType::Gaussian] {
            for &kernel in &[3u32, 9, 21] {
                let region = BlurRegion {
                    x: 0.2,
                    y: 0.15,
                    w: 0.5,
                    h: 0.6,
                    kernel,
                    shape,
                    kind,
                };
                let src = src_frame(w, h, 777, true);
                let mut a = src.clone();
                let mut b = src.clone();
                // New implementation.
                apply_viewport_blur(&mut b, w, h, region, view);
                // Reference: same math, per-pixel mask evaluation.
                let region_c = region.clamped();
                let rx0 = ((region_c.x * view.full_w as f32 - view.crop_x) * view.scale_x)
                    .floor()
                    .max(0.0) as i32;
                let ry0 = ((region_c.y * view.full_h as f32 - view.crop_y) * view.scale_y)
                    .floor()
                    .max(0.0) as i32;
                let rx1 = (((region_c.x + region_c.w) * view.full_w as f32 - view.crop_x)
                    * view.scale_x)
                    .ceil()
                    .min(w as f32) as i32;
                let ry1 = (((region_c.y + region_c.h) * view.full_h as f32 - view.crop_y)
                    * view.scale_y)
                    .ceil()
                    .min(h as f32) as i32;
                let rw = (rx1 - rx0) as f32;
                let rh = (ry1 - ry0) as f32;
                let kx = ((region_c.kernel as f32 * view.scale_x).round() as u32).clamp(3, 99) | 1;
                let ky = ((region_c.kernel as f32 * view.scale_y).round() as u32).clamp(3, 99) | 1;
                let blurred = match region_c.kind {
                    BlurType::Box => box_blur(
                        &src,
                        w,
                        h,
                        (rx0 as u32, ry0 as u32, rx1 as u32, ry1 as u32),
                        kx,
                        ky,
                    ),
                    BlurType::Gaussian => gaussian_blur(
                        &src,
                        w,
                        h,
                        (rx0 as u32, ry0 as u32, rx1 as u32, ry1 as u32),
                        kx,
                        ky,
                    ),
                };
                let stride = w as usize * 4;
                for y in ry0..ry1 {
                    let row = &mut a[y as usize * stride..(y as usize + 1) * stride];
                    for x in rx0..rx1 {
                        let coverage = match region_c.shape {
                            BlurShape::Rectangle => 1.0,
                            BlurShape::Ellipse => {
                                let nx = (x as f32 + 0.5 - (rx0 as f32 + rw * 0.5))
                                    / (rw * 0.5).max(0.5);
                                let ny = (y as f32 + 0.5 - (ry0 as f32 + rh * 0.5))
                                    / (rh * 0.5).max(0.5);
                                let distance = (nx * nx + ny * ny).sqrt();
                                ((1.0 - distance) * rw.min(rh) * 0.5 + 0.5).clamp(0.0, 1.0)
                            }
                        };
                        if coverage <= 0.0 {
                            continue;
                        }
                        let index = (y as usize * w as usize + x as usize) * 4;
                        for channel in 0..4 {
                            let original = row[x as usize * 4 + channel] as f32;
                            let value = blurred[index + channel] as f32;
                            row[x as usize * 4 + channel] =
                                (original + (value - original) * coverage).round() as u8;
                        }
                    }
                }
                assert_eq!(a, b, "shape {shape:?} kind {kind:?} kernel {kernel}");
            }
        }
    }
}
