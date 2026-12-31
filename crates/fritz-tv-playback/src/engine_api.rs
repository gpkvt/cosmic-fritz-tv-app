//! Backend-independent engine plugin contract.
//!
//! Engines own ingest, demux, decode, timing and recovery. The host only
//! selects a plugin, supplies an input, routes its output to consumers and
//! manages the session lifecycle. An engine is not required to render video.

use crate::{PlaybackError, VideoFrame};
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
