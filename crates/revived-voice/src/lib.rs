//! Pure-Rust voice DSP pipeline for MyVived (Phase 4):
//! - Wideband 16 kHz / 20 ms (`FRAME_SAMPLES = 320`) IMA-ADPCM codec (`164` bytes/frame)
//! - Linear mono resampler between device sample rates (e.g. 48 kHz / 44.1 kHz) and 16 kHz
//! - Per-peer jitter buffer with packet-loss concealment (PLC) and multi-speaker stereo mixer
//! - 3D distance rolloff + equal-power stereo panning and Voice Activity Detection (VAD)

pub mod codec;
pub mod jitter;
pub mod spatial;

pub const SAMPLE_RATE: u32 = 16_000;
pub const FRAME_MS: u32 = 20;
pub const FRAME_SAMPLES: usize = (SAMPLE_RATE as usize * FRAME_MS as usize) / 1000; // 320 samples
pub const ADPCM_FRAME_BYTES: usize = 4 + FRAME_SAMPLES / 2; // 164 bytes
