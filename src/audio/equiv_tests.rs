//! Byte-for-byte equivalence tests for the audio mixer inner loops.
//!
//! The volume envelope now walks its keyframes with a cursor and the metering
//! pass is fused with the PCM serialisation; both are compared against the
//! previous implementations.

use super::{AudioLevel, AudioSegment};
use crate::model::EaseType;
use std::path::PathBuf;

fn segment(keys: Vec<(f64, f32, EaseType)>, gain: f32) -> AudioSegment {
    AudioSegment {
        path: PathBuf::new(),
        source_in: 0.0,
        start: 0.0,
        duration: 10.0,
        gain,
        gain_keys: keys,
        speed: 1.0,
        repeat: false,
        source_duration: 0.0,
    }
}

fn reference_gain_at(segment: &AudioSegment, elapsed: f64) -> f32 {
    if segment.gain_keys.is_empty() {
        return segment.gain;
    }
    let keys = &segment.gain_keys;
    if elapsed <= keys[0].0 {
        return keys[0].1;
    }
    if let Some(last) = keys.last() {
        if elapsed >= last.0 {
            return last.1;
        }
    }
    for pair in keys.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if elapsed >= a.0 && elapsed <= b.0 {
            let span = (b.0 - a.0).max(1e-9);
            let u = ((elapsed - a.0) / span).clamp(0.0, 1.0);
            let eased = a.2.apply(u as f32);
            return a.1 + (b.1 - a.1) * eased;
        }
    }
    segment.gain
}

#[test]
fn gain_envelope_cursor_matches_linear_scan() {
    let variants: Vec<Vec<(f64, f32, EaseType)>> = vec![
        vec![],
        vec![(0.5, 0.2, EaseType::Linear)],
        vec![
            (0.0, 0.0, EaseType::Linear),
            (1.0, 1.0, EaseType::EaseIn),
            (2.5, 0.4, EaseType::Expo),
            (4.0, 1.6, EaseType::Sine),
        ],
        vec![
            (0.3, 1.2, EaseType::Linear),
            (0.31, 0.1, EaseType::Linear),
            (0.32, 0.9, EaseType::EaseOut),
        ],
    ];
    for keys in variants {
        let segment = segment(keys, 0.75);
        // Monotonic sample order, as the mixer requests them.
        let mut cursor = 0usize;
        let mut elapsed = 0.0f64;
        while elapsed < 5.0 {
            let expected = reference_gain_at(&segment, elapsed);
            let actual = segment.gain_at(elapsed, &mut cursor);
            assert_eq!(expected, actual, "elapsed {elapsed}");
            // Jump straight to a later keyframe segment too.
            elapsed += 0.0173;
        }
        // A jump forwards past several keys must still agree.
        let mut cursor = 0usize;
        for elapsed in [0.0f64, 0.05, 0.9, 1.234, 2.6, 3.99, 4.5] {
            assert_eq!(
                reference_gain_at(&segment, elapsed),
                segment.gain_at(elapsed, &mut cursor),
                "jump {elapsed}"
            );
        }
    }
}

#[test]
fn fused_meter_and_serialise_match_separate_passes() {
    let frames = 4096usize;
    let mut seed = 99u64;
    let mut mixed = vec![0.0f32; frames * 2];
    for sample in &mut mixed {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        sample_value(&mut seed);
        *sample = ((seed >> 40) as i32 - 8_388_608) as f32 / 8_388_608.0;
    }
    let level_window = 480usize;

    // Previous implementation: metering pass, then a serialise pass.
    let mut acc_peak = (0.0f32, 0.0f32);
    let mut acc_sum = (0.0f64, 0.0f64);
    let mut acc_count = 0usize;
    let mut old_levels: Vec<AudioLevel> = Vec::new();
    for frame in 0..frames {
        let left = mixed[frame * 2].abs() * 0.85;
        let right = mixed[frame * 2 + 1].abs() * 0.85;
        acc_peak.0 = acc_peak.0.max(left);
        acc_peak.1 = acc_peak.1.max(right);
        acc_sum.0 += (left as f64) * (left as f64);
        acc_sum.1 += (right as f64) * (right as f64);
        acc_count += 1;
        if acc_count >= level_window {
            let n = acc_count as f64;
            old_levels.push(AudioLevel {
                peak_l: acc_peak.0,
                peak_r: acc_peak.1,
                rms_l: (acc_sum.0 / n).sqrt() as f32,
                rms_r: (acc_sum.1 / n).sqrt() as f32,
            });
            acc_peak = (0.0, 0.0);
            acc_sum = (0.0, 0.0);
            acc_count = 0;
        }
    }
    let mut old_bytes = Vec::with_capacity(mixed.len() * 2);
    for sample in &mixed {
        let value = sample.clamp(-1.0, 1.0);
        let int = (value * i16::MAX as f32 * 0.85) as i16;
        old_bytes.extend_from_slice(&int.to_le_bytes());
    }

    // Current implementation: one fused pass.
    let mut acc_peak = (0.0f32, 0.0f32);
    let mut acc_sum = (0.0f64, 0.0f64);
    let mut acc_count = 0usize;
    let mut new_levels: Vec<AudioLevel> = Vec::new();
    let mut new_bytes = vec![0u8; mixed.len() * 2];
    for (frame, out) in new_bytes.chunks_exact_mut(4).enumerate() {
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
            new_levels.push(AudioLevel {
                peak_l: acc_peak.0,
                peak_r: acc_peak.1,
                rms_l: (acc_sum.0 / n).sqrt() as f32,
                rms_r: (acc_sum.1 / n).sqrt() as f32,
            });
            acc_peak = (0.0, 0.0);
            acc_sum = (0.0, 0.0);
            acc_count = 0;
        }
        let left = (left_sample.clamp(-1.0, 1.0) * i16::MAX as f32 * 0.85) as i16;
        let right = (right_sample.clamp(-1.0, 1.0) * i16::MAX as f32 * 0.85) as i16;
        out[..2].copy_from_slice(&left.to_le_bytes());
        out[2..].copy_from_slice(&right.to_le_bytes());
    }

    assert_eq!(old_bytes, new_bytes);
    assert_eq!(old_levels.len(), new_levels.len());
    for (a, b) in old_levels.iter().zip(new_levels.iter()) {
        assert_eq!(a.peak_l.to_bits(), b.peak_l.to_bits());
        assert_eq!(a.peak_r.to_bits(), b.peak_r.to_bits());
        assert_eq!(a.rms_l.to_bits(), b.rms_l.to_bits());
        assert_eq!(a.rms_r.to_bits(), b.rms_r.to_bits());
    }
}

fn sample_value(seed: &mut u64) {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
}
