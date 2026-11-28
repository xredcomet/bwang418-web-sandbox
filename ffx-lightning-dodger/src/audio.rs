use crate::state::AppState;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::f32::consts::{PI, TAU};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[cfg(test)]
pub const CANONICAL_SAMPLE_RATE: u32 = 44_100;
const ATTACK_SECS: f32 = 0.006;
const DECAY_SECS: f32 = 0.060;
const SUSTAIN_LEVEL: f32 = 0.80;
const RELEASE_SECS: f32 = 0.010;
const VIBRATO_DELAY_SECS: f32 = 0.150;
const VIBRATO_RAMP_SECS: f32 = 0.100;
const VIBRATO_RATE_HZ: f32 = 5.5;
const VIBRATO_DEPTH: f32 = 0.004;
const PREEMPT_FADE_SECS: f32 = 0.010;

/// Musical events dispatched non-blockingly over `sync_channel` to Thread 4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioEvent {
    Start,
    Stop,
    ClashReset,
    MilestoneFanfare,
}

#[derive(Debug, Clone, Copy)]
struct MonoNote {
    freq_hz: f32,
    gate_ms: u32,
    gap_ms: u32,
}

#[derive(Debug, Clone, Copy)]
struct FanfareStep {
    lead_hz: f32,
    harmony1_hz: f32,
    harmony2_hz: f32,
    bass_hz: Option<f32>,
    gate_ms: u32,
    gap_ms: u32,
}

/// Classic 9-note Final Fantasy Victory Fanfare intro (138 BPM, Eb Major) from §4.4.
const VICTORY_FANFARE_STEPS: [FanfareStep; 9] = [
    // Beat 1 triplets (Eb5 / Bb4 / G4)
    FanfareStep {
        lead_hz: 622.25,
        harmony1_hz: 466.16,
        harmony2_hz: 392.00,
        bass_hz: None,
        gate_ms: 110,
        gap_ms: 35,
    },
    FanfareStep {
        lead_hz: 622.25,
        harmony1_hz: 466.16,
        harmony2_hz: 392.00,
        bass_hz: None,
        gate_ms: 110,
        gap_ms: 35,
    },
    FanfareStep {
        lead_hz: 622.25,
        harmony1_hz: 466.16,
        harmony2_hz: 392.00,
        bass_hz: None,
        gate_ms: 110,
        gap_ms: 35,
    },
    // Beat 2 quarter (Eb major I)
    FanfareStep {
        lead_hz: 622.25,
        harmony1_hz: 466.16,
        harmony2_hz: 392.00,
        bass_hz: Some(155.56),
        gate_ms: 395,
        gap_ms: 40,
    },
    // Beat 3 quarter (Cb/B major bVI)
    FanfareStep {
        lead_hz: 493.88,
        harmony1_hz: 369.99,
        harmony2_hz: 311.13,
        bass_hz: Some(123.47),
        gate_ms: 395,
        gap_ms: 40,
    },
    // Beat 4 quarter (Db major bVII)
    FanfareStep {
        lead_hz: 554.37,
        harmony1_hz: 415.30,
        harmony2_hz: 349.23,
        bass_hz: Some(138.59),
        gate_ms: 395,
        gap_ms: 40,
    },
    // Beat 5 triplets 1-2 (Eb major I)
    FanfareStep {
        lead_hz: 622.25,
        harmony1_hz: 466.16,
        harmony2_hz: 392.00,
        bass_hz: Some(155.56),
        gate_ms: 165,
        gap_ms: 125,
    },
    // Beat 5 triplet 3 pickup (Db major bVII)
    FanfareStep {
        lead_hz: 554.37,
        harmony1_hz: 415.30,
        harmony2_hz: 349.23,
        bass_hz: None,
        gate_ms: 115,
        gap_ms: 30,
    },
    // Beat 6+ sustained tonic (Eb major I)
    FanfareStep {
        lead_hz: 622.25,
        harmony1_hz: 466.16,
        harmony2_hz: 392.00,
        bass_hz: Some(155.56),
        gate_ms: 650,
        gap_ms: 0,
    },
];

/// Unit-amplitude triangle wave starting at exact `0.0` at `phase = 0.0`.
#[inline]
fn triangle_wave(phase: f32) -> f32 {
    let t = (phase / TAU).rem_euclid(1.0);
    if t < 0.25 {
        4.0 * t
    } else if t < 0.75 {
        2.0 - 4.0 * t
    } else {
        4.0 * t - 4.0
    }
}

/// Band-limited bright synth-brass / chiptune lead & harmony waveform, peak magnitude <= 1.0.
#[inline]
fn lead_waveform(phase: f32) -> f32 {
    0.55 * phase.sin() + 0.30 * triangle_wave(phase) + 0.15 * (2.0 * phase).sin()
}

/// Warm triangle + sine bass waveform, peak magnitude <= 1.0.
#[inline]
fn bass_waveform(phase: f32) -> f32 {
    0.70 * triangle_wave(phase) + 0.30 * phase.sin()
}

/// Computes the per-sample ADSR envelope with exact `0.0` at `idx == 0` and `idx == gate_samples - 1`.
fn note_envelope(idx: usize, gate_samples: usize, sample_rate: f32) -> f32 {
    if gate_samples <= 1 || idx == 0 || idx + 1 >= gate_samples {
        return 0.0;
    }

    let attack = ((ATTACK_SECS * sample_rate).round() as usize)
        .max(1)
        .min(gate_samples / 2);
    let release = ((RELEASE_SECS * sample_rate).round() as usize)
        .max(1)
        .min(gate_samples - attack);
    let decay = ((DECAY_SECS * sample_rate).round() as usize).max(1);

    let release_start = gate_samples - release;

    // Base attack/decay/sustain value at any sample index
    let ads = |i: usize| -> f32 {
        if i < attack {
            i as f32 / attack as f32
        } else {
            let since_peak = i - attack;
            if since_peak < decay {
                let frac = since_peak as f32 / decay as f32;
                1.0 - (1.0 - SUSTAIN_LEVEL) * frac
            } else {
                SUSTAIN_LEVEL
            }
        }
    };

    if idx < release_start {
        ads(idx)
    } else {
        let start_level = ads(release_start);
        let denom = (gate_samples - 1 - release_start).max(1) as f32;
        let progress = ((idx - release_start) as f32 / denom).clamp(0.0, 1.0);
        let raised_cos = 0.5 * (1.0 + (PI * progress).cos());
        start_level * raised_cos
    }
}

fn ms_to_samples(ms: u32, sample_rate: u32) -> usize {
    ((ms as f64 * sample_rate as f64) / 1000.0).round() as usize
}

/// Renders a single lead voice with subtle 5.5 Hz vibrato ramping in after 150 ms.
fn render_mono_sequence(notes: &[MonoNote], sample_rate: u32) -> Vec<f32> {
    let sr = sample_rate as f32;
    let total_samples: usize = notes
        .iter()
        .map(|n| ms_to_samples(n.gate_ms, sample_rate) + ms_to_samples(n.gap_ms, sample_rate))
        .sum();
    let mut buf = Vec::with_capacity(total_samples);

    for note in notes {
        let gate_samples = ms_to_samples(note.gate_ms, sample_rate);
        let gap_samples = ms_to_samples(note.gap_ms, sample_rate);
        let mut phase = 0.0f32;

        for i in 0..gate_samples {
            let env = note_envelope(i, gate_samples, sr);
            let sample = lead_waveform(phase) * env;
            buf.push(sample.clamp(-1.0, 1.0));

            let t = i as f32 / sr;
            let inst_freq = if t > VIBRATO_DELAY_SECS {
                let vib_t = t - VIBRATO_DELAY_SECS;
                let ramp = (vib_t / VIBRATO_RAMP_SECS).min(1.0);
                note.freq_hz * (1.0 + ramp * VIBRATO_DEPTH * (TAU * VIBRATO_RATE_HZ * vib_t).sin())
            } else {
                note.freq_hz
            };
            phase = (phase + TAU * inst_freq / sr).rem_euclid(TAU);
        }

        buf.resize(buf.len() + gap_samples, 0.0);
    }

    buf
}

fn render_milestone_fanfare(sample_rate: u32) -> Vec<f32> {
    let sr = sample_rate as f32;
    let total_samples: usize = VICTORY_FANFARE_STEPS
        .iter()
        .map(|s| ms_to_samples(s.gate_ms, sample_rate) + ms_to_samples(s.gap_ms, sample_rate))
        .sum();
    let mut buf = Vec::with_capacity(total_samples);

    for step in VICTORY_FANFARE_STEPS {
        let gate_samples = ms_to_samples(step.gate_ms, sample_rate);
        let gap_samples = ms_to_samples(step.gap_ms, sample_rate);

        let mut p_lead = 0.0f32;
        let mut p_h1 = 0.0f32;
        let mut p_h2 = 0.0f32;
        let mut p_bass = 0.0f32;

        for i in 0..gate_samples {
            let env = note_envelope(i, gate_samples, sr);
            let lead = lead_waveform(p_lead);
            let h1 = lead_waveform(p_h1);
            let h2 = lead_waveform(p_h2);
            let bass = if step.bass_hz.is_some() {
                bass_waveform(p_bass)
            } else {
                0.0
            };

            // Guaranteed normalized voice mix: 0.50 + 0.15 + 0.15 + 0.20 = 1.00
            let mixed = (0.50 * lead + 0.15 * h1 + 0.15 * h2 + 0.20 * bass) * env;
            buf.push(mixed.clamp(-1.0, 1.0));

            let t = i as f32 / sr;
            let vib_mul = if t > VIBRATO_DELAY_SECS {
                let vib_t = t - VIBRATO_DELAY_SECS;
                let ramp = (vib_t / VIBRATO_RAMP_SECS).min(1.0);
                1.0 + ramp * VIBRATO_DEPTH * (TAU * VIBRATO_RATE_HZ * vib_t).sin()
            } else {
                1.0
            };

            p_lead = (p_lead + TAU * (step.lead_hz * vib_mul) / sr).rem_euclid(TAU);
            p_h1 = (p_h1 + TAU * (step.harmony1_hz * vib_mul) / sr).rem_euclid(TAU);
            p_h2 = (p_h2 + TAU * (step.harmony2_hz * vib_mul) / sr).rem_euclid(TAU);
            if let Some(bf) = step.bass_hz {
                p_bass = (p_bass + TAU * bf / sr).rem_euclid(TAU);
            }
        }

        buf.resize(buf.len() + gap_samples, 0.0);
    }

    buf
}

/// Pre-rendered unscaled unit-peak (`[-1.0, 1.0]`) cue bank allocated once at startup.
pub struct CueBank {
    pub start: Vec<f32>,
    pub stop: Vec<f32>,
    pub clash_reset: Vec<f32>,
    pub milestone_fanfare: Vec<f32>,
}

impl CueBank {
    pub fn generate(sample_rate: u32) -> Self {
        let start = render_mono_sequence(
            &[
                MonoNote {
                    freq_hz: 466.16, // Bb4
                    gate_ms: 75,
                    gap_ms: 15,
                },
                MonoNote {
                    freq_hz: 622.25, // Eb5
                    gate_ms: 120,
                    gap_ms: 0,
                },
            ],
            sample_rate,
        );

        let stop = render_mono_sequence(
            &[
                MonoNote {
                    freq_hz: 622.25, // Eb5
                    gate_ms: 75,
                    gap_ms: 15,
                },
                MonoNote {
                    freq_hz: 466.16, // Bb4
                    gate_ms: 130,
                    gap_ms: 0,
                },
            ],
            sample_rate,
        );

        let clash_reset = render_mono_sequence(
            &[
                MonoNote {
                    freq_hz: 311.13, // Eb4
                    gate_ms: 55,
                    gap_ms: 20,
                },
                MonoNote {
                    freq_hz: 293.66, // D4
                    gate_ms: 75,
                    gap_ms: 0,
                },
            ],
            sample_rate,
        );

        let milestone_fanfare = render_milestone_fanfare(sample_rate);

        Self {
            start,
            stop,
            clash_reset,
            milestone_fanfare,
        }
    }

    pub fn buffer(&self, event: AudioEvent) -> &[f32] {
        match event {
            AudioEvent::Start => &self.start,
            AudioEvent::Stop => &self.stop,
            AudioEvent::ClashReset => &self.clash_reset,
            AudioEvent::MilestoneFanfare => &self.milestone_fanfare,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlayState {
    Idle,
    Playing {
        cue: AudioEvent,
        pos: usize,
    },
    FadingOut {
        cue: AudioEvent,
        pos: usize,
        fade_idx: usize,
        fade_len: usize,
        next: AudioEvent,
    },
}

/// Click-free single-voice preempting audio stream renderer (pure Rust, unit-testable).
pub struct PreemptingPlayer {
    bank: CueBank,
    fade_samples: usize,
    state: PlayState,
}

impl PreemptingPlayer {
    pub fn new(sample_rate: u32) -> Self {
        let fade_samples = ((PREEMPT_FADE_SECS * sample_rate as f32).round() as usize).max(1);
        Self {
            bank: CueBank::generate(sample_rate),
            fade_samples,
            state: PlayState::Idle,
        }
    }

    #[cfg(test)]
    pub fn fade_samples(&self) -> usize {
        self.fade_samples
    }

    #[cfg(test)]
    pub fn is_idle(&self) -> bool {
        matches!(self.state, PlayState::Idle)
    }

    /// Triggers a new cue, applying a 10 ms raised-cosine fade-out if a previous cue is active.
    pub fn trigger(&mut self, event: AudioEvent) {
        match self.state {
            PlayState::Idle => {
                self.state = PlayState::Playing { cue: event, pos: 0 };
            }
            PlayState::Playing { cue, pos } => {
                let len = self.bank.buffer(cue).len();
                if pos >= len {
                    self.state = PlayState::Playing { cue: event, pos: 0 };
                } else {
                    self.state = PlayState::FadingOut {
                        cue,
                        pos,
                        fade_idx: 0,
                        fade_len: self.fade_samples,
                        next: event,
                    };
                }
            }
            PlayState::FadingOut {
                cue,
                pos,
                fade_idx,
                fade_len,
                ..
            } => {
                // Keep the in-progress fade-out smooth and jump to the newest cue when done.
                self.state = PlayState::FadingOut {
                    cue,
                    pos,
                    fade_idx,
                    fade_len,
                    next: event,
                };
            }
        }
    }

    /// Renders `out.len()` mono `f32` samples scaled by `volume` (`[0.0, 1.0]`).
    pub fn render_mono(&mut self, out: &mut [f32], volume: f32) {
        let vol = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };

        for sample_out in out.iter_mut() {
            let raw = match self.state {
                PlayState::Idle => 0.0,
                PlayState::Playing { cue, pos } => {
                    let buf = self.bank.buffer(cue);
                    if pos < buf.len() {
                        let s = buf[pos];
                        let next_pos = pos + 1;
                        self.state = if next_pos < buf.len() {
                            PlayState::Playing { cue, pos: next_pos }
                        } else {
                            PlayState::Idle
                        };
                        s
                    } else {
                        self.state = PlayState::Idle;
                        0.0
                    }
                }
                PlayState::FadingOut {
                    cue,
                    pos,
                    fade_idx,
                    fade_len,
                    next,
                } => {
                    let buf = self.bank.buffer(cue);
                    if pos >= buf.len() || fade_idx >= fade_len {
                        // Active cue ended cleanly at 0.0 or fade completed; start new cue at sample 0.
                        let next_buf = self.bank.buffer(next);
                        if !next_buf.is_empty() {
                            let s = next_buf[0];
                            self.state = if next_buf.len() > 1 {
                                PlayState::Playing { cue: next, pos: 1 }
                            } else {
                                PlayState::Idle
                            };
                            s
                        } else {
                            self.state = PlayState::Idle;
                            0.0
                        }
                    } else {
                        let progress = fade_idx as f32 / fade_len as f32;
                        let gain = 0.5 * (1.0 + (PI * progress).cos());
                        let s = buf[pos] * gain;
                        let next_fade_idx = fade_idx + 1;
                        let next_pos = pos + 1;
                        if next_fade_idx >= fade_len || next_pos >= buf.len() {
                            self.state = PlayState::Playing { cue: next, pos: 0 };
                        } else {
                            self.state = PlayState::FadingOut {
                                cue,
                                pos: next_pos,
                                fade_idx: next_fade_idx,
                                fade_len,
                                next,
                            };
                        }
                        s
                    }
                }
            };

            *sample_out = (raw * vol).clamp(-1.0, 1.0);
        }
    }
}

/// Spawns Thread 4 (Synth Audio Worker Thread) outputting synthesized cues via default WASAPI / OS device.
/// Degrades gracefully if no audio output device is present.
pub fn spawn_audio_thread(state: Arc<AppState>, rx: Receiver<AudioEvent>) -> JoinHandle<()> {
    thread::Builder::new()
        .name("ffx-audio".into())
        .spawn(move || {
            let stream = open_output_stream(Arc::clone(&state), rx);
            if let Some(_stream) = stream {
                while !state.shutdown.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(50));
                }
                // Stream drops here on shutdown.
            } else {
                // No audio output device available; idle until shutdown without crashing.
                while !state.shutdown.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(100));
                }
            }
        })
        .expect("failed to spawn audio thread")
}

fn open_output_stream(state: Arc<AppState>, rx: Receiver<AudioEvent>) -> Option<cpal::Stream> {
    let host = cpal::default_host();
    let device = host.default_output_device()?;
    let supported_config = device.default_output_config().ok()?;
    let sample_format = supported_config.sample_format();
    let config: cpal::StreamConfig = supported_config.into();
    let sample_rate = config.sample_rate;
    let channels = (config.channels as usize).max(1);

    let mut player = PreemptingPlayer::new(sample_rate);
    let mut mono_scratch = Vec::with_capacity(1024);

    let err_fn = |_err| {};

    let stream = match sample_format {
        cpal::SampleFormat::F32 => device
            .build_output_stream(
                config,
                move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    drain_latest_event(&rx, &mut player);
                    let frames = data.len() / channels;
                    mono_scratch.resize(frames, 0.0);
                    player.render_mono(&mut mono_scratch, state.volume());
                    for (frame_idx, &s) in mono_scratch.iter().enumerate() {
                        let base = frame_idx * channels;
                        for ch in 0..channels {
                            data[base + ch] = s;
                        }
                    }
                },
                err_fn,
                None,
            )
            .ok()?,
        cpal::SampleFormat::I16 => device
            .build_output_stream(
                config,
                move |data: &mut [i16], _: &cpal::OutputCallbackInfo| {
                    drain_latest_event(&rx, &mut player);
                    let frames = data.len() / channels;
                    mono_scratch.resize(frames, 0.0);
                    player.render_mono(&mut mono_scratch, state.volume());
                    for (frame_idx, &s) in mono_scratch.iter().enumerate() {
                        let quantized = (s * i16::MAX as f32).round() as i16;
                        let base = frame_idx * channels;
                        for ch in 0..channels {
                            data[base + ch] = quantized;
                        }
                    }
                },
                err_fn,
                None,
            )
            .ok()?,
        cpal::SampleFormat::U16 => device
            .build_output_stream(
                config,
                move |data: &mut [u16], _: &cpal::OutputCallbackInfo| {
                    drain_latest_event(&rx, &mut player);
                    let frames = data.len() / channels;
                    mono_scratch.resize(frames, 0.0);
                    player.render_mono(&mut mono_scratch, state.volume());
                    for (frame_idx, &s) in mono_scratch.iter().enumerate() {
                        let quantized = ((s * 0.5 + 0.5) * u16::MAX as f32).round() as u16;
                        let base = frame_idx * channels;
                        for ch in 0..channels {
                            data[base + ch] = quantized;
                        }
                    }
                },
                err_fn,
                None,
            )
            .ok()?,
        _ => return None,
    };

    stream.play().ok()?;
    Some(stream)
}

fn drain_latest_event(rx: &Receiver<AudioEvent>, player: &mut PreemptingPlayer) {
    let mut latest = None;
    while let Ok(evt) = rx.try_recv() {
        latest = Some(evt);
    }
    if let Some(evt) = latest {
        player.trigger(evt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_cues_are_bounded_finite_zero_anchored_and_expected_lengths() {
        let bank = CueBank::generate(CANONICAL_SAMPLE_RATE);

        let expected = [
            (AudioEvent::Start, 210u32),
            (AudioEvent::Stop, 220u32),
            (AudioEvent::ClashReset, 150u32),
            (AudioEvent::MilestoneFanfare, 2_825u32),
        ];

        for (evt, expected_ms) in expected {
            let buf = bank.buffer(evt);
            let expected_samples = ms_to_samples(expected_ms, CANONICAL_SAMPLE_RATE);
            assert!(
                (buf.len() as isize - expected_samples as isize).abs() <= 9,
                "{evt:?} len={} expected~={expected_samples}",
                buf.len()
            );
            assert_eq!(buf[0], 0.0, "{evt:?} must start at exact 0.0");
            assert_eq!(*buf.last().unwrap(), 0.0, "{evt:?} must end at exact 0.0");

            let mut max_abs = 0.0f32;
            for &s in buf {
                assert!(s.is_finite(), "{evt:?} produced non-finite sample");
                assert!(
                    (-1.0..=1.0).contains(&s),
                    "{evt:?} sample {s} out of [-1.0, 1.0]"
                );
                max_abs = max_abs.max(s.abs());
            }
            assert!(max_abs > 0.2, "{evt:?} should have audible amplitude");
        }
    }

    #[test]
    fn preemption_applies_441_sample_fade_out_without_clipping_or_click() {
        let mut player = PreemptingPlayer::new(CANONICAL_SAMPLE_RATE);
        assert_eq!(player.fade_samples(), 441);

        // Start fanfare and advance well into the loud sustained Beat 2 chord (~20,000 samples)
        player.trigger(AudioEvent::MilestoneFanfare);
        let mut chunk = vec![0.0f32; 22_050];
        player.render_mono(&mut chunk, 1.0);
        assert!(!player.is_idle());

        // Preempt mid-fanfare with Stop cue
        player.trigger(AudioEvent::Stop);
        let mut after_preempt = vec![0.0f32; 441 + 100];
        player.render_mono(&mut after_preempt, 1.0);

        // All samples strictly finite and within [-1.0, 1.0]
        for &s in &after_preempt {
            assert!(s.is_finite() && (-1.0..=1.0).contains(&s));
        }

        // At sample index 440 (last fade-out sample), amplitude approaches 0.0;
        // sample index 441 is sample 0 of Stop cue (exact 0.0).
        assert!(
            after_preempt[440].abs() < 0.02,
            "expected smooth fade near 0 at sample 440, got {}",
            after_preempt[440]
        );
        assert_eq!(
            after_preempt[441], 0.0,
            "new cue after 441-sample fade must start cleanly at 0.0"
        );
    }

    #[test]
    fn sample_rate_scaling_for_48khz_fade() {
        let player = PreemptingPlayer::new(48_000);
        assert_eq!(player.fade_samples(), 480);
    }
}
