//! 3D distance rolloff, equal-power stereo panning, and Voice Activity Detection (VAD).

#[derive(Clone, Copy, Debug, Default)]
pub struct SpatialListener {
    pub pos: [f64; 3],
    /// Unit vector pointing to the listener's right ear in world space.
    pub right: [f32; 3],
}

/// Computes `(left_gain, right_gain)` in `0.0..=1.0` for a speaker at `speaker_pos`.
///
/// - Within `2.0 m`, full volume (`1.0`).
/// - Between `2.0 m` and `max_range_m`, smooth cosine rolloff to `0.0`.
/// - Equal-power stereo panning from the dot product of direction with `listener.right`.
pub fn stereo_gains(listener: &SpatialListener, speaker_pos: [f64; 3], max_range_m: f32) -> (f32, f32) {
    if max_range_m <= 0.0 {
        return (0.0, 0.0);
    }
    let dx = (speaker_pos[0] - listener.pos[0]) as f32;
    let dy = (speaker_pos[1] - listener.pos[1]) as f32;
    let dz = (speaker_pos[2] - listener.pos[2]) as f32;
    let dist = (dx * dx + dy * dy + dz * dz).sqrt();
    if !dist.is_finite() || dist >= max_range_m {
        return (0.0, 0.0);
    }

    let gain = if dist <= 2.0 {
        1.0
    } else {
        let t = ((dist - 2.0) / (max_range_m - 2.0).max(0.1)).clamp(0.0, 1.0);
        0.5 * (1.0 + (t * std::f32::consts::PI).cos())
    };

    let pan = if dist > 0.25 {
        let inv = 1.0 / dist;
        let dot = (dx * inv) * listener.right[0] + (dy * inv) * listener.right[1] + (dz * inv) * listener.right[2];
        dot.clamp(-1.0, 1.0)
    } else {
        0.0
    };

    // Equal-power pan law: angle in [0, pi/2].
    let angle = (pan + 1.0) * 0.25 * std::f32::consts::PI;
    let left = angle.cos() * gain * std::f32::consts::SQRT_2;
    let right = angle.sin() * gain * std::f32::consts::SQRT_2;
    (left.min(1.0), right.min(1.0))
}

/// Simple RMS Voice Activity Detector with hangover frames so speech tails aren't clipped.
#[derive(Clone, Debug)]
pub struct VadGate {
    pub threshold: f32,
    pub hangover_frames: u8,
    hold: u8,
}

impl Default for VadGate {
    fn default() -> Self {
        Self { threshold: 0.015, hangover_frames: 10, hold: 0 }
    }
}

impl VadGate {
    pub fn process(&mut self, samples: &[i16]) -> bool {
        if samples.is_empty() {
            return false;
        }
        let sum_sq: f64 = samples
            .iter()
            .map(|&s| {
                let f = f64::from(s) / 32768.0;
                f * f
            })
            .sum();
        let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
        if rms >= self.threshold {
            self.hold = self.hangover_frames;
            true
        } else if self.hold > 0 {
            self.hold -= 1;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spatial_panning_and_distance_falloff() {
        let listener = SpatialListener { pos: [0.0, 0.0, 0.0], right: [1.0, 0.0, 0.0] };
        // Far away -> silent
        assert_eq!(stereo_gains(&listener, [30.0, 0.0, 0.0], 25.0), (0.0, 0.0));
        // Directly to the right -> right louder than left
        let (l, r) = stereo_gains(&listener, [10.0, 0.0, 0.0], 25.0);
        assert!(r > 0.5 && l < 0.05, "expected right pan: l={l}, r={r}");
        // Directly ahead -> centered
        let (l, r) = stereo_gains(&listener, [0.0, 5.0, 0.0], 25.0);
        assert!((l - r).abs() < 1e-4 && l > 0.8);
    }

    #[test]
    fn vad_gate_triggers_and_holds_hangover() {
        let mut vad = VadGate { threshold: 0.05, hangover_frames: 2, hold: 0 };
        let silence = [0i16; 320];
        let loud = [8000i16; 320];
        assert!(!vad.process(&silence));
        assert!(vad.process(&loud));
        assert!(vad.process(&silence));
        assert!(vad.process(&silence));
        assert!(!vad.process(&silence));
    }
}
