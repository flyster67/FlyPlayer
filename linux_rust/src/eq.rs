pub const EQ_BAND_FREQS_HZ: [f64; 5] = [60.0, 230.0, 910.0, 3600.0, 14000.0];
pub const EQ_MIN_DB: f32 = -12.0;
pub const EQ_MAX_DB: f32 = 12.0;

pub fn perceptual_volume_gain(v: f32) -> f32 {
    if !v.is_finite() || v <= 0.0 {
        0.0
    } else {
        10.0_f32.powf((v.clamp(0.0, 1.0) - 1.0) * 2.5)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum EqPreset {
    Flat,
    BassBoost,
    Vocal,
    Rock,
    Acoustic,
    LateNight,
    Custom,
}
pub const ALL_PRESETS: [EqPreset; 6] = [
    EqPreset::Flat,
    EqPreset::BassBoost,
    EqPreset::Vocal,
    EqPreset::Rock,
    EqPreset::Acoustic,
    EqPreset::LateNight,
];

impl EqPreset {
    pub fn name(self) -> &'static str {
        match self {
            Self::Flat => "Flat",
            Self::BassBoost => "Bass Boost",
            Self::Vocal => "Vocal",
            Self::Rock => "Rock",
            Self::Acoustic => "Acoustic",
            Self::LateNight => "Late Night",
            Self::Custom => "Custom",
        }
    }
    pub fn from_name(name: &str) -> Self {
        ALL_PRESETS
            .into_iter()
            .find(|preset| preset.name().eq_ignore_ascii_case(name.trim()))
            .unwrap_or(Self::Custom)
    }
    pub fn bands(self) -> [f32; 5] {
        match self {
            Self::Flat | Self::Custom => [0.0; 5],
            Self::BassBoost => [6.0, 4.0, 0.0, 0.0, 1.0],
            Self::Vocal => [-2.0, 0.0, 4.0, 3.0, 1.0],
            Self::Rock => [4.0, 2.0, -1.0, 3.0, 4.0],
            Self::Acoustic => [3.0, 2.0, 1.0, 2.0, 3.0],
            Self::LateNight => [-4.0, -1.0, 2.0, 1.0, -3.0],
        }
    }
}

pub fn clamp_db(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(EQ_MIN_DB, EQ_MAX_DB)
    } else {
        0.0
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct EqConfig {
    pub enabled: bool,
    pub preset: String,
    pub bands: [f32; 5],
    pub bass_boost: bool,
    pub bass_boost_amount: i32,
}
impl Default for EqConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            preset: "Flat".into(),
            bands: [0.0; 5],
            bass_boost: false,
            bass_boost_amount: 0,
        }
    }
}
impl EqConfig {
    pub fn effective_bands(&self) -> [f32; 5] {
        let mut bands = self.bands.map(clamp_db);
        if self.bass_boost && self.bass_boost_amount > 0 {
            let amount = self.bass_boost_amount.clamp(0, 100) as f32 / 100.0;
            bands[0] = clamp_db(bands[0] + amount * 6.0);
            bands[1] = clamp_db(bands[1] + amount * 2.5);
        }
        bands
    }
    pub fn is_flat(&self) -> bool {
        self.effective_bands().iter().all(|gain| gain.abs() < 1e-4)
    }
    pub fn is_active(&self) -> bool {
        self.enabled && !self.is_flat()
    }
    pub fn preamp_db(&self) -> f32 {
        -self.effective_bands().into_iter().fold(0.0_f32, f32::max)
    }
    pub fn preamp_gain(&self) -> f32 {
        10.0_f32.powf(self.preamp_db() / 20.0)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BiquadCoeffs {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a0: f64,
    pub a1: f64,
    pub a2: f64,
}

fn biquad(band: usize, gain_db: f32, sample_rate: f64) -> BiquadCoeffs {
    if gain_db.abs() < 1e-4 {
        return BiquadCoeffs {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a0: 1.0,
            a1: 0.0,
            a2: 0.0,
        };
    }
    let amplitude = 10.0_f64.powf(gain_db as f64 / 40.0);
    let omega = 2.0 * std::f64::consts::PI * EQ_BAND_FREQS_HZ[band] / sample_rate;
    let cosine = omega.cos();
    let alpha = omega.sin()
        / (2.0
            * if band == 0 || band == 4 {
                std::f64::consts::FRAC_1_SQRT_2
            } else {
                1.0
            });
    let beta = 2.0 * amplitude.sqrt() * alpha;
    let plus = amplitude + 1.0;
    let minus = amplitude - 1.0;
    let values = match band {
        0 => [
            amplitude * (plus - minus * cosine + beta),
            2.0 * amplitude * (minus - plus * cosine),
            amplitude * (plus - minus * cosine - beta),
            plus + minus * cosine + beta,
            -2.0 * (minus + plus * cosine),
            plus + minus * cosine - beta,
        ],
        4 => [
            amplitude * (plus + minus * cosine + beta),
            -2.0 * amplitude * (minus + plus * cosine),
            amplitude * (plus + minus * cosine - beta),
            plus - minus * cosine + beta,
            2.0 * (minus - plus * cosine),
            plus - minus * cosine - beta,
        ],
        _ => [
            1.0 + alpha * amplitude,
            -2.0 * cosine,
            1.0 - alpha * amplitude,
            1.0 + alpha / amplitude,
            -2.0 * cosine,
            1.0 - alpha / amplitude,
        ],
    };
    BiquadCoeffs {
        b0: values[0],
        b1: values[1],
        b2: values[2],
        a0: values[3],
        a1: values[4],
        a2: values[5],
    }
}
pub fn compute_eq_biquads(config: &EqConfig, sample_rate: f64) -> Option<([BiquadCoeffs; 5], f32)> {
    if !config.is_active() || !sample_rate.is_finite() || sample_rate <= 28000.0 {
        return None;
    }
    let bands = config.effective_bands();
    Some((
        std::array::from_fn(|band| biquad(band, bands[band], sample_rate)),
        config.preamp_gain(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn volume_curve() {
        assert_eq!(perceptual_volume_gain(0.0), 0.0);
        assert_eq!(perceptual_volume_gain(1.0), 1.0);
        for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0] {
            assert_eq!(perceptual_volume_gain(invalid), 0.0);
        }
        for percent in 1..100 {
            let gain = perceptual_volume_gain(percent as f32 / 100.0);
            let next = perceptual_volume_gain((percent + 1) as f32 / 100.0);
            assert!(next > gain);
            assert!((20.0 * (next / gain).log10() - 0.5).abs() < 1e-4);
        }
    }
    #[test]
    fn bypass_presets_and_headroom() {
        let mut config = EqConfig::default();
        assert!(compute_eq_biquads(&config, 48000.0).is_none());
        config.enabled = true;
        assert!(compute_eq_biquads(&config, 48000.0).is_none());
        for preset in ALL_PRESETS {
            assert_eq!(EqPreset::from_name(preset.name()), preset);
        }
        config.bass_boost = true;
        config.bass_boost_amount = 100;
        assert_eq!(config.effective_bands(), [6.0, 2.5, 0.0, 0.0, 0.0]);
        assert_eq!(config.preamp_db(), -6.0);
        config.bands = [12.0; 5];
        assert_eq!(config.effective_bands(), [12.0; 5]);
        config.enabled = false;
        assert!(compute_eq_biquads(&config, 48000.0).is_none());
    }
    #[test]
    fn coefficients() {
        for band in 0..5 {
            assert_eq!(
                biquad(band, 0.0, 48000.0),
                BiquadCoeffs {
                    b0: 1.0,
                    b1: 0.0,
                    b2: 0.0,
                    a0: 1.0,
                    a1: 0.0,
                    a2: 0.0
                }
            );
            for gain in [-12.0, 12.0] {
                let coeff = biquad(band, gain, 48000.0);
                let omega = 2.0 * std::f64::consts::PI * EQ_BAND_FREQS_HZ[band] / 48000.0;
                let magnitude = |first: f64, second: f64, third: f64| {
                    (first + second * omega.cos() + third * (2.0 * omega).cos()).powi(2)
                        + (second * omega.sin() + third * (2.0 * omega).sin()).powi(2)
                };
                let response = magnitude(coeff.b0, coeff.b1, coeff.b2)
                    / magnitude(coeff.a0, coeff.a1, coeff.a2);
                assert_eq!(response > 1.0, gain > 0.0);
            }
        }
    }
}
