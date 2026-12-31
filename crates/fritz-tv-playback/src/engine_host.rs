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
}

impl Drop for HostedEngineSession {
    fn drop(&mut self) {
        self.stop();
    }
}
