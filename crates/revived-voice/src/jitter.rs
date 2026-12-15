//! Per-peer jitter buffer with packet-loss concealment (PLC) and multi-speaker stereo mixer.

use std::collections::BTreeMap;

use crate::codec::decode_frame;
use crate::spatial::{stereo_gains, SpatialListener};
use crate::FRAME_SAMPLES;

/// Target playout delay in 20 ms frames (3 frames = 60 ms).
pub const TARGET_DELAY_FRAMES: usize = 3;
/// Maximum buffered frames per speaker before old ones are dropped.
const MAX_BUFFERED_FRAMES: usize = 12;
/// Consecutive missing frames concealed by fade-out before the speaker goes silent.
const MAX_PLC_FRAMES: u8 = 4;

fn seq_diff(a: u16, b: u16) -> i32 {
    (a.wrapping_sub(b) as i16) as i32
}

#[derive(Clone)]
struct BufferedFrame {
    samples: [i16; FRAME_SAMPLES],
    is_radio: bool,
}

/// Reorders UDP voice frames for a single remote speaker and conceals brief packet loss.
pub struct JitterBuffer {
    frames: BTreeMap<i32, BufferedFrame>,
    next_seq: Option<u16>,
    priming: bool,
    last_frame: [i16; FRAME_SAMPLES],
    plc_run: u8,
    last_is_radio: bool,
    active_ttl: u8,
}

impl Default for JitterBuffer {
    fn default() -> Self {
        Self {
            frames: BTreeMap::new(),
            next_seq: None,
            priming: true,
            last_frame: [0; FRAME_SAMPLES],
            plc_run: 0,
            last_is_radio: false,
            active_ttl: 0,
        }
    }
}

impl JitterBuffer {
    pub fn push(&mut self, seq: u16, is_radio: bool, encoded: &[u8]) {
        let Some(samples) = decode_frame(encoded) else { return };
        let anchor = match self.next_seq {
            Some(n) => n,
            None => {
                self.next_seq = Some(seq);
                self.priming = true;
                seq
            }
        };
        let rel = seq_diff(seq, anchor);
        if rel < 0 {
            // Too late (already played past it), unless it's a huge jump (restarted speaker).
            if rel < -64 {
                self.frames.clear();
                self.next_seq = Some(seq);
                self.priming = true;
                self.frames.insert(0, BufferedFrame { samples, is_radio });
            }
            return;
        }
        if rel > 64 {
            // Big jump forward: resync playout head.
            self.frames.clear();
            self.next_seq = Some(seq);
            self.priming = true;
            self.frames.insert(0, BufferedFrame { samples, is_radio });
            return;
        }
        self.frames.insert(rel, BufferedFrame { samples, is_radio });
        while self.frames.len() > MAX_BUFFERED_FRAMES {
            if let Some(&first_key) = self.frames.keys().next() {
                self.frames.remove(&first_key);
                if let Some(n) = self.next_seq {
                    self.next_seq = Some(n.wrapping_add(1));
                }
            }
        }
    }

    /// Pops the next 20 ms frame (`(samples, is_radio)`), or `None` if this speaker is currently silent.
    pub fn pop_frame(&mut self) -> Option<([i16; FRAME_SAMPLES], bool)> {
        if self.priming {
            if self.frames.len() < TARGET_DELAY_FRAMES {
                self.active_ttl = self.active_ttl.saturating_sub(1);
                return None;
            }
            self.priming = false;
        }

        let next = self.next_seq?;
        if let Some(frame) = self.frames.remove(&0) {
            self.advance_keys();
            self.next_seq = Some(next.wrapping_add(1));
            self.last_frame = frame.samples;
            self.last_is_radio = frame.is_radio;
            self.plc_run = 0;
            self.active_ttl = 12; // ~240 ms speaking indicator hold
            return Some((frame.samples, frame.is_radio));
        }

        // Missing frame: fade out previous frame for up to MAX_PLC_FRAMES, then go back to priming.
        if !self.frames.is_empty() && self.plc_run < MAX_PLC_FRAMES {
            self.advance_keys();
            self.next_seq = Some(next.wrapping_add(1));
            self.plc_run += 1;
            let atten = 1.0 - (f32::from(self.plc_run) / f32::from(MAX_PLC_FRAMES + 1));
            let mut concealed = [0i16; FRAME_SAMPLES];
            for (dst, &src) in concealed.iter_mut().zip(self.last_frame.iter()) {
                *dst = (f32::from(src) * atten) as i16;
            }
            return Some((concealed, self.last_is_radio));
        }

        self.priming = true;
        self.next_seq = None;
        self.frames.clear();
        self.plc_run = 0;
        self.active_ttl = self.active_ttl.saturating_sub(1);
        None
    }

    fn advance_keys(&mut self) {
        let old = std::mem::take(&mut self.frames);
        for (k, v) in old {
            if k > 0 {
                self.frames.insert(k - 1, v);
            }
        }
    }

    pub fn is_talking(&self) -> bool {
        self.active_ttl > 0
    }
}

/// Mixes all active remote speakers into interleaved stereo `f32` frames at 16 kHz.
#[derive(Default)]
pub struct VoiceMixer {
    peers: BTreeMap<u8, JitterBuffer>,
}

impl VoiceMixer {
    pub fn push_packet(&mut self, sender: u8, seq: u16, is_radio: bool, data: &[u8]) {
        self.peers.entry(sender).or_default().push(seq, is_radio, data);
    }

    pub fn remove_peer(&mut self, id: u8) {
        self.peers.remove(&id);
    }

    pub fn clear(&mut self) {
        self.peers.clear();
    }

    /// Produces one 20 ms (`FRAME_SAMPLES * 2` interleaved L/R) stereo `f32` buffer at 16 kHz.
    pub fn mix_frame(
        &mut self,
        listener: &SpatialListener,
        peer_positions: &BTreeMap<u8, [f64; 3]>,
        max_range_m: f32,
        master_gain: f32,
    ) -> [f32; FRAME_SAMPLES * 2] {
        let mut stereo = [0.0f32; FRAME_SAMPLES * 2];
        for (&id, buf) in &mut self.peers {
            let Some((pcm, is_radio)) = buf.pop_frame() else { continue };
            let (gl, gr) = if is_radio {
                (0.85 * master_gain, 0.85 * master_gain)
            } else if let Some(&pos) = peer_positions.get(&id) {
                let (l, r) = stereo_gains(listener, pos, max_range_m);
                (l * master_gain, r * master_gain)
            } else {
                (0.0, 0.0)
            };
            if gl <= 1e-4 && gr <= 1e-4 {
                continue;
            }
            for i in 0..FRAME_SAMPLES {
                let s = f32::from(pcm[i]) / 32768.0;
                stereo[i * 2] += s * gl;
                stereo[i * 2 + 1] += s * gr;
            }
        }
        // Soft limiter to prevent harsh clipping when several players talk at once.
        for s in &mut stereo {
            *s = s.clamp(-1.0, 1.0);
        }
        stereo
    }

    /// Returns player ids currently speaking (for name-tag / HUD icons).
    pub fn active_speakers(&self) -> Vec<u8> {
        self.peers.iter().filter(|(_, b)| b.is_talking()).map(|(&id, _)| id).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::encode_frame;

    #[test]
    fn jitter_buffer_reorders_and_conceals_single_drop() {
        let mut jb = JitterBuffer::default();
        let make = |val: i16| encode_frame(&[val; FRAME_SAMPLES]);

        // Arrive out of order: 10, 12, 11 (drop 13), 14
        jb.push(10, false, &make(4000));
        assert!(jb.pop_frame().is_none(), "priming until 3 frames");
        jb.push(12, false, &make(6000));
        jb.push(11, false, &make(5000));
        jb.push(14, false, &make(8000));

        let (f10, _) = jb.pop_frame().unwrap();
        let (f11, _) = jb.pop_frame().unwrap();
        let (f12, _) = jb.pop_frame().unwrap();
        let (f13_plc, _) = jb.pop_frame().unwrap(); // concealed missing seq 13
        let (f14, _) = jb.pop_frame().unwrap();

        assert!(f10[10] < f11[10] && f11[10] < f12[10]);
        assert!(f13_plc[10] > 0 && f13_plc[10] < f12[10], "PLC should attenuate cleanly");
        assert!(f14[10] > f12[10]);
        assert!(jb.is_talking());
    }
}
