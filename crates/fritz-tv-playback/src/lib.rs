pub mod vlc;
mod engine_api;
mod engine_registry;
pub use engine_registry::EngineRegistry;
mod engine_host;
pub use engine_host::{EngineHost, HostedEngineSession};
mod engine_vlc;
pub use engine_vlc::VlcEnginePlugin;
#[cfg(feature = "gstreamer")]
mod engine_gstreamer;
#[cfg(feature = "gstreamer")]
pub use engine_gstreamer::GStreamerEnginePlugin;
pub use engine_api::{
    AudioChunk, AudioFormat, EngineCapabilities, EngineInput, EngineOutput,
    EngineOutputKind, EngineOutputSink, EnginePlugin, EngineSession, PublishResult, TextSegment,
};
pub mod recording;
pub use recording::RecordingCursor;
pub mod timeshift;
pub use timeshift::{
    TimeshiftCursor, TimeshiftError, TimeshiftStore, TimeshiftWindow, TimeshiftWriter,
};

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use std::collections::VecDeque;
use std::sync::{
// Existing backend implementation follows below.
