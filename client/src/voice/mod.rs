//! Client proximity & radio voice audio engine (MyVived Phase 4).
//!
//! Runs completely off the game thread:
//! - Captures microphone input via Windows WASAPI (`cpal`), resamples to 16 kHz mono, gates via
//!   Push-to-Talk (default `N`, configurable with `REVIVED_VOICE_KEY`) or VAD (`REVIVED_VOICE_MODE=vad`),
//!   encodes 20 ms IMA-ADPCM frames, and queues them into `game::VOICE_OUT` for the net thread.
//! - Pulls incoming frames from `game::VOICE_IN`, mixes all active speakers with 3D stereo spatialization
//!   from `game::VOICE_SPATIAL` via `revived_voice::jitter::VoiceMixer`, and plays to the default output device.

#[cfg(windows)]
pub fn start(log: impl Fn(String) + Send + 'static) {
    let _ = std::thread::Builder::new()
        .name("revived-voice".into())
        .spawn(move || win::run(log));
}

#[cfg(not(windows))]
pub fn start(_log: impl Fn(String) + Send + 'static) {}

#[cfg(windows)]
mod win {
    use std::collections::VecDeque;
    use std::sync::atomic::Ordering::Relaxed;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use revived_proto::voice_flags;
    use revived_voice::codec::{encode_frame, resample_mono};
    use revived_voice::jitter::VoiceMixer;
    use revived_voice::spatial::{SpatialListener, VadGate};
    use revived_voice::{FRAME_SAMPLES, SAMPLE_RATE};

    #[link(name = "user32")]
    extern "system" {
        fn GetAsyncKeyState(key: i32) -> i16;
    }

    fn ptt_vk() -> i32 {
        std::env::var("REVIVED_VOICE_KEY")
            .ok()
            .and_then(|s| crate::plugins::parse_key_name(&s))
            .map(i32::from)
            .unwrap_or(0x4E) // 'N'
    }

    pub fn run(log: impl Fn(String)) {
        let host = cpal::default_host();
        let vad_mode = std::env::var("REVIVED_VOICE_MODE")
            .ok()
            .is_some_and(|v| v.eq_ignore_ascii_case("vad"));
        let ptt_key = ptt_vk();

        // 1. Set up playback stream (receive-only still works even without a microphone).
        let play_buf: Arc<Mutex<VecDeque<f32>>> = Arc::new(Mutex::new(VecDeque::with_capacity(16_384)));
        let (out_rate, out_channels, _out_stream) = match host.default_output_device() {
            Some(dev) => match dev.default_output_config() {
                Ok(cfg) => {
                    let out_rate = cfg.sample_rate();
                    let out_channels = cfg.channels() as usize;
                    let pb = Arc::clone(&play_buf);
                    let stream_cfg: cpal::StreamConfig = cfg.into();
                    match dev.build_output_stream(
                        stream_cfg,
                        move |data: &mut [f32], _| {
                            let Ok(mut q) = pb.try_lock() else {
                                data.fill(0.0);
                                return;
                            };
                            for sample in data.iter_mut() {
                                *sample = q.pop_front().unwrap_or(0.0);
                            }
                        },
                        |_| {},
                        None,
                    ) {
                        Ok(s) => {
                            let _ = s.play();
                            log(format!("voice: output ready ({out_rate} Hz, {out_channels} ch)"));
                            (out_rate, out_channels, s)
                        }
                        Err(e) => {
                            log(format!("voice: output stream failed ({e}); voice disabled"));
                            return;
                        }
                    }
                }
                Err(e) => {
                    log(format!("voice: no default output config ({e}); voice disabled"));
                    return;
                }
            },
            None => {
                log("voice: no audio output device; voice disabled".into());
                return;
            }
        };

        // 2. Set up microphone capture stream (optional; failures fall back to listen-only).
        let cap_buf: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::with_capacity(4096)));
        let _in_stream = host.default_input_device().and_then(|dev| {
            let cfg = dev.default_input_config().ok()?;
            let in_rate = cfg.sample_rate();
            let in_ch = cfg.channels() as usize;
            let cb = Arc::clone(&cap_buf);
            let stream_cfg: cpal::StreamConfig = cfg.into();
            let stream = dev
                .build_input_stream(
                    stream_cfg,
                    move |data: &[f32], _| {
                        if in_ch == 0 {
                            return;
                        }
                        let mut mono = Vec::with_capacity(data.len() / in_ch);
                        for frame in data.chunks_exact(in_ch) {
                            let sum: f32 = frame.iter().copied().sum();
                            mono.push(sum / in_ch as f32);
                        }
                        let mut resampled = Vec::new();
                        resample_mono(&mono, in_rate, SAMPLE_RATE, &mut resampled);
                        if let Ok(mut q) = cb.try_lock() {
                            if q.len() < SAMPLE_RATE as usize {
                                q.extend_from_slice(&resampled);
                            }
                        }
                    },
                    |_| {},
                    None,
                )
                .ok()?;
            let _ = stream.play();
            log(format!(
                "voice: microphone ready ({in_rate} Hz, mode={})",
                if vad_mode { "vad" } else { "ptt" }
            ));
            Some(stream)
        });

        let mut mixer = VoiceMixer::default();
        let mut vad = VadGate::default();
        let mut seq: u16 = 0;

        loop {
            let joined = crate::game::LOCAL_ID.load(Relaxed) != 0;
            if !joined {
                mixer.clear();
                if let Ok(mut c) = cap_buf.lock() {
                    c.clear();
                }
                if let Ok(mut t) = crate::game::VOICE_TALKING.lock() {
                    t.clear();
                }
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }

            // A. Encode outgoing 20 ms microphone frames when PTT or VAD is active.
            let ptt_down = !crate::ui::input::has_keyboard_focus() && unsafe { GetAsyncKeyState(ptt_key) } < 0;
            let samples: Vec<f32> = cap_buf
                .lock()
                .map(|mut c| {
                    let take = (c.len() / FRAME_SAMPLES) * FRAME_SAMPLES;
                    c.drain(..take).collect()
                })
                .unwrap_or_default();
            for chunk in samples.chunks_exact(FRAME_SAMPLES) {
                let mut pcm = [0i16; FRAME_SAMPLES];
                for (dst, &src) in pcm.iter_mut().zip(chunk.iter()) {
                    *dst = (src.clamp(-1.0, 1.0) * 32767.0) as i16;
                }
                let active = if vad_mode { vad.process(&pcm) } else { ptt_down };
                if active {
                    let encoded = encode_frame(&pcm);
                    seq = seq.wrapping_add(1);
                    if let Ok(mut out) = crate::game::VOICE_OUT.lock() {
                        if out.len() < 32 {
                            out.push_back((seq, voice_flags::PROXIMITY | voice_flags::RADIO, 0, encoded));
                        }
                    }
                }
            }

            // B. Feed incoming network voice frames into the jitter mixer.
            if let Ok(mut incoming) = crate::game::VOICE_IN.lock() {
                while let Some((sender, fseq, flags, _channel, data)) = incoming.pop_front() {
                    let is_radio = flags & voice_flags::RADIO != 0;
                    mixer.push_packet(sender, fseq, is_radio, &data);
                }
            }

            // C. Mix one 20 ms stereo frame and resample to the output device rate.
            let snap = crate::game::VOICE_SPATIAL.lock().map(|s| s.clone()).unwrap_or_default();
            let listener = SpatialListener { pos: snap.listener_pos, right: snap.listener_right };
            let stereo16 = mixer.mix_frame(&listener, &snap.peers, 25.0, 1.0);

            if let Ok(mut talking) = crate::game::VOICE_TALKING.lock() {
                *talking = mixer.active_speakers();
            }

            // Separate L/R, resample each to `out_rate`, interleave for output device.
            let mut l16 = [0.0f32; FRAME_SAMPLES];
            let mut r16 = [0.0f32; FRAME_SAMPLES];
            for i in 0..FRAME_SAMPLES {
                l16[i] = stereo16[i * 2];
                r16[i] = stereo16[i * 2 + 1];
            }
            let mut l_out = Vec::new();
            let mut r_out = Vec::new();
            resample_mono(&l16, SAMPLE_RATE, out_rate, &mut l_out);
            resample_mono(&r16, SAMPLE_RATE, out_rate, &mut r_out);
            let n = l_out.len().min(r_out.len());
            if let Ok(mut q) = play_buf.lock() {
                let max_q = (out_rate as usize / 5) * out_channels; // max ~200 ms queued
                if q.len() < max_q {
                    for i in 0..n {
                        if out_channels == 1 {
                            q.push_back(0.5 * (l_out[i] + r_out[i]));
                        } else {
                            q.push_back(l_out[i]);
                            q.push_back(r_out[i]);
                            for _ in 2..out_channels {
                                q.push_back(0.0);
                            }
                        }
                    }
                }
            }

            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
