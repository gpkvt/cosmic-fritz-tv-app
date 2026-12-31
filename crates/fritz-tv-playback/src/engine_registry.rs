//! Registry for independent playback and analysis engine plugins.
//!
//! The registry contains no backend-specific types. Plugins are registered by
//! stable ID and selected by the host; each selected plugin creates its own
//! session and publishes through the output sink.

use crate::{EngineCapabilities, EngineOutputKind, EnginePlugin, EngineProcessorPlugin};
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
            let source = registry.capabilities(&edge.from).ok_or_else(|| {
                format!("engine plugin not registered: {}", edge.from)
            })?;
            if !source.outputs.contains(&edge.output) {
                return Err(format!(
                    "plugin {} does not produce {:?}",
                    edge.from, edge.output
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


#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EngineInput, EngineOutputSink, EngineSession, PlaybackError};
    use std::sync::atomic::AtomicBool;

    struct TestPlugin(&'static str, &'static [EngineOutputKind]);

    impl EnginePlugin for TestPlugin {
        fn id(&self) -> &'static str { self.0 }
        fn display_name(&self) -> &'static str { self.0 }
        fn capabilities(&self) -> EngineCapabilities {
            EngineCapabilities {
                outputs: self.1,
                live_input: true,
                pause: false,
                seek: false,
                audio_only: true,
            }
        }
        fn start(
            &self,
            _input: EngineInput,
            _output: Arc<dyn EngineOutputSink>,
            _cancelled: Arc<AtomicBool>,
        ) -> Result<Box<dyn EngineSession>, PlaybackError> {
            Err(PlaybackError::BackendUnavailable("test plugin"))
        }
    }

    fn registry() -> EngineRegistry {
        let mut registry = EngineRegistry::new();
        registry.register(Arc::new(TestPlugin("source", &[EngineOutputKind::Audio]))).unwrap();
        registry.register(Arc::new(TestPlugin("consumer", &[EngineOutputKind::Audio]))).unwrap();
        registry
    }

    #[test]
    fn validates_a_supported_connection() {
        let registry = registry();
        let mut plan = EnginePipelinePlan::new();
        plan.add_plugin("source");
        plan.add_plugin("consumer");
        plan.connect("source", EngineOutputKind::Audio, "consumer", EngineOutputKind::Audio);
        assert!(plan.validate(&registry).is_ok());
    }

    #[test]
    fn rejects_an_output_the_source_cannot_produce() {
        let registry = registry();
        let mut plan = EnginePipelinePlan::new();
        plan.add_plugin("source");
        plan.add_plugin("consumer");
        plan.connect("source", EngineOutputKind::Video, "consumer", EngineOutputKind::Video);
        assert!(plan.validate(&registry).unwrap_err().contains("does not produce"));
    }

    #[test]
    fn rejects_cycles() {
        let registry = registry();
        let mut plan = EnginePipelinePlan::new();
        plan.add_plugin("source");
        plan.add_plugin("consumer");
        plan.connect("source", EngineOutputKind::Audio, "consumer", EngineOutputKind::Audio);
        plan.connect("consumer", EngineOutputKind::Audio, "source", EngineOutputKind::Audio);
        assert!(plan.validate(&registry).unwrap_err().contains("cycle"));
    }
}


#[derive(Default)]
pub struct EngineProcessorRegistry {
    plugins: BTreeMap<&'static str, Arc<dyn EngineProcessorPlugin>>,
}

impl EngineProcessorRegistry {
    pub fn new() -> Self { Self::default() }

    pub fn register(&mut self, plugin: Arc<dyn EngineProcessorPlugin>) -> Result<(), &'static str> {
        let id = plugin.id();
        if self.plugins.contains_key(id) {
            return Err("processor plugin ID already registered");
        }
        self.plugins.insert(id, plugin);
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn EngineProcessorPlugin>> {
        self.plugins.get(id).cloned()
    }

    pub fn ids(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.plugins.keys().copied()
    }
}

impl EnginePipelinePlan {
    /// Validate a graph containing source engines and downstream processors.
    /// Engine nodes may only be sources; processor nodes accept routed media.
    pub fn validate_with_processors(
        &self,
        engines: &EngineRegistry,
        processors: &EngineProcessorRegistry,
    ) -> Result<(), String> {
        for id in &self.plugins {
            match (engines.get(id), processors.get(id)) {
                (None, None) => return Err(format!("plugin not registered: {id}")),
                (Some(_), Some(_)) => return Err(format!("plugin ID is ambiguous across engine and processor registries: {id}")),
                _ => {}
            }
        }
        let mut adjacency: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for edge in &self.connections {
            if !self.plugins.contains(&edge.from) || !self.plugins.contains(&edge.to) {
                return Err(format!("connection references plugin outside pipeline: {} -> {}", edge.from, edge.to));
            }
            if edge.output != edge.input {
                return Err(format!("media type mismatch on {} -> {}: {:?} cannot feed {:?}", edge.from, edge.to, edge.output, edge.input));
            }
            let source_outputs = if let Some(engine) = engines.get(&edge.from) {
                engine.capabilities().outputs.to_vec()
            } else {
                processors.get(&edge.from).ok_or_else(|| format!("plugin not registered: {}", edge.from))?.outputs().to_vec()
            };
            if !source_outputs.contains(&edge.output) {
                return Err(format!("plugin {} does not produce {:?}", edge.from, edge.output));
            }
            let target = processors.get(&edge.to).ok_or_else(|| {
                format!("plugin {} is an engine source and cannot consume graph input", edge.to)
            })?;
            if !target.accepts().contains(&edge.input) {
                return Err(format!("processor {} does not accept {:?}", edge.to, edge.input));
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
            if visited.contains(&node) { return Ok(()); }
            visiting.push(node);
            if let Some(next) = adjacency.get(node) {
                for target in next { visit(target, adjacency, visiting, visited)?; }
            }
            visiting.pop();
            visited.push(node);
            Ok(())
        }
        for id in &self.plugins {
            if processors.get(id).is_some()
                && !self.connections.iter().any(|edge| edge.to.as_str() == id.as_str())
            {
                return Err(format!("processor plugin has no incoming media connection: {id}"));
            }
        }
        let mut visiting = Vec::new();
        let mut visited = Vec::new();
        for id in &self.plugins { visit(id, &adjacency, &mut visiting, &mut visited)?; }
        Ok(())
    }

    pub fn topological_order(&self) -> Vec<String> {
        let mut visited = Vec::<String>::new();
        let mut order = Vec::<String>::new();
        fn visit(node: &str, edges: &[EngineConnection], visited: &mut Vec<String>, order: &mut Vec<String>) {
            if visited.iter().any(|id| id.as_str() == node) { return; }
            visited.push(node.to_owned());
            for edge in edges.iter().filter(|edge| edge.from.as_str() == node) {
                visit(&edge.to, edges, visited, order);
            }
            order.push(node.to_owned());
        }
        for id in &self.plugins { visit(id, &self.connections, &mut visited, &mut order); }
        order
    }
}
