//! Registry for independent playback and analysis engine plugins.
//!
//! The registry contains no backend-specific types. Plugins are registered by
//! stable ID and selected by the host; each selected plugin creates its own
//! session and publishes through the output sink.

use crate::{EngineCapabilities, EnginePlugin};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Default)]
pub struct EngineRegistry {
    plugins: BTreeMap<&'static str, Arc<dyn EnginePlugin>>,
}

impl EngineRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a plugin. Duplicate IDs are rejected so engine selection
    /// remains deterministic and cannot silently replace a running backend.
    pub fn register(&mut self, plugin: Arc<dyn EnginePlugin>) -> Result<(), &'static str> {
        let id = plugin.id();
        if self.plugins.contains_key(id) {
            return Err("engine plugin ID already registered");
        }
        self.plugins.insert(id, plugin);
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn EnginePlugin>> {
        self.plugins.get(id).cloned()
    }

    pub fn ids(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.plugins.keys().copied()
    }

    pub fn capabilities(&self, id: &str) -> Option<EngineCapabilities> {
        self.get(id).map(|plugin| plugin.capabilities())
    }

    pub fn len(&self) -> usize {
        self.plugins.len()
    }

    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }
}
