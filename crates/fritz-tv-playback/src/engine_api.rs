//! Backend-independent engine plugin contract.
//!
//! Engines own ingest, demux, decode, timing and recovery. The host only
//! selects a plugin, supplies an input, routes its output to consumers and
//! manages the session lifecycle. An engine is not required to render video.

use crate::{PlaybackError, RecordingCursor, TimeshiftCursor, VideoFrame};
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineOutputKind {
    Audio,
    Video,
    Text,
    Metadata,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineCapabilities {
    pub outputs: &'static [EngineOutputKind],
    pub live_input: bool,
    pub pause: bool,
    pub seek: bool,
    pub audio_only: bool,
}

pub enum EngineInput {
    Uri(String),
    /// Live MPEG-TS supplied by the host. This reader is transferred to the
    /// plugin; its producer must use a bounded queue and discard stale packets.
    TransportStream(Box<dyn Read + Send>),
    /// A bounded rolling live-TV cursor with the decoder's mandatory delay.
    Timeshift {
        cursor: TimeshiftCursor,
        bitrate_bits_per_second: Arc<std::sync::atomic::AtomicU64>,
    },
    /// Recorded transport stream; growing captures can wait at the live EOF.
    Recording {
        cursor: RecordingCursor,
        growing: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
    },
}

#[derive(Debug, Clone)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
    /// Interleaved signed 16-bit PCM.
    pub bits_per_sample: u16,
}

#[derive(Debug, Clone)]
pub struct AudioChunk {
    pub format: AudioFormat,
    pub timestamp_ns: u64,
    pub samples: Arc<[i16]>,
}

#[derive(Debug, Clone)]
pub struct TextSegment {
    pub start_ns: u64,
    pub end_ns: u64,
    pub language: Option<String>,
    pub text: String,
    pub translated: bool,
}

#[derive(Debug, Clone)]
pub enum EngineOutput {
    Audio(AudioChunk),
    Video(VideoFrame),
    Text(TextSegment),
    Metadata { key: String, value: String },
}

/// Output callback should publish quickly and never block the engine's live
/// ingest path. Consumers may drop stale video, while audio/text can use their
/// own bounded queues and policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishResult {
    Accepted,
    Dropped,
    Closed,
}

pub trait EngineOutputSink: Send + Sync {
    /// Must be a nonblocking publication attempt. Implementations use bounded
    /// per-output queues and return Dropped rather than blocking live ingest.
    fn try_publish(&self, output: EngineOutput) -> PublishResult;
}

pub trait EngineSession: Send {
    fn stop(&mut self);
    fn set_paused(&mut self, paused: bool) -> Result<(), PlaybackError>;
    fn seek_ns(&mut self, position_ns: u64) -> Result<(), PlaybackError>;
    fn restart_timeshift_source(&mut self, _remain_paused: bool) -> Result<(), PlaybackError> {
        Err(PlaybackError::BackendUnavailable(
            "timeshift source restart",
        ))
    }
    fn diagnostics(&self) -> Vec<String>;

    fn set_volume(&mut self, _volume: f64) -> Result<(), PlaybackError> {
        Err(PlaybackError::BackendUnavailable("volume control"))
    }
    fn set_muted(&mut self, _muted: bool) -> Result<(), PlaybackError> {
        Err(PlaybackError::BackendUnavailable("mute control"))
    }
    fn set_equalizer(
        &mut self,
        _enabled: bool,
        _preamp_db: f32,
        _bands_db: &[f32; 10],
    ) -> Result<(), PlaybackError> {
        Err(PlaybackError::BackendUnavailable("graphic equalizer"))
    }
    fn timeshift_progress(&self) -> Option<(u64, u64, u64, u64)> {
        None
    }
    fn seek_timeshift_relative(&mut self, _seconds: i64) -> Result<u64, PlaybackError> {
        Err(PlaybackError::BackendUnavailable("timeshift seeking"))
    }
    fn seek_timeshift_bytes(&mut self, _offset: u64) -> Result<u64, PlaybackError> {
        Err(PlaybackError::BackendUnavailable("timeshift seeking"))
    }
    fn recording_progress(&self) -> Option<(u64, u64, u64)> {
        None
    }
    fn seek_recording_bytes(&mut self, _offset: u64) -> Result<u64, PlaybackError> {
        Err(PlaybackError::BackendUnavailable("recording seeking"))
    }
    fn media_position_ms(&self) -> Option<u64> {
        None
    }
    fn media_duration_ms(&self) -> Option<u64> {
        None
    }
    fn video_age(&self) -> Option<std::time::Duration> {
        None
    }
    fn latest_frame(&self) -> Option<VideoFrame> {
        None
    }
    fn latest_teletext_frame(&self) -> Option<VideoFrame> {
        None
    }
    fn frame_summary(&self) -> Option<String> {
        None
    }
    fn playback_stats(&self) -> Option<crate::PlaybackStats> {
        None
    }
    fn set_teletext_page(&mut self, _page: u16) {}
    fn set_teletext_subpage(&mut self, _subpage: i32) {}
    fn set_teletext_transparent(&mut self, _transparent: bool) {}
    fn poll_error(&self) -> Option<String> {
        None
    }
}

pub trait EnginePlugin: Send + Sync {
    fn id(&self) -> &'static str;
    fn display_name(&self) -> &'static str;
    fn capabilities(&self) -> EngineCapabilities;

    /// Start an independent engine session. Input reading and decoding belong
    /// to the plugin; output delivery is through the host-provided sink.
    fn start(
        &self,
        input: EngineInput,
        output: Arc<dyn EngineOutputSink>,
        cancelled: Arc<AtomicBool>,
    ) -> Result<Box<dyn EngineSession>, PlaybackError>;
}

/// Lifecycle for a downstream processing stage in a composed media graph.
pub trait EngineProcessorSession: Send {
    fn stop(&mut self);
}

/// A processing plugin accepts selected media types and publishes zero or
/// more output types to the next graph stage. The returned input sink must
/// publish nonblocking; expensive work belongs on a bounded worker queue.
pub trait EngineProcessorPlugin: Send + Sync {
    fn id(&self) -> &'static str;
    fn display_name(&self) -> &'static str;
    fn accepts(&self) -> &'static [EngineOutputKind];
    fn outputs(&self) -> &'static [EngineOutputKind];
    fn start(
        &self,
        output: Arc<dyn EngineOutputSink>,
        cancelled: Arc<AtomicBool>,
    ) -> Result<EngineProcessorAttachment, PlaybackError>;
}

pub fn cancellation_requested(cancelled: &AtomicBool) -> bool {
    cancelled.load(Ordering::Acquire)
}

/// Returns the media type without inspecting or copying its payload.
impl EngineOutput {
    pub fn kind(&self) -> EngineOutputKind {
        match self {
            Self::Audio(_) => EngineOutputKind::Audio,
            Self::Video(_) => EngineOutputKind::Video,
            Self::Text(_) => EngineOutputKind::Text,
            Self::Metadata { .. } => EngineOutputKind::Metadata,
        }
    }
}

/// A nonblocking fan-out router for composed engine pipelines.
///
/// Multiple consumers can subscribe to the same output kind, so one decoded
/// audio stream can feed playback and independent processing plugins in
/// parallel. Routing is by media type; the router never transforms payloads.
/// Each target is responsible for bounded queues and dropping stale work.
/// A processor session together with the sink it writes to.
pub type EngineProcessorAttachment = (Arc<dyn EngineOutputSink>, Box<dyn EngineProcessorSession>);

/// Snapshot of the output targets, swapped atomically when targets change.
pub type EngineOutputTargets = Arc<Vec<(EngineOutputKind, Arc<dyn EngineOutputSink>)>>;

#[derive(Default)]
pub struct EngineOutputRouter {
    targets: std::sync::Mutex<EngineOutputTargets>,
}

impl EngineOutputRouter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn connect(
        &self,
        kind: EngineOutputKind,
        target: Arc<dyn EngineOutputSink>,
    ) -> Result<(), PlaybackError> {
        let mut targets = self
            .targets
            .lock()
            .map_err(|_| PlaybackError::Pipeline("output router lock poisoned".into()))?;
        Arc::make_mut(&mut *targets).push((kind, target));
        Ok(())
    }

    pub fn disconnect_kind(&self, kind: EngineOutputKind) -> Result<(), PlaybackError> {
        let mut targets = self
            .targets
            .lock()
            .map_err(|_| PlaybackError::Pipeline("output router lock poisoned".into()))?;
        Arc::make_mut(&mut *targets).retain(|(target_kind, _)| *target_kind != kind);
        Ok(())
    }
}

impl EngineOutputSink for EngineOutputRouter {
    fn try_publish(&self, output: EngineOutput) -> PublishResult {
        let kind = output.kind();
        // Clone one Arc snapshot and release the mutex before calling
        // consumers. This keeps the hot path allocation-free and prevents a
        // consumer from extending the router's configuration lock hold time.
        let targets = match self.targets.try_lock() {
            Ok(targets) => Arc::clone(&targets),
            Err(_) => return PublishResult::Dropped,
        };
        let mut matched = 0usize;
        let mut accepted = false;
        let mut closed = 0usize;
        for (target_kind, target) in targets.iter() {
            if *target_kind != kind {
                continue;
            }
            matched += 1;
            match target.try_publish(output.clone()) {
                PublishResult::Accepted => accepted = true,
                PublishResult::Closed => closed += 1,
                PublishResult::Dropped => {}
            }
        }
        if accepted {
            PublishResult::Accepted
        } else if matched > 0 && closed == matched {
            PublishResult::Closed
        } else {
            PublishResult::Dropped
        }
    }
}

/// Interface for downstream processing plugins (filters, converters,
/// renderers, and other media consumers). Implementations must accept input quickly
/// and use their own bounded work queue; expensive processing belongs on their
/// worker thread, never in the upstream media callback.
pub trait EngineOutputProcessor: Send + Sync {
    fn accepts(&self) -> &'static [EngineOutputKind];
    fn try_process(&self, input: EngineOutput, output: &dyn EngineOutputSink) -> PublishResult;
}

/// Adapts a processing plugin to the common router sink contract.
pub struct ProcessorSink<P: EngineOutputProcessor> {
    processor: Arc<P>,
    output: Arc<dyn EngineOutputSink>,
}

impl<P: EngineOutputProcessor> ProcessorSink<P> {
    pub fn new(processor: Arc<P>, output: Arc<dyn EngineOutputSink>) -> Self {
        Self { processor, output }
    }
}

impl<P: EngineOutputProcessor> EngineOutputSink for ProcessorSink<P> {
    fn try_publish(&self, output: EngineOutput) -> PublishResult {
        if !self.processor.accepts().contains(&output.kind()) {
            return PublishResult::Dropped;
        }
        self.processor.try_process(output, self.output.as_ref())
    }
}

/// Queue-backed adapter for expensive or independently paced processors.
/// Publishing is a try_send only: when its bounded queue is full, input is
/// dropped immediately instead of applying backpressure to live playback.
/// Audio is deliberately excluded: bypassing a queued audio processor when its
/// queue is full can publish newer chunks ahead of older queued chunks. Audio
/// processors must use a synchronous, nonblocking ProcessorSink or a dedicated
/// ordered real-time audio path instead.
pub struct QueuedProcessorSink<P: EngineOutputProcessor + 'static> {
    sender: std::sync::Mutex<Option<std::sync::mpsc::SyncSender<EngineOutput>>>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    accepted: &'static [EngineOutputKind],
    _processor: Arc<P>,
}

impl<P: EngineOutputProcessor + 'static> QueuedProcessorSink<P> {
    pub fn new(
        processor: Arc<P>,
        output: Arc<dyn EngineOutputSink>,
        capacity: usize,
    ) -> Result<Self, PlaybackError> {
        let accepted = processor.accepts();
        if accepted.contains(&EngineOutputKind::Audio) {
            return Err(PlaybackError::BackendUnavailable(
                "queued audio processors are disabled because overflow bypass can reorder audio chunks; use an ordered real-time audio processor",
            ));
        }
        let (sender, receiver) = std::sync::mpsc::sync_channel::<EngineOutput>(capacity.max(1));
        let worker_processor = Arc::clone(&processor);
        let output_sink = Arc::clone(&output);
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        std::thread::Builder::new()
            .name("cosmic-tv-plugin-processor".into())
            .spawn(move || {
                while let Ok(output) = receiver.recv() {
                    if worker_cancelled.load(Ordering::Acquire) {
                        break;
                    }
                    if worker_processor.accepts().contains(&output.kind()) {
                        let _ = worker_processor.try_process(output, output_sink.as_ref());
                    }
                }
            })
            .map_err(|error| PlaybackError::Pipeline(format!("processor worker: {error}")))?;
        Ok(Self {
            sender: std::sync::Mutex::new(Some(sender)),
            cancelled,
            accepted,
            _processor: processor,
        })
    }
}

impl<P: EngineOutputProcessor + 'static> EngineOutputSink for QueuedProcessorSink<P> {
    fn try_publish(&self, output: EngineOutput) -> PublishResult {
        if !self.accepted.contains(&output.kind()) {
            return PublishResult::Dropped;
        }
        if self.cancelled.load(Ordering::Acquire) {
            return PublishResult::Closed;
        }
        let sender = match self.sender.try_lock() {
            Ok(sender) => sender,
            Err(_) => return PublishResult::Dropped,
        };
        let Some(sender) = sender.as_ref() else {
            return PublishResult::Closed;
        };
        match sender.try_send(output) {
            Ok(()) => PublishResult::Accepted,
            Err(std::sync::mpsc::TrySendError::Full(_)) => PublishResult::Dropped,
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => PublishResult::Closed,
        }
    }
}

impl<P: EngineOutputProcessor + 'static> QueuedProcessorSink<P> {
    pub fn shutdown(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Ok(mut sender) = self.sender.lock() {
            let _ = sender.take();
        }
    }
}

impl<P: EngineOutputProcessor + 'static> Drop for QueuedProcessorSink<P> {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        if let Ok(sender) = self.sender.get_mut() {
            let _ = sender.take();
        }
    }
}

/// Adapts any processing plugin to the graph lifecycle using a bounded
/// asynchronous input queue. Output kinds are declared explicitly so graph
/// validation can reject incompatible edges before startup.
pub struct QueuedProcessorPlugin<P: EngineOutputProcessor + 'static> {
    processor: Arc<P>,
    outputs: &'static [EngineOutputKind],
    capacity: usize,
    id: &'static str,
    display_name: &'static str,
}

impl<P: EngineOutputProcessor + 'static> QueuedProcessorPlugin<P> {
    pub fn new(
        id: &'static str,
        display_name: &'static str,
        processor: Arc<P>,
        outputs: &'static [EngineOutputKind],
        capacity: usize,
    ) -> Self {
        Self {
            processor,
            outputs,
            capacity: capacity.max(1),
            id,
            display_name,
        }
    }
}

struct QueuedProcessorPluginSession<P: EngineOutputProcessor + 'static> {
    sink: Arc<QueuedProcessorSink<P>>,
}

impl<P: EngineOutputProcessor + 'static> EngineProcessorSession
    for QueuedProcessorPluginSession<P>
{
    fn stop(&mut self) {
        self.sink.shutdown();
    }
}

impl<P: EngineOutputProcessor + 'static> EngineProcessorPlugin for QueuedProcessorPlugin<P> {
    fn id(&self) -> &'static str {
        self.id
    }
    fn display_name(&self) -> &'static str {
        self.display_name
    }
    fn accepts(&self) -> &'static [EngineOutputKind] {
        self.processor.accepts()
    }
    fn outputs(&self) -> &'static [EngineOutputKind] {
        self.outputs
    }

    fn start(
        &self,
        output: Arc<dyn EngineOutputSink>,
        _cancelled: Arc<AtomicBool>,
    ) -> Result<(Arc<dyn EngineOutputSink>, Box<dyn EngineProcessorSession>), PlaybackError> {
        let sink = Arc::new(QueuedProcessorSink::new(
            Arc::clone(&self.processor),
            output,
            self.capacity,
        )?);
        let input: Arc<dyn EngineOutputSink> = sink.clone();
        let session = QueuedProcessorPluginSession { sink };
        Ok((input, Box::new(session)))
    }
}

#[cfg(test)]
mod queued_processor_tests {
    use super::*;

    struct AudioProcessor;

    impl EngineOutputProcessor for AudioProcessor {
        fn accepts(&self) -> &'static [EngineOutputKind] {
            &[EngineOutputKind::Audio]
        }

        fn try_process(
            &self,
            _input: EngineOutput,
            _output: &dyn EngineOutputSink,
        ) -> PublishResult {
            PublishResult::Accepted
        }
    }

    struct NullSink;

    impl EngineOutputSink for NullSink {
        fn try_publish(&self, _output: EngineOutput) -> PublishResult {
            PublishResult::Accepted
        }
    }

    #[test]
    fn queued_processor_rejects_audio_to_preserve_chunk_order() {
        let result = QueuedProcessorSink::new(Arc::new(AudioProcessor), Arc::new(NullSink), 4);

        assert!(matches!(result, Err(PlaybackError::BackendUnavailable(_))));
    }
}
