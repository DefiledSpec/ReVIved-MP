//! Wideband 16 kHz IMA-ADPCM voice codec + linear resampler (zero external C/cmake dependencies).

use crate::{ADPCM_FRAME_BYTES, FRAME_SAMPLES};

const INDEX_TABLE: [i8; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

const STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97,
    107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724, 796,
    876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871,
    5358, 5894, 6484, 7132, 7845, 8630, 9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623,
    27086, 29794, 32767,
];

/// Encodes one 20 ms (`320` sample, 16 kHz) mono PCM frame into a self-contained `164`-byte IMA-ADPCM packet.
/// Each packet carries its own initial predictor and step index so dropped UDP packets never corrupt later frames.
pub fn encode_frame(pcm: &[i16; FRAME_SAMPLES]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ADPCM_FRAME_BYTES);
    let mut predictor = i32::from(pcm[0]);
    let mut index: i32 = initial_step_index(pcm);

    out.extend_from_slice(&(predictor as i16).to_le_bytes());
    out.push(index as u8);
    out.push(0);

    for pair in pcm.chunks_exact(2) {
        let lo = encode_nibble(i32::from(pair[0]), &mut predictor, &mut index);
        let hi = encode_nibble(i32::from(pair[1]), &mut predictor, &mut index);
        out.push((lo & 0x0F) | ((hi & 0x0F) << 4));
    }
    out
}

/// Decodes a `164`-byte IMA-ADPCM packet back into `320` mono `i16` samples.
pub fn decode_frame(bytes: &[u8]) -> Option<[i16; FRAME_SAMPLES]> {
    if bytes.len() != ADPCM_FRAME_BYTES {
        return None;
    }
    let mut predictor = i32::from(i16::from_le_bytes([bytes[0], bytes[1]]));
    let mut index = i32::from(bytes[2].min(88));
    let mut out = [0i16; FRAME_SAMPLES];

    for (i, &b) in bytes[4..].iter().enumerate() {
        out[i * 2] = decode_nibble(b & 0x0F, &mut predictor, &mut index);
        out[i * 2 + 1] = decode_nibble((b >> 4) & 0x0F, &mut predictor, &mut index);
    }
    Some(out)
}

fn initial_step_index(pcm: &[i16; FRAME_SAMPLES]) -> i32 {
    let peak = pcm.iter().map(|&s| i32::from(s).abs()).max().unwrap_or(0);
    let target = (peak / 4).max(7);
    STEP_TABLE.iter().position(|&s| s >= target).unwrap_or(88) as i32
}

fn encode_nibble(sample: i32, predictor: &mut i32, index: &mut i32) -> u8 {
    let step = STEP_TABLE[*index as usize];
    let mut diff = sample - *predictor;
    let mut code: u8 = 0;
    if diff < 0 {
        code = 8;
        diff = -diff;
    }
    let mut vpdiff = step >> 3;
    if diff >= step {
        code |= 4;
        diff -= step;
        vpdiff += step;
    }
    if diff >= (step >> 1) {
        code |= 2;
        diff -= step >> 1;
        vpdiff += step >> 1;
    }
    if diff >= (step >> 2) {
        code |= 1;
        vpdiff += step >> 2;
    }
    if code & 8 != 0 {
        *predictor -= vpdiff;
    } else {
        *predictor += vpdiff;
    }
    *predictor = (*predictor).clamp(-32768, 32767);
    *index = (*index + i32::from(INDEX_TABLE[code as usize])).clamp(0, 88);
    code
}

fn decode_nibble(code: u8, predictor: &mut i32, index: &mut i32) -> i16 {
    let step = STEP_TABLE[*index as usize];
    let mut vpdiff = step >> 3;
    if code & 4 != 0 {
        vpdiff += step;
    }
    if code & 2 != 0 {
        vpdiff += step >> 1;
    }
    if code & 1 != 0 {
        vpdiff += step >> 2;
    }
    if code & 8 != 0 {
        *predictor -= vpdiff;
    } else {
        *predictor += vpdiff;
    }
    *predictor = (*predictor).clamp(-32768, 32767);
    *index = (*index + i32::from(INDEX_TABLE[code as usize])).clamp(0, 88);
    *predictor as i16
}

/// Linear resampler for converting mono `f32` audio between `in_rate` and `out_rate`.
pub fn resample_mono(input: &[f32], in_rate: u32, out_rate: u32, out: &mut Vec<f32>) {
    if input.is_empty() || in_rate == 0 || out_rate == 0 {
        return;
    }
    if in_rate == out_rate {
        out.extend_from_slice(input);
        return;
    }
    let ratio = in_rate as f64 / out_rate as f64;
    let out_len = ((input.len() as f64) / ratio).round().max(1.0) as usize;
    out.reserve(out_len);
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = (pos as usize).min(input.len() - 1);
        let next = (idx + 1).min(input.len() - 1);
        let frac = (pos - idx as f64) as f32;
        out.push(input[idx] * (1.0 - frac) + input[next] * frac);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adpcm_round_trips_sine_wave_cleanly() {
        let mut pcm = [0i16; FRAME_SAMPLES];
        for (i, s) in pcm.iter_mut().enumerate() {
            let t = i as f32 / crate::SAMPLE_RATE as f32;
            *s = ((t * 440.0 * std::f32::consts::TAU).sin() * 16_000.0) as i16;
        }
        let encoded = encode_frame(&pcm);
        assert_eq!(encoded.len(), ADPCM_FRAME_BYTES);
        let decoded = decode_frame(&encoded).unwrap();
        let mse: f64 = pcm
            .iter()
            .zip(decoded.iter())
            .map(|(&a, &b)| {
                let d = f64::from(a) - f64::from(b);
                d * d
            })
            .sum::<f64>()
            / FRAME_SAMPLES as f64;
        let rms_err = mse.sqrt();
        assert!(rms_err < 900.0, "ADPCM RMS error too high: {rms_err}");
    }

    #[test]
    fn linear_resampler_preserves_length_ratio() {
        let input = vec![0.5f32; 960]; // 20 ms @ 48 kHz
        let mut out = Vec::new();
        resample_mono(&input, 48_000, 16_000, &mut out);
        assert_eq!(out.len(), 320);
        assert!((out[160] - 0.5).abs() < 1e-4);
    }
}
