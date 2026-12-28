//! Extensible audio DSP pipeline, 3-band + High-Pass Biquad Equalizer with soft Anti-Clip,
//! and channel mapping utilities.

use serde::{Deserialize, Serialize};
use std::f64::consts::PI;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// A stateful real-time-friendly audio processor operating on interleaved stereo `f32` PCM.
pub trait AudioProcessor: Send {
    /// Human-readable processor name (e.g., `"BiquadEQ"`).
    fn name(&self) -> &'static str;

    /// Called whenever the stream sample rate or channel count changes (including WASAPI hot-swap).
    fn configure(&mut self, sample_rate: u32, channels: usize);

    /// Process interleaved `f32` samples in-place.
    fn process(&mut self, interleaved: &mut [f32]);

    /// Reset filter delay lines (called on seek, track switch, or device recovery).
    fn reset(&mut self);
}

/// Sound EQ presets matching original MioTune (`Off`, `Clear`, `Car`, `Warm`, `Custom`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EqPreset {
    #[default]
    Off,
    Clear,
    Car,
    Warm,
    Custom,
}

impl EqPreset {
    pub const ALL: [Self; 5] = [Self::Off, Self::Clear, Self::Car, Self::Warm, Self::Custom];

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Clear => "Clear",
            Self::Car => "Car",
            Self::Warm => "Warm",
            Self::Custom => "Custom",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Off => "Original audio — zero extra CPU usage",
            Self::Clear => "Clear Vocal — boosts voice & highs, trims muddy bass",
            Self::Car => "Car Mode — trims door-rattling sub-bass + Anti-Clip ON",
            Self::Warm => "Warm Bass — fuller low-end with soft clip protection",
            Self::Custom => "Custom 3-band EQ — fine-tune Bass, Mid, and Treble",
        }
    }
}

pub const EQ_MIN_GAIN_DB: f32 = -6.0;
pub const EQ_MAX_GAIN_DB: f32 = 6.0;

/// Serializable EQ configuration persisted in `settings.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EqConfig {
    #[serde(default)]
    pub preset: EqPreset,
    #[serde(default)]
    pub bass_db: f32,
    #[serde(default)]
    pub mid_db: f32,
    #[serde(default)]
    pub treble_db: f32,
    #[serde(default)]
    pub anti_clip: bool,
}

impl Default for EqConfig {
    fn default() -> Self {
        Self::from_preset(EqPreset::Off)
    }
}

impl EqConfig {
    pub fn from_preset(preset: EqPreset) -> Self {
        match preset {
            EqPreset::Off => Self {
                preset,
                bass_db: 0.0,
                mid_db: 0.0,
                treble_db: 0.0,
                anti_clip: false,
            },
            EqPreset::Clear => Self {
                preset,
                bass_db: -1.0,
                mid_db: 2.0,
                treble_db: 3.0,
                anti_clip: true,
            },
            EqPreset::Car => Self {
                preset,
                bass_db: -2.0,
                mid_db: 1.0,
                treble_db: 1.0,
                anti_clip: true,
            },
            EqPreset::Warm => Self {
                preset,
                bass_db: 3.0,
                mid_db: 0.0,
                treble_db: 1.0,
                anti_clip: true,
            },
            EqPreset::Custom => Self {
                preset,
                bass_db: 0.0,
                mid_db: 0.0,
                treble_db: 0.0,
                anti_clip: true,
            },
        }
    }

    /// Clamps all gains to safe finite bounds `[-6.0, +6.0] dB`.
    pub fn sanitized(mut self) -> Self {
        let clean = |v: f32| {
            if v.is_finite() {
                v.clamp(EQ_MIN_GAIN_DB, EQ_MAX_GAIN_DB)
            } else {
                0.0
            }
        };
        self.bass_db = clean(self.bass_db);
        self.mid_db = clean(self.mid_db);
        self.treble_db = clean(self.treble_db);
        self
    }

    /// Returns `true` when audio processing is enabled (false = true zero-CPU bypass).
    pub fn is_active(&self) -> bool {
        if self.preset == EqPreset::Off {
            return false;
        }
        self.anti_clip
            || self.bass_db.abs() > 0.01
            || self.mid_db.abs() > 0.01
            || self.treble_db.abs() > 0.01
            || matches!(self.preset, EqPreset::Car | EqPreset::Clear)
    }

    pub fn highpass_hz(&self) -> f64 {
        match self.preset {
            EqPreset::Car => 55.0,
            EqPreset::Clear => 40.0,
            _ => 10.0,
        }
    }

    /// Automatic headroom compensation preventing digital clipping when EQ bands are boosted.
    pub fn preamp_linear(&self) -> f64 {
        if !self.is_active() {
            return 1.0;
        }
        let max_boost = 0.0_f32
            .max(self.bass_db)
            .max(self.mid_db)
            .max(self.treble_db);
        let trim_db = if self.anti_clip {
            -1.5_f32.max(max_boost * 0.75)
        } else if max_boost > 0.0 {
            -(max_boost * 0.6)
        } else {
            0.0
        };
        10.0_f64.powf((trim_db as f64) / 20.0)
    }
}

/// Thread-safe handle shared between the UI and the live [`BiquadEqProcessor`] on the audio thread.
/// Audio thread reads a single relaxed `AtomicU64` (~1 ns) and only locks when settings change.
#[derive(Clone)]
pub struct EqHandle {
    config: Arc<Mutex<EqConfig>>,
    revision: Arc<AtomicU64>,
}

impl EqHandle {
    pub fn new(initial: EqConfig) -> Self {
        Self {
            config: Arc::new(Mutex::new(initial.sanitized())),
            revision: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn get(&self) -> EqConfig {
        self.config
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn set(&self, next: EqConfig) {
        let clean = next.sanitized();
        if let Ok(mut g) = self.config.lock() {
            if *g == clean {
                return;
            }
            *g = clean;
        }
        self.revision.fetch_add(1, Ordering::Release);
    }

    fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }
}

/// Normalized second-order IIR biquad coefficients (`a0 == 1.0`).
#[derive(Debug, Clone, Copy)]
pub struct BiquadCoeffs {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
}

impl BiquadCoeffs {
    pub const IDENTITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    fn normalize(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Self {
        if !a0.is_finite() || a0.abs() < 1e-12 {
            return Self::IDENTITY;
        }
        let inv = 1.0 / a0;
        let c = Self {
            b0: b0 * inv,
            b1: b1 * inv,
            b2: b2 * inv,
            a1: a1 * inv,
            a2: a2 * inv,
        };
        if c.b0.is_finite()
            && c.b1.is_finite()
            && c.b2.is_finite()
            && c.a1.is_finite()
            && c.a2.is_finite()
        {
            c
        } else {
            Self::IDENTITY
        }
    }

    /// 2nd-order Butterworth High-Pass filter (Robert Bristow-Johnson Cookbook).
    pub fn highpass(sample_rate: f64, freq_hz: f64, q: f64) -> Self {
        let sr = sample_rate.max(8_000.0);
        let f = freq_hz.clamp(5.0, sr * 0.45);
        let q = q.clamp(0.1, 10.0);
        let w0 = 2.0 * PI * f / sr;
        let (sin_w0, cos_w0) = w0.sin_cos();
        let alpha = sin_w0 / (2.0 * q);

        let b0 = (1.0 + cos_w0) * 0.5;
        let b1 = -(1.0 + cos_w0);
        let b2 = (1.0 + cos_w0) * 0.5;
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;
        Self::normalize(b0, b1, b2, a0, a1, a2)
    }

    /// Low-Shelf biquad (`S = 1.0`).
    pub fn low_shelf(sample_rate: f64, freq_hz: f64, gain_db: f64) -> Self {
        if gain_db.abs() < 1e-4 {
            return Self::IDENTITY;
        }
        let sr = sample_rate.max(8_000.0);
        let f = freq_hz.clamp(20.0, sr * 0.45);
        let a = 10.0_f64.powf(gain_db.clamp(-12.0, 12.0) / 40.0);
        let w0 = 2.0 * PI * f / sr;
        let (sin_w0, cos_w0) = w0.sin_cos();
        let alpha = sin_w0 * std::f64::consts::FRAC_1_SQRT_2;
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        let b0 = a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha;
        Self::normalize(b0, b1, b2, a0, a1, a2)
    }

    /// Peaking EQ biquad.
    pub fn peaking(sample_rate: f64, freq_hz: f64, q: f64, gain_db: f64) -> Self {
        if gain_db.abs() < 1e-4 {
            return Self::IDENTITY;
        }
        let sr = sample_rate.max(8_000.0);
        let f = freq_hz.clamp(20.0, sr * 0.45);
        let q = q.clamp(0.1, 10.0);
        let a = 10.0_f64.powf(gain_db.clamp(-12.0, 12.0) / 40.0);
        let w0 = 2.0 * PI * f / sr;
        let (sin_w0, cos_w0) = w0.sin_cos();
        let alpha = sin_w0 / (2.0 * q);

        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha / a;
        Self::normalize(b0, b1, b2, a0, a1, a2)
    }

    /// High-Shelf biquad (`S = 1.0`).
    pub fn high_shelf(sample_rate: f64, freq_hz: f64, gain_db: f64) -> Self {
        if gain_db.abs() < 1e-4 {
            return Self::IDENTITY;
        }
        let sr = sample_rate.max(8_000.0);
        let f = freq_hz.clamp(20.0, sr * 0.45);
        let a = 10.0_f64.powf(gain_db.clamp(-12.0, 12.0) / 40.0);
        let w0 = 2.0 * PI * f / sr;
        let (sin_w0, cos_w0) = w0.sin_cos();
        let alpha = sin_w0 * std::f64::consts::FRAC_1_SQRT_2;
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        let b0 = a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha;
        Self::normalize(b0, b1, b2, a0, a1, a2)
    }

    /// Evaluates the exact analytical magnitude response `|H(e^{j*w})|` at `freq_hz` (great for tests!).
    pub fn magnitude_at(&self, sample_rate: f64, freq_hz: f64) -> f64 {
        let w = 2.0 * PI * freq_hz / sample_rate.max(8_000.0);
        let (s1, c1) = w.sin_cos();
        let (s2, c2) = (2.0 * w).sin_cos();
        let num_re = self.b0 + self.b1 * c1 + self.b2 * c2;
        let num_im = -(self.b1 * s1 + self.b2 * s2);
        let den_re = 1.0 + self.a1 * c1 + self.a2 * c2;
        let den_im = -(self.a1 * s1 + self.a2 * s2);
        let num_mag = (num_re * num_re + num_im * num_im).sqrt();
        let den_mag = (den_re * den_re + den_im * den_im).sqrt().max(1e-12);
        num_mag / den_mag
    }

    #[inline]
    fn lerp(self, target: Self, t: f64) -> Self {
        Self {
            b0: self.b0 + (target.b0 - self.b0) * t,
            b1: self.b1 + (target.b1 - self.b1) * t,
            b2: self.b2 + (target.b2 - self.b2) * t,
            a1: self.a1 + (target.a1 - self.a1) * t,
            a2: self.a2 + (target.a2 - self.a2) * t,
        }
    }
}

/// Stereo Transposed Direct Form II Biquad filter stage.
#[derive(Debug, Clone)]
struct StereoBiquad {
    cur: BiquadCoeffs,
    target: BiquadCoeffs,
    z1: [f64; 2],
    z2: [f64; 2],
}

impl StereoBiquad {
    fn new(coeffs: BiquadCoeffs) -> Self {
        Self {
            cur: coeffs,
            target: coeffs,
            z1: [0.0; 2],
            z2: [0.0; 2],
        }
    }

    fn set_target(&mut self, coeffs: BiquadCoeffs, snap_immediately: bool) {
        self.target = coeffs;
        if snap_immediately {
            self.cur = coeffs;
        }
    }

    fn reset(&mut self) {
        self.z1 = [0.0; 2];
        self.z2 = [0.0; 2];
        self.cur = self.target;
    }

    #[inline]
    fn process_sample(&mut self, ch: usize, x: f64) -> f64 {
        let c = self.cur;
        let y = c.b0 * x + self.z1[ch];
        let mut nz1 = c.b1 * x - c.a1 * y + self.z2[ch];
        let mut nz2 = c.b2 * x - c.a2 * y;
        // Flush denormals to zero so quiet passages never spike CPU.
        if nz1.abs() < 1e-24 {
            nz1 = 0.0;
        }
        if nz2.abs() < 1e-24 {
            nz2 = 0.0;
        }
        self.z1[ch] = nz1;
        self.z2[ch] = nz2;
        if y.is_finite() { y } else { 0.0 }
    }
}

/// Smooth knee soft-clipper used when Anti-Clip is enabled:
/// Linear (`1:1`) below `0.70` (~-3.1 dBFS), then smoothly compresses peaks toward `0.98` via `tanh`
/// so loud tracks never harshly clip or distort.
#[inline]
pub fn soft_clip_sample(x: f64) -> f64 {
    const KNEE: f64 = 0.70;
    const CEIL: f64 = 0.98;
    const HEADROOM: f64 = CEIL - KNEE;
    let ax = x.abs();
    if ax <= KNEE {
        x
    } else {
        let over = (ax - KNEE) / HEADROOM;
        x.signum() * (KNEE + HEADROOM * over.tanh())
    }
}

const SMOOTH_FRAMES: usize = 128;

/// Stereo 4-stage Biquad EQ (High-Pass + 120 Hz Low-Shelf + 1.8 kHz Peak + 6.5 kHz High-Shelf)
/// with automatic preamp headroom trim, soft Anti-Clip limiter, click-free parameter ramping,
/// and true zero-CPU bypass when set to [`EqPreset::Off`].
pub struct BiquadEqProcessor {
    handle: EqHandle,
    applied_revision: u64,
    sample_rate: u32,
    channels: usize,
    config: EqConfig,

    hp: StereoBiquad,
    bass: StereoBiquad,
    mid: StereoBiquad,
    treble: StereoBiquad,

    cur_preamp: f64,
    target_preamp: f64,
    cur_wet: f64,
    target_wet: f64,
    smooth_remaining: usize,
}

impl BiquadEqProcessor {
    pub fn new(handle: EqHandle) -> Self {
        let config = handle.get();
        let rev = handle.revision();
        let mut proc = Self {
            handle,
            applied_revision: rev,
            sample_rate: 48_000,
            channels: 2,
            config,
            hp: StereoBiquad::new(BiquadCoeffs::IDENTITY),
            bass: StereoBiquad::new(BiquadCoeffs::IDENTITY),
            mid: StereoBiquad::new(BiquadCoeffs::IDENTITY),
            treble: StereoBiquad::new(BiquadCoeffs::IDENTITY),
            cur_preamp: 1.0,
            target_preamp: 1.0,
            cur_wet: 0.0,
            target_wet: 0.0,
            smooth_remaining: 0,
        };
        proc.recompute_targets(true);
        proc
    }

    fn recompute_targets(&mut self, snap_immediately: bool) {
        let sr = self.sample_rate as f64;
        let active = self.config.is_active();
        let hp_c = if active && self.config.highpass_hz() > 15.0 {
            BiquadCoeffs::highpass(sr, self.config.highpass_hz(), std::f64::consts::FRAC_1_SQRT_2)
        } else {
            BiquadCoeffs::IDENTITY
        };
        let bass_c = if active {
            BiquadCoeffs::low_shelf(sr, 120.0, self.config.bass_db as f64)
        } else {
            BiquadCoeffs::IDENTITY
        };
        let mid_c = if active {
            BiquadCoeffs::peaking(sr, 1_800.0, 0.9, self.config.mid_db as f64)
        } else {
            BiquadCoeffs::IDENTITY
        };
        let treble_c = if active {
            BiquadCoeffs::high_shelf(sr, 6_500.0, self.config.treble_db as f64)
        } else {
            BiquadCoeffs::IDENTITY
        };

        self.hp.set_target(hp_c, snap_immediately);
        self.bass.set_target(bass_c, snap_immediately);
        self.mid.set_target(mid_c, snap_immediately);
        self.treble.set_target(treble_c, snap_immediately);

        self.target_preamp = self.config.preamp_linear();
        self.target_wet = if active { 1.0 } else { 0.0 };

        if snap_immediately {
            self.cur_preamp = self.target_preamp;
            self.cur_wet = self.target_wet;
            self.smooth_remaining = 0;
        } else {
            self.smooth_remaining = SMOOTH_FRAMES;
        }
    }

    fn sync_from_handle(&mut self) {
        let rev = self.handle.revision();
        if rev != self.applied_revision {
            self.applied_revision = rev;
            self.config = self.handle.get();
            self.recompute_targets(false);
        }
    }
}

impl AudioProcessor for BiquadEqProcessor {
    fn name(&self) -> &'static str {
        "BiquadEQ"
    }

    fn configure(&mut self, sample_rate: u32, channels: usize) {
        let new_sr = sample_rate.max(8_000);
        let new_ch = channels.clamp(1, 2);
        if self.sample_rate != new_sr || self.channels != new_ch {
            self.sample_rate = new_sr;
            self.channels = new_ch;
            self.reset();
        }
    }

    fn reset(&mut self) {
        self.applied_revision = self.handle.revision();
        self.config = self.handle.get();
        self.recompute_targets(true);
        self.hp.reset();
        self.bass.reset();
        self.mid.reset();
        self.treble.reset();
    }

    fn process(&mut self, interleaved: &mut [f32]) {
        self.sync_from_handle();

        // True zero-CPU bypass when Off and finished crossfading back to dry
        if self.target_wet <= 0.0 && self.smooth_remaining == 0 {
            return;
        }

        let ch_count = self.channels.clamp(1, 2);
        let anti_clip = self.config.anti_clip;

        for frame in interleaved.chunks_exact_mut(ch_count) {
            if self.smooth_remaining > 0 {
                let t = 1.0 / (self.smooth_remaining as f64);
                self.hp.cur = self.hp.cur.lerp(self.hp.target, t);
                self.bass.cur = self.bass.cur.lerp(self.bass.target, t);
                self.mid.cur = self.mid.cur.lerp(self.mid.target, t);
                self.treble.cur = self.treble.cur.lerp(self.treble.target, t);
                self.cur_preamp += (self.target_preamp - self.cur_preamp) * t;
                self.cur_wet += (self.target_wet - self.cur_wet) * t;
                self.smooth_remaining -= 1;
                if self.smooth_remaining == 0 {
                    self.hp.cur = self.hp.target;
                    self.bass.cur = self.bass.target;
                    self.mid.cur = self.mid.target;
                    self.treble.cur = self.treble.target;
                    self.cur_preamp = self.target_preamp;
                    self.cur_wet = self.target_wet;
                }
            }

            let wet_mix = self.cur_wet;
            let dry_mix = 1.0 - wet_mix;

            for (ch, sample_slot) in frame.iter_mut().enumerate() {
                let dry = if sample_slot.is_finite() {
                    *sample_slot as f64
                } else {
                    0.0
                };
                let mut y = self.hp.process_sample(ch, dry);
                y = self.bass.process_sample(ch, y);
                y = self.mid.process_sample(ch, y);
                y = self.treble.process_sample(ch, y);
                y *= self.cur_preamp;
                if anti_clip {
                    y = soft_clip_sample(y);
                }
                let out = dry * dry_mix + y * wet_mix;
                *sample_slot = if out.is_finite() { out as f32 } else { 0.0 };
            }
        }
    }
}

/// Ordered DSP chain applied to decoded & resampled stereo PCM before pushing to the output ring buffer.
pub struct DspPipeline {
    sample_rate: u32,
    channels: usize,
    processors: Vec<Box<dyn AudioProcessor>>,
}

impl Default for DspPipeline {
    fn default() -> Self {
        Self::new(48_000, 2)
    }
}

impl DspPipeline {
    pub fn new(sample_rate: u32, channels: usize) -> Self {
        Self {
            sample_rate: sample_rate.max(8_000),
            channels: channels.max(1),
            processors: Vec::new(),
        }
    }

    /// Appends a DSP processor (e.g. Phase 3 Biquad EQ) and configures it for the current format.
    pub fn push_processor(&mut self, mut processor: Box<dyn AudioProcessor>) {
        processor.configure(self.sample_rate, self.channels);
        self.processors.push(processor);
    }

    pub fn processor_count(&self) -> usize {
        self.processors.len()
    }

    /// Reconfigures all attached processors for a new sample rate or channel count.
    pub fn configure(&mut self, sample_rate: u32, channels: usize) {
        self.sample_rate = sample_rate.max(8_000);
        self.channels = channels.max(1);
        for proc in &mut self.processors {
            proc.configure(self.sample_rate, self.channels);
        }
    }

    /// Resets internal filter state across all processors (e.g. on Seek).
    pub fn reset(&mut self) {
        for proc in &mut self.processors {
            proc.reset();
        }
    }

    /// Runs every registered processor in order and protects output with safe finite clamping.
    pub fn process(&mut self, interleaved: &mut [f32]) {
        for proc in &mut self.processors {
            proc.process(interleaved);
        }
        // Protect WASAPI from NaN / infinity / hard digital clipping above [-1.0, 1.0].
        for s in interleaved.iter_mut() {
            if !s.is_finite() {
                *s = 0.0;
            } else {
                *s = (*s).clamp(-1.0, 1.0);
            }
        }
    }
}

/// Maps arbitrary interleaved source channels (`1`, `2`, `3..`) into interleaved stereo (`2` channels).
///
/// Appends directly into `out_stereo` (caller should clear `out_stereo` first if desired).
pub fn map_interleaved_to_stereo(src: &[f32], src_channels: usize, out_stereo: &mut Vec<f32>) {
    if src.is_empty() || src_channels == 0 {
        return;
    }

    let frames = src.len() / src_channels;
    out_stereo.reserve(frames * 2);

    match src_channels {
        1 => {
            for &sample in &src[..frames] {
                out_stereo.push(sample);
                out_stereo.push(sample);
            }
        }
        2 => {
            out_stereo.extend_from_slice(&src[..frames * 2]);
        }
        6 => {
            // Standard 5.1 (FL, FR, FC, LFE, BL, BR) downmix with ITU-R BS.775 coefficients.
            const CENTER_GAIN: f32 = 0.707_106_77;
            const SURROUND_GAIN: f32 = 0.707_106_77;
            const NORM: f32 = 1.0 / (1.0 + CENTER_GAIN + SURROUND_GAIN);
            for frame in src.as_chunks::<6>().0 {
                let fl = frame[0];
                let fr = frame[1];
                let fc = frame[2];
                let bl = frame[4];
                let br = frame[5];
                let l = (fl + fc * CENTER_GAIN + bl * SURROUND_GAIN) * NORM;
                let r = (fr + fc * CENTER_GAIN + br * SURROUND_GAIN) * NORM;
                out_stereo.push(l);
                out_stereo.push(r);
            }
        }
        n => {
            // Generic multi-channel downmix: fold odd/even channels cleanly with energy normalization.
            let half = (n as f32 * 0.5).max(1.0);
            let scale = 1.0 / half.sqrt();
            for frame in src.chunks_exact(n) {
                let mut l = 0.0f32;
                let mut r = 0.0f32;
                for (ch_idx, &sample) in frame.iter().enumerate() {
                    if ch_idx % 2 == 0 {
                        l += sample;
                    } else {
                        r += sample;
                    }
                }
                out_stereo.push((l * scale).clamp(-1.0, 1.0));
                out_stereo.push((r * scale).clamp(-1.0, 1.0));
            }
        }
    }
}

/// Writes one stereo `(left, right)` frame into a WASAPI output device frame with arbitrary channel count.
#[inline]
pub fn write_stereo_frame_to_device(left: f32, right: f32, dst_frame: &mut [f32]) {
    match dst_frame.len() {
        0 => {}
        1 => {
            dst_frame[0] = (left + right) * 0.5;
        }
        2 => {
            dst_frame[0] = left;
            dst_frame[1] = right;
        }
        _ => {
            dst_frame[0] = left;
            dst_frame[1] = right;
            for ch in &mut dst_frame[2..] {
                *ch = 0.0;
            }
        }
    }
}
