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


/// Declarative composition of independently registered plugins. Edges describe
/// media routing; the graph builder validates compatibility and cycles before
/// the host starts any plugin or allocates media-path resources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineConnection {
    pub from: String,
    pub output: EngineOutputKind,
    pub to: String,
    pub input: EngineOutputKind,
}

#[derive(Debug, Clone, Default)]
pub struct EnginePipelinePlan {
    plugins: Vec<String>,
    connections: Vec<EngineConnection>,
}

impl EnginePipelinePlan {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_plugin(&mut self, id: impl Into<String>) {
        let id = id.into();
        if !self.plugins.contains(&id) {
            self.plugins.push(id);
        }
    }

    pub fn connect(
        &mut self,
        from: impl Into<String>,
        output: EngineOutputKind,
        to: impl Into<String>,
        input: EngineOutputKind,
    ) {
        self.connections.push(EngineConnection {
            from: from.into(),
            output,
            to: to.into(),
            input,
        });
    }

    pub fn plugins(&self) -> &[String] {
        &self.plugins
    }

    pub fn connections(&self) -> &[EngineConnection] {
        &self.connections
    }

    pub fn validate(&self, registry: &EngineRegistry) -> Result<(), String> {
        for id in &self.plugins {
            if registry.get(id).is_none() {
                return Err(format!("engine plugin not registered: {id}"));
            }
        }

        let mut adjacency: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for edge in &self.connections {
            if !self.plugins.contains(&edge.from) || !self.plugins.contains(&edge.to) {
                return Err(format!(
                    "connection references plugin outside pipeline: {} -> {}",
                    edge.from, edge.to
                ));
            }
            if edge.output != edge.input {
                return Err(format!(
                    "media type mismatch on {} -> {}: {:?} cannot feed {:?}",
                    edge.from, edge.to, edge.output, edge.input
                ));
            }
            adjacency.entry(&edge.from).or_default().push(&edge.to);
        }

        fn visit<'a>(
            node: &'a str,
            adjacency: &BTreeMap<&'a str, Vec<&'a str>>,
            visiting: &mut Vec<&'a str>,
            visited: &mut Vec<&'a str>,
        ) -> Result<(), String> {
            if visiting.contains(&node) {
                return Err(format!("plugin pipeline contains a cycle at {node}"));
            }
            if visited.contains(&node) {
                return Ok(());
            }
            visiting.push(node);
            if let Some(next) = adjacency.get(node) {
                for target in next {
                    visit(target, adjacency, visiting, visited)?;
                }
            }
            visiting.pop();
            visited.push(node);
            Ok(())
        }

        let mut visiting = Vec::new();
        let mut visited = Vec::new();
        for id in &self.plugins {
            visit(id, &adjacency, &mut visiting, &mut visited)?;
        }
        Ok(())
    }
}
