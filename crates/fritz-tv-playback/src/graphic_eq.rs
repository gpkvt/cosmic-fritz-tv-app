//! Native graphic equalizer plugin configuration.
//!
//! The actual DSP is delegated to the selected playback backend. The VLC
//! implementation uses libVLC's native ten-band equalizer so audio remains
//! on libVLC's clocked output path instead of being copied through the UI.

use crate::{PlaybackError, Player};

pub const GRAPHIC_EQ_BANDS_HZ: [u32; 10] = [
    60, 170, 310, 600, 1_000, 3_000, 6_000, 12_000, 14_000, 16_000,
];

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

/// User-facing audio effect plugin. It stores a bounded profile and applies
/// it through the active playback backend without introducing a second audio
/// pipeline or delaying the native audio sink.
#[derive(Debug, Clone, Default)]
pub struct GraphicEqPlugin {
    settings: GraphicEqSettings,
}

impl GraphicEqPlugin {
    pub const ID: &'static str = "graphic-eq";
    pub const DISPLAY_NAME: &'static str = "Graphic EQ";

    pub fn settings(&self) -> &GraphicEqSettings {
        &self.settings
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.settings.enabled = enabled;
    }

    pub fn set_preamp(&mut self, value: f32) {
        if value.is_finite() {
            self.settings.preamp_db = value.clamp(-20.0, 20.0);
        }
    }

    pub fn set_band(&mut self, index: usize, value: f32) {
        if index < self.settings.bands_db.len() && value.is_finite() {
            self.settings.bands_db[index] = value.clamp(-20.0, 20.0);
        }
    }

    pub fn set_profile(&mut self, settings: GraphicEqSettings) {
        self.settings.enabled = settings.enabled;
        self.set_preamp(settings.preamp_db);
        for (index, value) in settings.bands_db.into_iter().enumerate() {
            self.set_band(index, value);
        }
    }

    pub fn apply(&self, player: &Player) -> Result<(), PlaybackError> {
        player.set_audio_equalizer(
            self.settings.enabled,
            self.settings.preamp_db,
            &self.settings.bands_db,
        )
    }
}
