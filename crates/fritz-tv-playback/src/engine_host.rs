//! Backend-neutral owner for one selected engine session.
//!
//! The host owns session lifetime and cancellation; it does not inspect or
//! transform media. Plugins retain ownership of ingest, decoding and recovery.

use crate::{
    EngineInput, EngineOutputKind, EngineOutputRouter, EngineOutputSink, EnginePipelinePlan,
    EnginePlugin, EngineProcessorRegistry, EngineProcessorSession, EngineRegistry, EngineSession,
    PlaybackError,
};
use std::collections::{BTreeMap, HashMap};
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
        self.cancelled.store(true, Ordering::Release);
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
    pub fn restart_timeshift_source(&mut self, remain_paused: bool) -> Result<(), PlaybackError> {
        self.session
            .as_mut()
            .ok_or_else(|| PlaybackError::Pipeline("engine session has stopped".into()))?
            .restart_timeshift_source(remain_paused)
    }

    pub fn diagnostics(&self) -> Vec<String> {
        self.session
            .as_ref()
            .map_or_else(Vec::new, |session| session.diagnostics())
    }

    pub fn set_volume(&mut self, volume: f64) -> Result<(), PlaybackError> {
        self.session
            .as_mut()
            .ok_or_else(|| PlaybackError::Pipeline("engine session has stopped".into()))?
            .set_volume(volume)
    }
    pub fn set_muted(&mut self, muted: bool) -> Result<(), PlaybackError> {
        self.session
            .as_mut()
            .ok_or_else(|| PlaybackError::Pipeline("engine session has stopped".into()))?
            .set_muted(muted)
    }
    pub fn set_equalizer(
        &mut self,
        enabled: bool,
        preamp_db: f32,
        bands_db: &[f32; 10],
    ) -> Result<(), PlaybackError> {
        self.session
            .as_mut()
            .ok_or_else(|| PlaybackError::Pipeline("engine session has stopped".into()))?
            .set_equalizer(enabled, preamp_db, bands_db)
    }
    pub fn timeshift_progress(&self) -> Option<(u64, u64, u64, u64)> {
        self.session.as_ref()?.timeshift_progress()
    }
    pub fn seek_timeshift_relative(&mut self, seconds: i64) -> Result<u64, PlaybackError> {
        self.session
            .as_mut()
            .ok_or_else(|| PlaybackError::Pipeline("engine session has stopped".into()))?
            .seek_timeshift_relative(seconds)
    }
    pub fn seek_timeshift_bytes(&mut self, offset: u64) -> Result<u64, PlaybackError> {
        self.session
            .as_mut()
            .ok_or_else(|| PlaybackError::Pipeline("engine session has stopped".into()))?
            .seek_timeshift_bytes(offset)
    }
    pub fn recording_progress(&self) -> Option<(u64, u64, u64)> {
        self.session.as_ref()?.recording_progress()
    }
    pub fn seek_recording_bytes(&mut self, offset: u64) -> Result<u64, PlaybackError> {
        self.session
            .as_mut()
            .ok_or_else(|| PlaybackError::Pipeline("engine session has stopped".into()))?
            .seek_recording_bytes(offset)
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
    pub fn frame_summary(&self) -> Option<String> {
        self.session.as_ref()?.frame_summary()
    }
    pub fn latest_teletext_frame(&self) -> Option<crate::VideoFrame> {
        self.session.as_ref()?.latest_teletext_frame()
    }
    pub fn playback_stats(&self) -> Option<crate::PlaybackStats> {
        self.session.as_ref()?.playback_stats()
    }
    pub fn set_teletext_page(&mut self, page: u16) {
        if let Some(session) = self.session.as_mut() {
            session.set_teletext_page(page);
        }
    }
    pub fn set_teletext_subpage(&mut self, subpage: i32) {
        if let Some(session) = self.session.as_mut() {
            session.set_teletext_subpage(subpage);
        }
    }
    pub fn set_teletext_transparent(&mut self, transparent: bool) {
        if let Some(session) = self.session.as_mut() {
            session.set_teletext_transparent(transparent);
        }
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

/// Starts and owns a complete mixed engine/processor graph. Source engines
/// publish into per-node routers; processing stages are assembled downstream
/// first so every edge is connected before a source begins receiving media.
pub struct EnginePipelineHost;

impl EnginePipelineHost {
    pub fn start(
        plan: &EnginePipelinePlan,
        engines: &EngineRegistry,
        processors: &EngineProcessorRegistry,
        mut inputs: BTreeMap<String, EngineInput>,
        terminal: Arc<dyn EngineOutputSink>,
    ) -> Result<EnginePipelineSession, PlaybackError> {
        plan.validate_with_processors(engines, processors)
            .map_err(PlaybackError::Pipeline)?;
        for id in plan.plugins() {
            if engines.get(id).is_some() && !inputs.contains_key(id) {
                return Err(PlaybackError::Pipeline(format!(
                    "missing input for source engine: {id}"
                )));
            }
            if processors.get(id).is_some() && inputs.contains_key(id) {
                return Err(PlaybackError::Pipeline(format!(
                    "processor plugin cannot consume an external engine input: {id}"
                )));
            }
        }
        if let Some(unknown) = inputs.keys().find(|id| {
            let id = id.as_str();
            !plan
                .plugins()
                .iter()
                .any(|plugin_id| plugin_id.as_str() == id)
                || engines.get(id).is_none()
        }) {
            return Err(PlaybackError::Pipeline(format!(
                "input supplied for unknown or non-source plugin: {unknown}"
            )));
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let routers: HashMap<String, Arc<EngineOutputRouter>> = plan
            .plugins()
            .iter()
            .map(|id| (id.clone(), Arc::new(EngineOutputRouter::new())))
            .collect();
        let mut processor_inputs: HashMap<String, Arc<dyn EngineOutputSink>> = HashMap::new();
        let mut processor_sessions: Vec<HostedProcessorSession> = Vec::new();
        let mut engine_sessions: Vec<HostedEngineSession> = Vec::new();

        // The plan's topological order is downstream-first. Create each
        // processor's output route before constructing the stage feeding it.
        for id in plan.topological_order() {
            if let Some(plugin) = processors.get(&id) {
                let router = routers.get(&id).expect("validated graph node");
                connect_node_outputs(
                    plan,
                    &id,
                    plugin.outputs(),
                    router,
                    &processor_inputs,
                    &terminal,
                )?;
                let (input, session) = plugin.start(router.clone(), Arc::clone(&cancelled))?;
                processor_inputs.insert(id, input);
                processor_sessions.push(HostedProcessorSession(Some(session)));
            }
        }

        // Only source engines consume external inputs. They start last, after
        // every downstream processor and terminal consumer is ready.
        for id in plan.plugins() {
            if let Some(plugin) = engines.get(id) {
                let input = inputs.remove(id).ok_or_else(|| {
                    PlaybackError::Pipeline(format!("missing input for source engine: {id}"))
                })?;
                let router = routers.get(id).expect("validated graph node");
                connect_node_outputs(
                    plan,
                    id,
                    plugin.capabilities().outputs,
                    router,
                    &processor_inputs,
                    &terminal,
                )?;
                let session = plugin.start(input, router.clone(), Arc::clone(&cancelled))?;
                engine_sessions.push(HostedEngineSession {
                    session: Some(session),
                    cancelled: Arc::clone(&cancelled),
                });
            }
        }
        if !inputs.is_empty() {
            return Err(PlaybackError::Pipeline(format!(
                "inputs supplied for non-source or unknown plugins: {}",
                inputs.keys().cloned().collect::<Vec<_>>().join(", ")
            )));
        }
        Ok(EnginePipelineSession {
            engine_sessions,
            processor_sessions,
            cancelled,
        })
    }
}

fn connect_node_outputs(
    plan: &EnginePipelinePlan,
    id: &str,
    outputs: &[EngineOutputKind],
    router: &EngineOutputRouter,
    processor_inputs: &HashMap<String, Arc<dyn EngineOutputSink>>,
    terminal: &Arc<dyn EngineOutputSink>,
) -> Result<(), PlaybackError> {
    for kind in outputs {
        let edges = plan
            .connections()
            .iter()
            .filter(|edge| edge.from.as_str() == id && edge.output == *kind);
        let mut connected = false;
        for edge in edges {
            let input = processor_inputs.get(&edge.to).ok_or_else(|| {
                PlaybackError::Pipeline(format!("processor input is not ready: {}", edge.to))
            })?;
            router.connect(*kind, Arc::clone(input))?;
            connected = true;
        }
        if !connected {
            router.connect(*kind, Arc::clone(terminal))?;
        }
    }
    Ok(())
}

struct HostedProcessorSession(Option<Box<dyn EngineProcessorSession>>);

impl HostedProcessorSession {
    fn stop(&mut self) {
        if let Some(mut session) = self.0.take() {
            session.stop();
        }
    }
}

impl Drop for HostedProcessorSession {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct EnginePipelineSession {
    engine_sessions: Vec<HostedEngineSession>,
    processor_sessions: Vec<HostedProcessorSession>,
    cancelled: Arc<AtomicBool>,
}

impl EnginePipelineSession {
    fn primary(&self) -> Option<&HostedEngineSession> {
        self.engine_sessions.first()
    }
    fn primary_mut(&mut self) -> Option<&mut HostedEngineSession> {
        self.engine_sessions.first_mut()
    }

    pub fn set_paused(&mut self, paused: bool) -> Result<(), PlaybackError> {
        self.primary_mut()
            .ok_or_else(|| PlaybackError::Pipeline("pipeline has no source engine".into()))?
            .set_paused(paused)
    }
    pub fn seek_ns(&mut self, position_ns: u64) -> Result<(), PlaybackError> {
        self.primary_mut()
            .ok_or_else(|| PlaybackError::Pipeline("pipeline has no source engine".into()))?
            .seek_ns(position_ns)
    }
    pub fn restart_timeshift_source(&mut self, remain_paused: bool) -> Result<(), PlaybackError> {
        self.primary_mut()
            .ok_or_else(|| PlaybackError::Pipeline("pipeline has no source engine".into()))?
            .restart_timeshift_source(remain_paused)
    }
    pub fn set_volume(&mut self, volume: f64) -> Result<(), PlaybackError> {
        self.primary_mut()
            .ok_or_else(|| PlaybackError::Pipeline("pipeline has no source engine".into()))?
            .set_volume(volume)
    }
    pub fn set_muted(&mut self, muted: bool) -> Result<(), PlaybackError> {
        self.primary_mut()
            .ok_or_else(|| PlaybackError::Pipeline("pipeline has no source engine".into()))?
            .set_muted(muted)
    }
    pub fn set_equalizer(
        &mut self,
        enabled: bool,
        preamp_db: f32,
        bands_db: &[f32; 10],
    ) -> Result<(), PlaybackError> {
        self.primary_mut()
            .ok_or_else(|| PlaybackError::Pipeline("pipeline has no source engine".into()))?
            .set_equalizer(enabled, preamp_db, bands_db)
    }
    pub fn timeshift_progress(&self) -> Option<(u64, u64, u64, u64)> {
        self.primary()?.timeshift_progress()
    }
    pub fn seek_timeshift_relative(&mut self, seconds: i64) -> Result<u64, PlaybackError> {
        self.primary_mut()
            .ok_or_else(|| PlaybackError::Pipeline("pipeline has no source engine".into()))?
            .seek_timeshift_relative(seconds)
    }
    pub fn seek_timeshift_bytes(&mut self, offset: u64) -> Result<u64, PlaybackError> {
        self.primary_mut()
            .ok_or_else(|| PlaybackError::Pipeline("pipeline has no source engine".into()))?
            .seek_timeshift_bytes(offset)
    }
    pub fn recording_progress(&self) -> Option<(u64, u64, u64)> {
        self.primary()?.recording_progress()
    }
    pub fn seek_recording_bytes(&mut self, offset: u64) -> Result<u64, PlaybackError> {
        self.primary_mut()
            .ok_or_else(|| PlaybackError::Pipeline("pipeline has no source engine".into()))?
            .seek_recording_bytes(offset)
    }
    pub fn media_position_ms(&self) -> Option<u64> {
        self.primary()?.media_position_ms()
    }
    pub fn media_duration_ms(&self) -> Option<u64> {
        self.primary()?.media_duration_ms()
    }
    pub fn video_age(&self) -> Option<std::time::Duration> {
        self.primary()?.video_age()
    }
    pub fn latest_frame(&self) -> Option<crate::VideoFrame> {
        self.primary()?.latest_frame()
    }
    pub fn frame_summary(&self) -> Option<String> {
        self.primary()?.frame_summary()
    }
    pub fn latest_teletext_frame(&self) -> Option<crate::VideoFrame> {
        self.primary()?.latest_teletext_frame()
    }
    pub fn playback_stats(&self) -> Option<crate::PlaybackStats> {
        self.primary()?.playback_stats()
    }
    pub fn set_teletext_page(&mut self, page: u16) {
        if let Some(session) = self.primary_mut() {
            session.set_teletext_page(page);
        }
    }
    pub fn set_teletext_subpage(&mut self, subpage: i32) {
        if let Some(session) = self.primary_mut() {
            session.set_teletext_subpage(subpage);
        }
    }
    pub fn set_teletext_transparent(&mut self, value: bool) {
        if let Some(session) = self.primary_mut() {
            session.set_teletext_transparent(value);
        }
    }
    pub fn poll_error(&self) -> Option<String> {
        self.primary()?.poll_error()
    }

    pub fn stop(&mut self) {
        if self.cancelled.swap(true, Ordering::AcqRel) {
            return;
        }
        for session in &mut self.engine_sessions {
            session.stop();
        }
        for session in self.processor_sessions.iter_mut().rev() {
            session.stop();
        }
    }

    pub fn engine_diagnostics(&self) -> Vec<String> {
        self.engine_sessions
            .iter()
            .flat_map(HostedEngineSession::diagnostics)
            .collect()
    }
}

impl Drop for EnginePipelineSession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod pipeline_tests {
    use super::*;
    use crate::{
        AudioChunk, AudioFormat, EngineCapabilities, EngineOutput, EngineOutputKind,
        EngineProcessorPlugin, EngineProcessorSession, PublishResult,
    };
    use std::sync::mpsc;
    use std::time::Duration;

    struct Source;
    struct SourceSession;
    impl EngineSession for SourceSession {
        fn stop(&mut self) {}
        fn set_paused(&mut self, _paused: bool) -> Result<(), PlaybackError> {
            Ok(())
        }
        fn seek_ns(&mut self, _position_ns: u64) -> Result<(), PlaybackError> {
            Ok(())
        }
        fn diagnostics(&self) -> Vec<String> {
            Vec::new()
        }
    }
    impl EnginePlugin for Source {
        fn id(&self) -> &'static str {
            "source"
        }
        fn display_name(&self) -> &'static str {
            "Test source"
        }
        fn capabilities(&self) -> EngineCapabilities {
            EngineCapabilities {
                outputs: &[EngineOutputKind::Audio],
                live_input: true,
                pause: true,
                seek: true,
                audio_only: true,
            }
        }
        fn start(
            &self,
            _input: EngineInput,
            output: Arc<dyn EngineOutputSink>,
            _cancelled: Arc<AtomicBool>,
        ) -> Result<Box<dyn EngineSession>, PlaybackError> {
            let chunk = AudioChunk {
                format: AudioFormat {
                    sample_rate: 48_000,
                    channels: 1,
                    bits_per_sample: 16,
                },
                timestamp_ns: 0,
                samples: Arc::from(vec![1_i16, 2, 3]),
            };
            assert_eq!(
                output.try_publish(EngineOutput::Audio(chunk)),
                PublishResult::Accepted
            );
            Ok(Box::new(SourceSession))
        }
    }

    struct ForwardProcessor(&'static str);
    struct ForwardSession;
    struct ForwardSink(Arc<dyn EngineOutputSink>);
    impl EngineProcessorSession for ForwardSession {
        fn stop(&mut self) {}
    }
    impl EngineOutputSink for ForwardSink {
        fn try_publish(&self, output: EngineOutput) -> PublishResult {
            self.0.try_publish(output)
        }
    }
    impl EngineProcessorPlugin for ForwardProcessor {
        fn id(&self) -> &'static str {
            self.0
        }
        fn display_name(&self) -> &'static str {
            "Forward"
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
            _cancelled: Arc<AtomicBool>,
        ) -> Result<(Arc<dyn EngineOutputSink>, Box<dyn EngineProcessorSession>), PlaybackError>
        {
            Ok((Arc::new(ForwardSink(output)), Box::new(ForwardSession)))
        }
    }

    struct ChannelSink(mpsc::Sender<EngineOutput>);
    impl EngineOutputSink for ChannelSink {
        fn try_publish(&self, output: EngineOutput) -> PublishResult {
            self.0
                .send(output)
                .map(|_| PublishResult::Accepted)
                .unwrap_or(PublishResult::Closed)
        }
    }

    #[test]
    fn pipeline_fans_out_one_source_to_multiple_independent_processors() {
        let mut engines = EngineRegistry::new();
        engines.register(Arc::new(Source)).unwrap();
        let mut processors = EngineProcessorRegistry::new();
        processors
            .register(Arc::new(ForwardProcessor("left")))
            .unwrap();
        processors
            .register(Arc::new(ForwardProcessor("right")))
            .unwrap();

        let mut plan = EnginePipelinePlan::new();
        plan.add_plugin("source");
        plan.add_plugin("left");
        plan.add_plugin("right");
        plan.connect(
            "source",
            EngineOutputKind::Audio,
            "left",
            EngineOutputKind::Audio,
        );
        plan.connect(
            "source",
            EngineOutputKind::Audio,
            "right",
            EngineOutputKind::Audio,
        );

        let mut inputs = BTreeMap::new();
        inputs.insert("source".into(), EngineInput::Uri("test://source".into()));
        let (sender, receiver) = mpsc::channel();
        let terminal: Arc<dyn EngineOutputSink> = Arc::new(ChannelSink(sender));

        let mut session =
            EnginePipelineHost::start(&plan, &engines, &processors, inputs, terminal).unwrap();
        let first = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        let second = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(matches!(first, EngineOutput::Audio(_)));
        assert!(matches!(second, EngineOutput::Audio(_)));
        session.stop();
    }

    #[test]
    fn pipeline_starts_downstream_first_and_routes_source_media() {
        let mut engines = EngineRegistry::new();
        engines.register(Arc::new(Source)).unwrap();
        let mut processors = EngineProcessorRegistry::new();
        processors
            .register(Arc::new(ForwardProcessor("forward")))
            .unwrap();
        let mut plan = EnginePipelinePlan::new();
        plan.add_plugin("source");
        plan.add_plugin("forward");
        plan.connect(
            "source",
            EngineOutputKind::Audio,
            "forward",
            EngineOutputKind::Audio,
        );
        let mut inputs = BTreeMap::new();
        inputs.insert("source".into(), EngineInput::Uri("test://source".into()));
        let (sender, receiver) = mpsc::channel();
        let terminal: Arc<dyn EngineOutputSink> = Arc::new(ChannelSink(sender));

        let mut session =
            EnginePipelineHost::start(&plan, &engines, &processors, inputs, terminal).unwrap();
        let output = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(matches!(output, EngineOutput::Audio(_)));
        session.stop();
    }
}
