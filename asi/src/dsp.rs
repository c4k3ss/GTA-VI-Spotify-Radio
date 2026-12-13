//! Car Audio DSP (low-shelf bass boost, high-shelf warm treble EQ, stereo width, soft-knee limiter) and smooth cubic
//! Hermite resampling helpers for the 48 kHz game mixer (`inject.rs`).
//!
//! Configured in `vi_radio.toml` under `[audio]` (or top-level):
//! ```toml
//! [audio]
//! bass_boost_db = 3.5     # 95 Hz low-shelf (-12.0 .. +12.0 dB)
//! treble_boost_db = 1.0   # 8 kHz high-shelf (-12.0 .. +12.0 dB)
//! stereo_width = 1.05     # Mid/Side width (0.0 = mono, 1.0 = neutral, up to 2.0)
//! limiter = true          # soft-knee stereo-linked limiter so boosted bass never clips
//! ```
use std::f64::consts::PI;

pub const DEFAULT_BASS_BOOST_DB: f64 = 3.5;
pub const DEFAULT_TREBLE_BOOST_DB: f64 = 1.0;
pub const DEFAULT_STEREO_WIDTH: f32 = 1.05;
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
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            bass_boost_db: DEFAULT_BASS_BOOST_DB,
            treble_boost_db: DEFAULT_TREBLE_BOOST_DB,
            stereo_width: DEFAULT_STEREO_WIDTH,
            limiter: true,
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
}

impl CarDsp {
    pub const fn bypassed() -> Self {
        Self {
            bass: [Biquad::identity(), Biquad::identity()],
            treble: [Biquad::identity(), Biquad::identity()],
            width: 1.0,
            limiter: true,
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
        }
    }

    /// Process one stereo sample pair `(l, r)` in place through low-shelf, high-shelf, stereo width, and soft-knee limiter.
    #[inline]
    pub fn process(&mut self, l: f32, r: f32) -> (f32, f32) {
        let mut l = self.treble[0].process(self.bass[0].process(l as f64)) as f32;
        let mut r = self.treble[1].process(self.bass[1].process(r as f64)) as f32;

        if (self.width - 1.0).abs() > 1e-4 {
            let mid = (l + r) * 0.5;
            let side = (l - r) * 0.5 * self.width;
            l = mid + side;
            r = mid - side;
        }

        if self.limiter {
            (l, r) = soft_limit_stereo(l, r);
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

/// Proportional clock-drift resampling step (`frames_in / frames_out`) centered on `target_q` frames.
/// Gently pulls queue fill back toward `target_q` (~180 ms) with an inaudible max deviation of ±0.8%.
#[inline]
pub fn drift_step(q_ema: f64, target_q: f64, sr: f64) -> f64 {
    let err_s = (q_ema - target_q) / sr;
    (1.0 + err_s * 0.04).clamp(0.992, 1.008)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure_rms_db(mut dsp: CarDsp, freq_hz: f64, amp: f32) -> f64 {
        let sr = 48000.0;
        let total = 24000usize; // 0.5 s
        let skip = 12000usize;  // skip transient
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
    fn parses_audio_config_with_defaults_and_clamping() {
        let def = AudioConfig::parse("");
        assert_eq!(def.bass_boost_db, 3.5);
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
        let cfg = AudioConfig { bass_boost_db: 3.5, treble_boost_db: 1.0, stereo_width: 1.0, limiter: false };
        let bass_db = measure_rms_db(CarDsp::from_config(cfg, 48000.0), 40.0, 0.2);
        let mid_db = measure_rms_db(CarDsp::from_config(cfg, 48000.0), 1000.0, 0.2);
        let high_db = measure_rms_db(CarDsp::from_config(cfg, 48000.0), 15000.0, 0.2);
        assert!((bass_db - 3.5).abs() < 0.4, "40 Hz bass boost was {bass_db:.2} dB");
        assert!(mid_db.abs() < 0.2, "1 kHz midrange should stay flat, got {mid_db:.2} dB");
        assert!((high_db - 1.0).abs() < 0.3, "15 kHz treble boost was {high_db:.2} dB");
    }

    #[test]
    fn stereo_width_and_soft_limiter_behave_cleanly() {
        let mut mono = CarDsp::from_config(
            AudioConfig { bass_boost_db: 0.0, treble_boost_db: 0.0, stereo_width: 0.0, limiter: false },
            48000.0,
        );
        let (l, r) = mono.process(0.6, -0.2);
        assert!((l - 0.2).abs() < 1e-6 && (r - 0.2).abs() < 1e-6);

        // Below threshold: bit-exact transparent
        assert_eq!(soft_limit_stereo(0.5, -0.4), (0.5, -0.4));
        // Heavy overload (+12 dB bass boost): strictly bounded below 1.0 and preserves L/R ratio
        let (ll, lr) = soft_limit_stereo(4.0, -2.0);
        assert!(ll < 1.0 && ll > LIMIT_THRESHOLD);
        assert!((ll / -lr - 2.0).abs() < 1e-5);
    }

    #[test]
    fn cubic_hermite_and_drift_step() {
        assert!((cubic_hermite(0.0, 1.0, 2.0, 3.0, 0.0) - 1.0).abs() < 1e-6);
        assert!((cubic_hermite(0.0, 1.0, 2.0, 3.0, 1.0) - 2.0).abs() < 1e-6);
        assert!((cubic_hermite(0.0, 1.0, 2.0, 3.0, 0.5) - 1.5).abs() < 1e-6);

        let target = 8640.0;
        assert!((drift_step(target, target, 48000.0) - 1.0).abs() < 1e-9);
        assert!(drift_step(target + 2400.0, target, 48000.0) > 1.0); // fuller -> read slightly faster
        assert!(drift_step(target - 2400.0, target, 48000.0) < 1.0); // emptier -> read slightly slower
        assert_eq!(drift_step(target + 48000.0, target, 48000.0), 1.008);
        assert_eq!(drift_step(target - 48000.0, target, 48000.0), 0.992);
        assert!((drift_step(0.0, target, 48000.0) - 0.9928).abs() < 1e-9);
    }
}
