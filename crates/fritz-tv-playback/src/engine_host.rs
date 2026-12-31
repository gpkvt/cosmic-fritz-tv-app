//! Backend-neutral owner for one selected engine session.
//!
//! The host owns session lifetime and cancellation; it does not inspect or
//! transform media. Plugins retain ownership of ingest, decoding and recovery.

use crate::{EngineInput, EngineOutputSink, EnginePlugin, EngineRegistry, EngineSession, PlaybackError};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub struct EngineHost {
    registry: EngineRegistry,
}

impl EngineHost {
    pub fn new(registry: EngineRegistry) -> Self {
        Self { registry }
    }

    pub fn registry(&self) -> &EngineRegistry {
        &self.registry
    }

    pub fn start(
        &self,
        plugin_id: &str,
        input: EngineInput,
        output: Arc<dyn EngineOutputSink>,
    ) -> Result<HostedEngineSession, PlaybackError> {
        let plugin = self.registry.get(plugin_id).ok_or_else(|| {
            PlaybackError::Pipeline(format!("engine plugin not registered: {plugin_id}"))
        })?;
        HostedEngineSession::start(plugin, input, output)
    }
}

/// A running plugin session with shared cancellation state. Stop is idempotent
/// and Drop guarantees the plugin is asked to release its media resources.
pub struct HostedEngineSession {
    session: Option<Box<dyn EngineSession>>,
    cancelled: Arc<AtomicBool>,
}

impl HostedEngineSession {
    fn start(
        plugin: Arc<dyn EnginePlugin>,
        input: EngineInput,
        output: Arc<dyn EngineOutputSink>,
    ) -> Result<Self, PlaybackError> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let session = plugin.start(input, output, cancelled.clone())?;
        Ok(Self {
            session: Some(session),
            cancelled,
        })
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn stop(&mut self) {
        if self.cancelled.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(mut session) = self.session.take() {
            session.stop();
        }
    }

    pub fn set_paused(&mut self, paused: bool) -> Result<(), PlaybackError> {
        self.session
            .as_mut()
            .ok_or_else(|| PlaybackError::Pipeline("engine session has stopped".into()))?
            .set_paused(paused)
    }

    pub fn seek_ns(&mut self, position_ns: u64) -> Result<(), PlaybackError> {
        self.session
            .as_mut()
            .ok_or_else(|| PlaybackError::Pipeline("engine session has stopped".into()))?
            .seek_ns(position_ns)
    }

    pub fn diagnostics(&self) -> Vec<String> {
        self.session
            .as_ref()
            .map_or_else(Vec::new, |session| session.diagnostics())
    }

    pub fn set_volume(&mut self, volume: f64) -> Result<(), PlaybackError> {
        self.session.as_mut().ok_or_else(|| PlaybackError::Pipeline("engine session has stopped".into()))?.set_volume(volume)
    }
    pub fn set_muted(&mut self, muted: bool) -> Result<(), PlaybackError> {
        self.session.as_mut().ok_or_else(|| PlaybackError::Pipeline("engine session has stopped".into()))?.set_muted(muted)
    }
    pub fn set_equalizer(&mut self, enabled: bool, preamp_db: f32, bands_db: &[f32; 10]) -> Result<(), PlaybackError> {
        self.session.as_mut().ok_or_else(|| PlaybackError::Pipeline("engine session has stopped".into()))?.set_equalizer(enabled, preamp_db, bands_db)
    }
    pub fn timeshift_progress(&self) -> Option<(u64, u64, u64, u64)> {
        self.session.as_ref()?.timeshift_progress()
    }
    pub fn seek_timeshift_relative(&mut self, seconds: i64) -> Result<u64, PlaybackError> {
        self.session.as_mut().ok_or_else(|| PlaybackError::Pipeline("engine session has stopped".into()))?.seek_timeshift_relative(seconds)
    }
    pub fn seek_timeshift_bytes(&mut self, offset: u64) -> Result<u64, PlaybackError> {
        self.session.as_mut().ok_or_else(|| PlaybackError::Pipeline("engine session has stopped".into()))?.seek_timeshift_bytes(offset)
    }
    pub fn recording_progress(&self) -> Option<(u64, u64, u64)> {
        self.session.as_ref()?.recording_progress()
    }
    pub fn seek_recording_bytes(&mut self, offset: u64) -> Result<u64, PlaybackError> {
        self.session.as_mut().ok_or_else(|| PlaybackError::Pipeline("engine session has stopped".into()))?.seek_recording_bytes(offset)
    }
    pub fn media_position_ms(&self) -> Option<u64> {
        self.session.as_ref()?.media_position_ms()
    }
    pub fn media_duration_ms(&self) -> Option<u64> {
        self.session.as_ref()?.media_duration_ms()
    }
    pub fn video_age(&self) -> Option<std::time::Duration> {
        self.session.as_ref()?.video_age()
    }
    pub fn latest_frame(&self) -> Option<crate::VideoFrame> {
        self.session.as_ref()?.latest_frame()
    }
    pub fn set_teletext_page(&mut self, page: u16) {
        if let Some(session) = self.session.as_mut() { session.set_teletext_page(page); }
    }
    pub fn set_teletext_transparent(&mut self, transparent: bool) {
        if let Some(session) = self.session.as_mut() { session.set_teletext_transparent(transparent); }
    }
    pub fn poll_error(&self) -> Option<String> {
        self.session.as_ref()?.poll_error()
    }
}

impl Drop for HostedEngineSession {
    fn drop(&mut self) {
        self.stop();
    }
}
