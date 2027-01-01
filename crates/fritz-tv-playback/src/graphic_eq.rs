//! Ten-band graphic equalizer plugin.
//!
//! The plugin can process timestamped PCM audio in a composed media graph.
//! For VLC's native audio output it applies the same profile through libVLC's
//! own equalizer API, keeping audio on the native playback clock.

use crate::{
    AudioChunk, EngineOutput, EngineOutputKind, EngineOutputProcessor, EngineOutputSink,
    EngineProcessorPlugin, EngineProcessorSession, PlaybackError, Player, PublishResult,
    QueuedProcessorPlugin,
};
use std::sync::{Arc, Mutex, RwLock, atomic::AtomicBool};

pub const GRAPHIC_EQ_BANDS_HZ: [u32; 10] = [
    60, 170, 310, 600, 1_000, 3_000, 6_000, 12_000, 14_000, 16_000,
];
const BAND_Q: f32 = 1.4;

#[derive(Debug, Clone, PartialEq)]
pub struct GraphicEqSettings {
    pub enabled: bool,
    pub preamp_db: f32,
    pub bands_db: [f32; 10],
}

impl Default for GraphicEqSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            preamp_db: 0.0,
            bands_db: [0.0; 10],
        }
    }
}

#[derive(Clone, Copy, Default)]
struct BiquadState {
    z1: f32,
    z2: f32,
}

#[derive(Default)]
struct FilterBank {
    sample_rate: u32,
    channels: usize,
    states: Vec<Vec<BiquadState>>,
}

#[derive(Clone)]
pub struct GraphicEqPlugin {
    settings: Arc<RwLock<GraphicEqSettings>>,
    filter_bank: Arc<Mutex<FilterBank>>,
}

impl Default for GraphicEqPlugin {
    fn default() -> Self {
        Self {
            settings: Arc::new(RwLock::new(GraphicEqSettings::default())),
            filter_bank: Arc::new(Mutex::new(FilterBank::default())),
        }
    }
}

impl GraphicEqPlugin {
    pub const ID: &'static str = "graphic-eq";
    pub const DISPLAY_NAME: &'static str = "Graphic EQ";

    pub fn settings(&self) -> GraphicEqSettings {
        self.settings
            .read()
            .map(|settings| settings.clone())
            .unwrap_or_default()
    }

    pub fn set_enabled(&self, enabled: bool) {
        if let Ok(mut settings) = self.settings.write() {
            settings.enabled = enabled;
        }
    }

    pub fn set_preamp(&self, value: f32) {
        if value.is_finite()
            && let Ok(mut settings) = self.settings.write()
        {
            settings.preamp_db = value.clamp(-20.0, 20.0);
        }
    }

    pub fn set_band(&self, index: usize, value: f32) {
        if index < 10
            && value.is_finite()
            && let Ok(mut settings) = self.settings.write()
        {
            settings.bands_db[index] = value.clamp(-20.0, 20.0);
        }
    }

    pub fn set_profile(&self, profile: GraphicEqSettings) {
        if let Ok(mut settings) = self.settings.write() {
            settings.enabled = profile.enabled;
            settings.preamp_db = if profile.preamp_db.is_finite() {
                profile.preamp_db.clamp(-20.0, 20.0)
            } else {
                0.0
            };
            for (target, value) in settings.bands_db.iter_mut().zip(profile.bands_db) {
                *target = if value.is_finite() {
                    value.clamp(-20.0, 20.0)
                } else {
                    0.0
                };
            }
        }
    }

    /// Apply the profile inside the active engine's native audio path.
    pub fn apply_to_player(&self, player: &Player) -> Result<(), PlaybackError> {
        let settings = self.settings();
        player.set_audio_equalizer(settings.enabled, settings.preamp_db, &settings.bands_db)
    }

    fn process_audio(&self, chunk: AudioChunk) -> Option<AudioChunk> {
        let settings = self.settings.read().ok()?.clone();
        if !settings.enabled {
            return Some(chunk);
        }
        let channels = usize::from(chunk.format.channels);
        let sample_rate = chunk.format.sample_rate;
        if channels == 0 || sample_rate == 0 {
            return None;
        }
        let mut bank = self.filter_bank.lock().ok()?;
        if bank.sample_rate != sample_rate || bank.channels != channels || bank.states.len() != 10 {
            bank.sample_rate = sample_rate;
            bank.channels = channels;
            bank.states = vec![vec![BiquadState::default(); channels]; 10];
        }
        let coefficients = GRAPHIC_EQ_BANDS_HZ
            .iter()
            .zip(settings.bands_db.iter())
            .map(|(frequency, gain)| {
                peaking_coefficients(sample_rate, *frequency as f32, BAND_Q, *gain)
            })
            .collect::<Vec<_>>();
        let preamp = 10.0_f32.powf(settings.preamp_db / 20.0);
        let mut samples = chunk.samples.to_vec();
        for frame in samples.chunks_exact_mut(channels) {
            for (channel, sample) in frame.iter_mut().enumerate() {
                let mut value = (*sample as f32 / 32768.0) * preamp;
                for (band, coeff) in coefficients.iter().enumerate() {
                    let state = &mut bank.states[band][channel];
                    let output = coeff.b0 * value + state.z1;
                    state.z1 = coeff.b1 * value - coeff.a1 * output + state.z2;
                    state.z2 = coeff.b2 * value - coeff.a2 * output;
                    value = output;
                }
                *sample = (value.clamp(-1.0, 0.9999695) * 32768.0).round() as i16;
            }
        }
        Some(AudioChunk {
            format: chunk.format,
            timestamp_ns: chunk.timestamp_ns,
            samples: Arc::from(samples),
        })
    }
}

#[derive(Clone, Copy)]
struct BiquadCoefficients {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

fn peaking_coefficients(
    sample_rate: u32,
    frequency: f32,
    q: f32,
    gain_db: f32,
) -> BiquadCoefficients {
    let nyquist = sample_rate as f32 * 0.5;
    let frequency = frequency.clamp(1.0, (nyquist * 0.95).max(1.0));
    let a = 10.0_f32.powf(gain_db / 40.0);
    let omega = 2.0 * std::f32::consts::PI * frequency / sample_rate as f32;
    let cosine = omega.cos();
    let alpha = omega.sin() / (2.0 * q);
    let a0 = 1.0 + alpha / a;
    BiquadCoefficients {
        b0: (1.0 + alpha * a) / a0,
        b1: (-2.0 * cosine) / a0,
        b2: (1.0 - alpha * a) / a0,
        a1: (-2.0 * cosine) / a0,
        a2: (1.0 - alpha / a) / a0,
    }
}

impl EngineOutputProcessor for GraphicEqPlugin {
    fn accepts(&self) -> &'static [EngineOutputKind] {
        &[EngineOutputKind::Audio]
    }

    fn try_process(&self, input: EngineOutput, output: &dyn EngineOutputSink) -> PublishResult {
        let EngineOutput::Audio(chunk) = input else {
            return PublishResult::Dropped;
        };
        let passthrough = chunk.clone();
        match self.process_audio(chunk) {
            Some(chunk) => output.try_publish(EngineOutput::Audio(chunk)),
            // A disabled, unavailable, or invalid effect must never create
            // an audio discontinuity; forward the untouched chunk instead.
            None => output.try_publish(EngineOutput::Audio(passthrough)),
        }
    }
}

impl EngineProcessorPlugin for GraphicEqPlugin {
    fn id(&self) -> &'static str {
        Self::ID
    }
    fn display_name(&self) -> &'static str {
        Self::DISPLAY_NAME
    }
    fn accepts(&self) -> &'static [EngineOutputKind] {
        &[EngineOutputKind::Audio]
    }
    fn outputs(&self) -> &'static [EngineOutputKind] {
        &[EngineOutputKind::Audio]
    }

    fn start(
        &self,
        output: Arc<dyn EngineOutputSink>,
        cancelled: Arc<AtomicBool>,
    ) -> Result<(Arc<dyn EngineOutputSink>, Box<dyn EngineProcessorSession>), PlaybackError> {
        let adapter = QueuedProcessorPlugin::new(
            Self::ID,
            Self::DISPLAY_NAME,
            Arc::new(self.clone()),
            &[EngineOutputKind::Audio],
            8,
        );
        adapter.start(output, cancelled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AudioFormat;

    fn audio(samples: &[i16]) -> AudioChunk {
        AudioChunk {
            format: AudioFormat {
                sample_rate: 48_000,
                channels: 1,
                bits_per_sample: 16,
            },
            timestamp_ns: 123,
            samples: Arc::from(samples.to_vec()),
        }
    }

    #[test]
    fn disabled_equalizer_preserves_the_original_pcm_buffer() {
        let plugin = GraphicEqPlugin::default();
        let input = audio(&[1000, -1000, 500, -500]);
        let original = Arc::clone(&input.samples);
        let output = plugin.process_audio(input).unwrap();
        assert!(Arc::ptr_eq(&original, &output.samples));
        assert_eq!(output.timestamp_ns, 123);
    }

    #[test]
    fn enabled_flat_profile_preserves_pcm_levels() {
        let plugin = GraphicEqPlugin::default();
        plugin.set_enabled(true);
        let input = audio(&[1000, -1000, 500, -500]);
        let output = plugin.process_audio(input).unwrap();
        for (actual, expected) in output.samples.iter().zip([1000_i16, -1000, 500, -500]) {
            assert!(actual.abs_diff(expected) <= 1);
        }
    }

    #[test]
    fn preamp_increases_signal_with_saturation_protection() {
        let plugin = GraphicEqPlugin::default();
        plugin.set_enabled(true);
        plugin.set_preamp(6.0);
        let output = plugin.process_audio(audio(&[4000, -4000])).unwrap();
        assert!(output.samples[0] > 4000);
        assert!(output.samples[1] < -4000);
    }

    #[test]
    fn rejects_invalid_audio_formats() {
        let plugin = GraphicEqPlugin::default();
        plugin.set_enabled(true);
        let mut input = audio(&[100, 200]);
        input.format.channels = 0;
        assert!(plugin.process_audio(input).is_none());
    }
}
