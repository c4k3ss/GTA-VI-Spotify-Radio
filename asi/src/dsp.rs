//! Car Audio DSP (low-shelf bass boost, high-shelf warm treble EQ, stereo width, soft-knee limiter) and smooth cubic
//! Hermite resampling helpers for the 48 kHz game mixer (`inject.rs`).
//!
//! Configured in `vi_radio.toml` under `[audio]` (or top-level):
//! ```toml
//! [audio]
//! bass_boost_db = 2.5     # 95 Hz low-shelf (-12.0 .. +12.0 dB) with -3.0 dB pre-EQ headroom
//! treble_boost_db = 1.0   # 8 kHz high-shelf (-12.0 .. +12.0 dB)
//! stereo_width = 1.05     # Mid/Side width (0.0 = mono, 1.0 = neutral, up to 2.0)
//! limiter = true          # soft-knee stereo-linked limiter so boosted bass never clips
//! gain_db = 0.0           # louder (+) or quieter (-) station, before the limiter (-12.0 .. +12.0 dB); 3.0 cancels the headroom
//! ```
use std::f64::consts::PI;

pub const DEFAULT_BASS_BOOST_DB: f64 = 2.5;
pub const DEFAULT_TREBLE_BOOST_DB: f64 = 1.0;
pub const DEFAULT_STEREO_WIDTH: f32 = 1.05;
pub const PRE_EQ_HEADROOM_DB: f64 = -3.0;
pub const RAMP_MS: f64 = 20.0;
pub const BASS_FREQ_HZ: f64 = 95.0;
pub const TREBLE_FREQ_HZ: f64 = 8000.0;
const SHELF_SLOPE: f64 = 0.85;

/// Soft-knee stereo-linked limiter parameters (normalized 0 dBFS space, before carrier headroom).
const LIMIT_THRESHOLD: f32 = 0.85; // ~-1.4 dBFS: completely transparent below this
const LIMIT_CEILING: f32 = 0.98;   // ~-0.18 dBFS: asymptotic ceiling (< 1.0)

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioConfig {
    pub bass_boost_db: f64,
    pub treble_boost_db: f64,
    pub stereo_width: f32,
    pub limiter: bool,
    pub gain_db: f64,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            bass_boost_db: DEFAULT_BASS_BOOST_DB,
            treble_boost_db: DEFAULT_TREBLE_BOOST_DB,
            stereo_width: DEFAULT_STEREO_WIDTH,
            limiter: true,
            gain_db: 0.0,
        }
    }
}

impl AudioConfig {
    pub fn parse(toml: &str) -> Self {
        let num = |key: &str| {
            crate::player::toml_string(toml, key)?
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
        };
        let flag = |key: &str| match crate::player::toml_string(toml, key)?.as_str() {
            "true" | "on" | "1" => Some(true),
            "false" | "off" | "0" => Some(false),
            _ => None,
        };
        Self {
            bass_boost_db: num("bass_boost_db")
                .unwrap_or(DEFAULT_BASS_BOOST_DB)
                .clamp(-12.0, 12.0),
            treble_boost_db: num("treble_boost_db")
                .unwrap_or(DEFAULT_TREBLE_BOOST_DB)
                .clamp(-12.0, 12.0),
            stereo_width: (num("stereo_width").unwrap_or(DEFAULT_STEREO_WIDTH as f64) as f32).clamp(0.0, 2.0),
            limiter: flag("limiter").unwrap_or(true),
            gain_db: num("gain_db").unwrap_or(0.0).clamp(-12.0, 12.0),
        }
    }
}

/// Direct Form II Transposed biquad in f64 (avoids coefficient quantization noise at low frequencies like 95 Hz).
#[derive(Debug, Clone, Copy)]
pub struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
    bypass: bool,
}

impl Biquad {
    pub const fn identity() -> Self {
        Self { b0: 1.0, b1: 0.0, b2: 0.0, a1: 0.0, a2: 0.0, z1: 0.0, z2: 0.0, bypass: true }
    }

    /// RBJ Audio EQ Cookbook low-shelf filter.
    pub fn low_shelf(sr: f64, f0: f64, gain_db: f64, slope: f64) -> Self {
        if gain_db.abs() < 0.01 {
            return Self::identity();
        }
        let a = 10f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * f0 / sr;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = (sin_w0 * 0.5) * ((a + 1.0 / a) * (1.0 / slope - 1.0) + 2.0).max(0.0).sqrt();
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        let b0 = a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha;

        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            z1: 0.0,
            z2: 0.0,
            bypass: false,
        }
    }

    /// RBJ Audio EQ Cookbook high-shelf filter.
    pub fn high_shelf(sr: f64, f0: f64, gain_db: f64, slope: f64) -> Self {
        if gain_db.abs() < 0.01 {
            return Self::identity();
        }
        let a = 10f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * f0 / sr;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = (sin_w0 * 0.5) * ((a + 1.0 / a) * (1.0 / slope - 1.0) + 2.0).max(0.0).sqrt();
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        let b0 = a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha;

        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            z1: 0.0,
            z2: 0.0,
            bypass: false,
        }
    }

    #[inline]
    pub fn process(&mut self, x: f64) -> f64 {
        if self.bypass {
            return x;
        }
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    #[inline]
    pub fn flush_denormals(&mut self) {
        if self.z1.abs() < 1e-30 {
            self.z1 = 0.0;
        }
        if self.z2.abs() < 1e-30 {
            self.z2 = 0.0;
        }
    }

    pub fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }
}

/// Stereo car-audio EQ + width + soft-knee limiter chain.
pub struct CarDsp {
    bass: [Biquad; 2],
    treble: [Biquad; 2],
    width: f32,
    limiter: bool,
    pre_gain: f32,
    ramp_len: usize,
    ramp_pos: usize,
}

impl CarDsp {
    pub const fn bypassed() -> Self {
        Self {
            bass: [Biquad::identity(), Biquad::identity()],
            treble: [Biquad::identity(), Biquad::identity()],
            width: 1.0,
            limiter: true,
            pre_gain: 1.0,
            ramp_len: 0,
            ramp_pos: 0,
        }
    }

    pub fn from_config(cfg: AudioConfig, sr: f64) -> Self {
        let bass = Biquad::low_shelf(sr, BASS_FREQ_HZ, cfg.bass_boost_db, SHELF_SLOPE);
        let treble = Biquad::high_shelf(sr, TREBLE_FREQ_HZ, cfg.treble_boost_db, SHELF_SLOPE);
        Self {
            bass: [bass, bass],
            treble: [treble, treble],
            width: cfg.stereo_width,
            limiter: cfg.limiter,
            pre_gain: 10f32.powf(((PRE_EQ_HEADROOM_DB + cfg.gain_db) / 20.0) as f32),
            ramp_len: (sr * RAMP_MS / 1000.0).round() as usize,
            ramp_pos: 0,
        }
    }

    /// Process one stereo sample pair `(l, r)` in place through pre-EQ headroom, low-shelf, high-shelf,
    /// stereo width, soft-knee limiter, and any active post-reset ramp.
    #[inline]
    pub fn process(&mut self, l: f32, r: f32) -> (f32, f32) {
        let l_in = (l * self.pre_gain) as f64;
        let r_in = (r * self.pre_gain) as f64;
        let mut l = self.treble[0].process(self.bass[0].process(l_in)) as f32;
        let mut r = self.treble[1].process(self.bass[1].process(r_in)) as f32;

        if (self.width - 1.0).abs() > 1e-4 {
            let mid = (l + r) * 0.5;
            let side = (l - r) * 0.5 * self.width;
            l = mid + side;
            r = mid - side;
        }

        if self.limiter {
            (l, r) = soft_limit_stereo(l, r);
        }

        if self.ramp_pos < self.ramp_len {
            let env = 0.5 - 0.5 * (std::f32::consts::PI * self.ramp_pos as f32 / self.ramp_len as f32).cos();
            l *= env;
            r *= env;
            self.ramp_pos += 1;
        }
        (l, r)
    }

    #[inline]
    pub fn flush_denormals(&mut self) {
        for f in self.bass.iter_mut().chain(self.treble.iter_mut()) {
            f.flush_denormals();
        }
    }

    pub fn reset(&mut self) {
        for f in self.bass.iter_mut().chain(self.treble.iter_mut()) {
            f.reset();
        }
        self.ramp_pos = 0;
    }
}

/// Stereo-linked $C^1$-smooth `tanh` soft-knee limiter: bit-exact transparent below `LIMIT_THRESHOLD` (0.85),
/// asymptotically bounded below `LIMIT_CEILING` (0.98) so boosted bass never clips.
#[inline]
pub fn soft_limit_stereo(l: f32, r: f32) -> (f32, f32) {
    let peak = l.abs().max(r.abs());
    if peak <= LIMIT_THRESHOLD || !peak.is_finite() {
        return (if l.is_finite() { l } else { 0.0 }, if r.is_finite() { r } else { 0.0 });
    }
    let headroom = LIMIT_CEILING - LIMIT_THRESHOLD;
    let limited = LIMIT_THRESHOLD + headroom * ((peak - LIMIT_THRESHOLD) / headroom).tanh();
    let g = limited / peak;
    (l * g, r * g)
}

/// 4-point cubic Hermite (Catmull-Rom) interpolation at fractional offset `t` in `[0.0, 1.0]` between `y1` and `y2`.
#[inline]
pub fn cubic_hermite(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let a0 = -0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3;
    let a1 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let a2 = -0.5 * y0 + 0.5 * y2;
    let a3 = y1;
    ((a0 * t + a1) * t + a2) * t + a3
}

/// Exact base SRC ratio `src_rate / dst_rate` plus gentle proportional clock-drift trim (`±0.15%` max)
/// outside a `±15 ms` deadband around `target_q` frames so UWP burst jitter never oscillates playback speed.
#[inline]
pub fn drift_step_for(src_rate: f64, dst_rate: f64, q_ema: f64, target_q: f64) -> f64 {
    const DEADBAND_S: f64 = 0.015;
    let base = src_rate / dst_rate;
    let err_s = (q_ema - target_q) / dst_rate;
    let trim = if err_s.abs() <= DEADBAND_S {
        1.0
    } else {
        let eff = err_s - err_s.signum() * DEADBAND_S;
        (1.0 + eff * 0.008).clamp(0.9985, 1.0015)
    };
    base * trim
}

/// Proportional clock-drift resampling step (`frames_in / frames_out`) centered on `target_q` frames.
#[inline]
pub fn drift_step(q_ema: f64, target_q: f64, sr: f64) -> f64 {
    drift_step_for(sr, sr, q_ema, target_q)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure_rms_db(mut dsp: CarDsp, freq_hz: f64, amp: f32) -> f64 {
        let sr = 48000.0;
        let total = 24000usize; // 0.5 s
        let skip = 12000usize;  // skip transient and 20 ms ramp
        let mut sum_in = 0.0f64;
        let mut sum_out = 0.0f64;
        for i in 0..total {
            let x = amp * (2.0 * PI * freq_hz * i as f64 / sr).sin() as f32;
            let (yl, _) = dsp.process(x, x);
            if i >= skip {
                sum_in += (x as f64) * (x as f64);
                sum_out += (yl as f64) * (yl as f64);
            }
        }
        10.0 * (sum_out / sum_in).log10()
    }

    #[test]
    fn gain_db_moves_the_level_before_the_limiter() {
        let flat = |gain_db| AudioConfig { bass_boost_db: 0.0, treble_boost_db: 0.0, stereo_width: 1.0, limiter: false, gain_db };
        let level = |cfg| { let mut d = CarDsp::from_config(cfg, 48000.0); let mut o = 0.0; for _ in 0..2000 { o = d.process(0.1, 0.1).0; } o };
        assert!((level(flat(3.0)) - 0.1).abs() < 1e-3, "3 dB cancels the -3 dB headroom");
        assert!((level(flat(9.0)) / level(flat(3.0)) - 10f32.powf(6.0 / 20.0)).abs() < 1e-3);
        assert_eq!(AudioConfig::parse("gain_db = 40").gain_db, 12.0);
        assert_eq!(AudioConfig::parse("").gain_db, 0.0);
    }

    #[test]
    fn parses_audio_config_with_defaults_and_clamping() {
        let def = AudioConfig::parse("");
        assert_eq!(def.bass_boost_db, 2.5);
        assert_eq!(def.treble_boost_db, 1.0);
        assert_eq!(def.stereo_width, 1.05);
        assert!(def.limiter);

        let custom = AudioConfig::parse(
            "[audio]\nbass_boost_db = 5.0 # punchy\ntreble_boost_db = -1.5\nstereo_width = 1.2\nlimiter = false\n",
        );
        assert_eq!(custom.bass_boost_db, 5.0);
        assert_eq!(custom.treble_boost_db, -1.5);
        assert_eq!(custom.stereo_width, 1.2);
        assert!(!custom.limiter);

        let clamped = AudioConfig::parse("bass_boost_db = 99\ntreble_boost_db = -99\nstereo_width = 5.0");
        assert_eq!(clamped.bass_boost_db, 12.0);
        assert_eq!(clamped.treble_boost_db, -12.0);
        assert_eq!(clamped.stereo_width, 2.0);
    }

    #[test]
    fn low_shelf_and_high_shelf_response_match_targets() {
        let cfg = AudioConfig { bass_boost_db: 2.5, treble_boost_db: 1.0, stereo_width: 1.0, limiter: false, gain_db: 0.0 };
        let bass_db = measure_rms_db(CarDsp::from_config(cfg, 48000.0), 40.0, 0.2);
        let mid_db = measure_rms_db(CarDsp::from_config(cfg, 48000.0), 1000.0, 0.2);
        let high_db = measure_rms_db(CarDsp::from_config(cfg, 48000.0), 15000.0, 0.2);
        assert!((mid_db - PRE_EQ_HEADROOM_DB).abs() < 0.2, "1 kHz should match -3.0 dB headroom, got {mid_db:.2} dB");
        assert!((bass_db - (PRE_EQ_HEADROOM_DB + 2.5)).abs() < 0.4, "40 Hz bass gain was {bass_db:.2} dB");
        assert!((high_db - (PRE_EQ_HEADROOM_DB + 1.0)).abs() < 0.3, "15 kHz treble gain was {high_db:.2} dB");

        // Full-scale 0 dBFS 40 Hz tone with default config stays cleanly below LIMIT_CEILING without slamming.
        let mut lim = CarDsp::from_config(AudioConfig::default(), 48000.0);
        let mut peak = 0.0f32;
        for i in 0..24000usize {
            let x = (2.0 * PI * 40.0 * i as f64 / 48000.0).sin() as f32;
            let (yl, _) = lim.process(x, x);
            if i >= 12000 {
                peak = peak.max(yl.abs());
            }
        }
        assert!(peak < LIMIT_CEILING, "0 dBFS 40 Hz peak exceeded ceiling: {peak}");
        let fs_db = measure_rms_db(CarDsp::from_config(AudioConfig::default(), 48000.0), 40.0, 1.0);
        assert!(fs_db > -1.5 && fs_db < 0.0, "0 dBFS 40 Hz RMS gain unexpected: {fs_db:.2} dB");
    }

    #[test]
    fn stereo_width_and_soft_limiter_behave_cleanly() {
        let mut mono = CarDsp::from_config(
            AudioConfig { bass_boost_db: 0.0, treble_boost_db: 0.0, stereo_width: 0.0, limiter: false, gain_db: 0.0 },
            48000.0,
        );
        for _ in 0..960 {
            mono.process(0.0, 0.0);
        }
        let (l, r) = mono.process(0.6, -0.2);
        let expected = 0.2 * 10f32.powf((PRE_EQ_HEADROOM_DB / 20.0) as f32);
        assert!((l - expected).abs() < 1e-6 && (r - expected).abs() < 1e-6);

        // Below threshold: bit-exact transparent
        assert_eq!(soft_limit_stereo(0.5, -0.4), (0.5, -0.4));
        // Heavy overload (+12 dB bass boost): strictly bounded below 1.0 and preserves L/R ratio
        let (ll, lr) = soft_limit_stereo(4.0, -2.0);
        assert!(ll < 1.0 && ll > LIMIT_THRESHOLD);
        assert!((ll / -lr - 2.0).abs() < 1e-5);
    }

    #[test]
    fn reset_applies_smooth_20ms_ramp() {
        let mut dsp = CarDsp::from_config(AudioConfig::default(), 48000.0);
        for _ in 0..2000 {
            dsp.process(0.7, -0.7);
        }
        dsp.reset();
        let mut out = Vec::with_capacity(1000);
        for _ in 0..1000 {
            let (l, _) = dsp.process(0.5, 0.5);
            out.push(l);
        }
        assert_eq!(out[0], 0.0, "sample 0 after reset must start at 0.0");
        let max_step = out.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
        assert!(max_step < 0.01, "expected smooth ramp without step pop, max step was {max_step}");
        assert!((out[999] - out[990]).abs() < 1e-4, "expected steady output after 20 ms ramp");
    }

    #[test]
    fn cubic_hermite_and_drift_step() {
        assert!((cubic_hermite(0.0, 1.0, 2.0, 3.0, 0.0) - 1.0).abs() < 1e-6);
        assert!((cubic_hermite(0.0, 1.0, 2.0, 3.0, 1.0) - 2.0).abs() < 1e-6);
        assert!((cubic_hermite(0.0, 1.0, 2.0, 3.0, 0.5) - 1.5).abs() < 1e-6);

        let target = 8640.0;
        assert!((drift_step(target, target, 48000.0) - 1.0).abs() < 1e-9);
        // Inside +-15 ms deadband -> exact 1.0x
        assert!((drift_step(target + 480.0, target, 48000.0) - 1.0).abs() < 1e-9);
        assert!((drift_step(target - 480.0, target, 48000.0) - 1.0).abs() < 1e-9);
        // Outside deadband -> gentle nudge
        assert!(drift_step(target + 2400.0, target, 48000.0) > 1.0);
        assert!(drift_step(target - 2400.0, target, 48000.0) < 1.0);
        // Extremes clamp to +-0.15%
        assert_eq!(drift_step(target + 48000.0, target, 48000.0), 1.0015);
        assert_eq!(drift_step(target - 48000.0, target, 48000.0), 0.9985);

        // Exact SRC base ratios for 44.1 kHz and 96 kHz
        let b44 = 44100.0 / 48000.0;
        let b96 = 96000.0 / 48000.0;
        assert!((drift_step_for(44100.0, 48000.0, target + 480.0, target) - b44).abs() < 1e-12);
        assert!((drift_step_for(96000.0, 48000.0, target - 480.0, target) - b96).abs() < 1e-12);
        assert!((drift_step_for(44100.0, 48000.0, target + 48000.0, target) - b44 * 1.0015).abs() < 1e-12);
        assert!((drift_step_for(96000.0, 48000.0, target - 48000.0, target) - b96 * 0.9985).abs() < 1e-12);
    }
}
