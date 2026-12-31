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
    fn diagnostics(&self) -> Vec<String>;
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
#[derive(Default)]
pub struct EngineOutputRouter {
    targets: std::sync::Mutex<Vec<(EngineOutputKind, Arc<dyn EngineOutputSink>)>>,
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
        self.targets
            .lock()
            .map_err(|_| PlaybackError::Pipeline("output router lock poisoned".into()))?
            .push((kind, target));
        Ok(())
    }

    pub fn disconnect_kind(&self, kind: EngineOutputKind) -> Result<(), PlaybackError> {
        self.targets
            .lock()
            .map_err(|_| PlaybackError::Pipeline("output router lock poisoned".into()))?
            .retain(|(target_kind, _)| *target_kind != kind);
        Ok(())
    }
}

impl EngineOutputSink for EngineOutputRouter {
    fn try_publish(&self, output: EngineOutput) -> PublishResult {
        let kind = output.kind();
        let targets = match self.targets.try_lock() {
            Ok(targets) => targets
                .iter()
                .filter(|(target_kind, _)| *target_kind == kind)
                .map(|(_, target)| Arc::clone(target))
                .collect::<Vec<_>>(),
            Err(_) => return PublishResult::Dropped,
        };
        if targets.is_empty() {
            return PublishResult::Dropped;
        }

        let mut accepted = false;
        let mut closed = 0;
        for target in &targets {
            match target.try_publish(output.clone()) {
                PublishResult::Accepted => accepted = true,
                PublishResult::Closed => closed += 1,
                PublishResult::Dropped => {}
            }
        }
        if accepted {
            PublishResult::Accepted
        } else if closed == targets.len() {
            PublishResult::Closed
        } else {
            PublishResult::Dropped
        }
    }
}


/// Interface for downstream processing plugins (filters, converters,
/// renderers, and other media consumers). Implementations must accept input quickly
/// and use their own bounded work queue; expensive inference belongs on their
/// worker thread, never in the upstream media callback.
pub trait EngineOutputProcessor: Send + Sync {
    fn accepts(&self) -> &'static [EngineOutputKind];
    fn try_process(&self, input: EngineOutput) -> PublishResult;
}

/// Adapts a processing plugin to the common router sink contract.
pub struct ProcessorSink<P: EngineOutputProcessor> {
    processor: Arc<P>,
}

impl<P: EngineOutputProcessor> ProcessorSink<P> {
    pub fn new(processor: Arc<P>) -> Self {
        Self { processor }
    }
}

impl<P: EngineOutputProcessor> EngineOutputSink for ProcessorSink<P> {
    fn try_publish(&self, output: EngineOutput) -> PublishResult {
        if !self.processor.accepts().contains(&output.kind()) {
            return PublishResult::Dropped;
        }
        self.processor.try_process(output)
    }
}


/// Queue-backed adapter for expensive or independently paced processors.
/// Publishing is a try_send only: when its bounded queue is full, input is
/// dropped immediately instead of applying backpressure to live playback.
pub struct QueuedProcessorSink<P: EngineOutputProcessor + 'static> {
    sender: std::sync::mpsc::SyncSender<EngineOutput>,
    accepted: &'static [EngineOutputKind],
    worker: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
    _processor: Arc<P>,
}

impl<P: EngineOutputProcessor + 'static> QueuedProcessorSink<P> {
    pub fn new(processor: Arc<P>, capacity: usize) -> Result<Self, PlaybackError> {
        let accepted = processor.accepts();
        let (sender, receiver) = std::sync::mpsc::sync_channel(capacity.max(1));
        let worker_processor = Arc::clone(&processor);
        let worker = std::thread::Builder::new()
            .name("cosmic-tv-plugin-processor".into())
            .spawn(move || {
                while let Ok(output) = receiver.recv() {
                    if worker_processor.accepts().contains(&output.kind()) {
                        let _ = worker_processor.try_process(output);
                    }
                }
            })
            .map_err(|error| PlaybackError::Pipeline(format!("processor worker: {error}")))?;
        Ok(Self {
            sender,
            accepted,
            worker: std::sync::Mutex::new(Some(worker)),
            _processor: processor,
        })
    }

    /// Stop accepting work, drain the bounded queue, then join its worker.
    pub fn shutdown(&self) {
        if let Ok(mut worker) = self.worker.lock() {
            if let Some(worker) = worker.take() {
                drop(self.sender.clone());
                let _ = worker.join();
            }
        }
    }
}

impl<P: EngineOutputProcessor + 'static> EngineOutputSink for QueuedProcessorSink<P> {
    fn try_publish(&self, output: EngineOutput) -> PublishResult {
        if !self.accepted.contains(&output.kind()) {
            return PublishResult::Dropped;
        }
        match self.sender.try_send(output) {
            Ok(()) => PublishResult::Accepted,
            Err(std::sync::mpsc::TrySendError::Full(_)) => PublishResult::Dropped,
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => PublishResult::Closed,
        }
    }
}

impl<P: EngineOutputProcessor + 'static> Drop for QueuedProcessorSink<P> {
    fn drop(&mut self) {
        // Dropping the sender closes the worker channel. Join only during
        // teardown; never from the media publication callback.
        if let Ok(worker) = self.worker.get_mut() {
            if let Some(worker) = worker.take() {
                let _ = worker.join();
            }
        }
    }
}
