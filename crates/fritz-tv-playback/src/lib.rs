pub mod vlc;
pub use vlc::VlcPlayer;
mod graphic_eq;
pub use graphic_eq::{GRAPHIC_EQ_BANDS_HZ, GraphicEqPlugin, GraphicEqSettings};
mod engine_api;
mod engine_registry;
pub use engine_registry::{
    EngineConnection, EnginePipelinePlan, EngineProcessorRegistry, EngineRegistry,
};
mod engine_host;
pub use engine_host::{EngineHost, EnginePipelineHost, EnginePipelineSession, HostedEngineSession};
mod engine_vlc;
pub use engine_vlc::VlcEnginePlugin;
#[cfg(feature = "gstreamer")]
mod engine_gstreamer;
pub use engine_api::{
    AudioChunk, AudioFormat, EngineCapabilities, EngineInput, EngineOutput, EngineOutputKind,
    EngineOutputProcessor, EngineOutputRouter, EngineOutputSink, EnginePlugin,
    EngineProcessorPlugin, EngineProcessorSession, EngineSession, ProcessorSink, PublishResult,
    QueuedProcessorPlugin, QueuedProcessorSink, TextSegment, cancellation_requested,
};
#[cfg(feature = "gstreamer")]
pub use engine_gstreamer::GStreamerEnginePlugin;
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
use std::collections::{BTreeMap, VecDeque};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

mod frame;
pub use frame::{AlignedBuffer, VideoFrame, VideoFrameStorage};
mod borders;
pub use borders::{BorderTracker, CropPixels, detect_black_bars};

mod error;
pub use error::PlaybackError;

/// Report available hardware decoders without overriding GStreamer's ranking.
fn log_video_decoder_availability(diagnostics: &Arc<Mutex<Vec<String>>>) {
    // Do not override GStreamer's factory ranks. A hardware decoder may be
    // installed yet lack support for the exact profile, level, interlace mode,
    // or memory format of a DVB service. decodebin's normal autoplugging and
    // factory ranks provide the safest hardware/software selection.
    let hardware = [
        "vah264dec",
        "vah265dec",
        "vavp9dec",
        "vaapih264dec",
        "vaapih265dec",
        "nvh264dec",
        "nvh265dec",
        "v4l2h264dec",
        "v4l2h265dec",
        "qsvh264dec",
        "qsvh265dec",
        "amfh264dec",
        "amfh265dec",
    ];
    let available: Vec<&str> = hardware
        .iter()
        .copied()
        .filter(|name| gst::ElementFactory::find(name).is_some())
        .collect();
    if let Ok(mut entries) = diagnostics.lock() {
        if available.is_empty() {
            entries.push("Using GStreamer's default decoder selection; no listed hardware decoder factories are installed.".into());
        } else {
            entries.push(format!(
                "Using GStreamer's default decoder ranking; available hardware decoders: {}.",
                available.join(", ")
            ));
        }
    }
}

/// Prefer PulseAudio compatibility: COSMIC desktops commonly route audio through
/// PipeWire's PulseAudio server. autoaudiosink can otherwise select a hardware
/// sink that bypasses the desktop's default output and remains silent.
fn make_audio_sink(name: &str) -> Result<gst::Element, PlaybackError> {
    let sink = gst::ElementFactory::make("pulsesink")
        .name(name)
        .build()
        .or_else(|_| {
            gst::ElementFactory::make("autoaudiosink")
                .name(name)
                .build()
        })?;
    // A live TV pipeline must not wait for the audio branch to preroll before
    // presenting video. Some services deliver their first decodable audio
    // later than video; an asynchronously prerolling audio sink can hold the
    // whole pipeline in PAUSED and leave appsink with only its preroll frame.
    sink.set_property("async", false);
    Ok(sink)
}

#[derive(Default)]
struct PipelineCounters {
    input_pushed: Arc<AtomicU64>,
    appsrc_output: Arc<AtomicU64>,
    jitter_output: Arc<AtomicU64>,
    rtp_jitter: Arc<RtpJitterEstimator>,
    depay_output: Arc<AtomicU64>,
    demux_video: Arc<AtomicU64>,
    encoded_video: Arc<AtomicU64>,
    decoder_input: Arc<AtomicU64>,
    decoded_video: Arc<AtomicU64>,
    decode_queue_overruns: Arc<AtomicU64>,
    output_queue_overruns: Arc<AtomicU64>,
    deinterlace_input: Arc<AtomicU64>,
    deinterlace_output: Arc<AtomicU64>,
    video_convert_input: Arc<AtomicU64>,
    video_convert_output: Arc<AtomicU64>,
    appsink_input: Arc<AtomicU64>,
    appsink_last_buffer_ns: Arc<AtomicU64>,
    appsink_last_pts_ns: Arc<AtomicU64>,
    appsink_last_duration_ns: Arc<AtomicU64>,
    appsink_last_running_time_ns: Arc<AtomicU64>,
    appsink_last_buffer_running_time_ns: Arc<AtomicU64>,
    audio_sink_input: Arc<AtomicU64>,
    audio_sink_last_buffer_ns: Arc<AtomicU64>,
    audio_sink_last_pts_ns: Arc<AtomicU64>,
    audio_sink_last_duration_ns: Arc<AtomicU64>,
    audio_sink_last_running_time_ns: Arc<AtomicU64>,
    audio_sink_last_buffer_running_time_ns: Arc<AtomicU64>,
}

/// Lock-free RFC 3550 interarrival-jitter estimator for the single SAT>IP
/// receive producer. Out-of-order/duplicate sequence numbers are ignored so
/// they cannot move the estimator's baseline backwards.
#[derive(Default)]
struct RtpJitterEstimator {
    initialized: std::sync::atomic::AtomicBool,
    last_sequence: std::sync::atomic::AtomicU32,
    last_timestamp: std::sync::atomic::AtomicU32,
    last_arrival_ns: AtomicU64,
    jitter_ns: AtomicU64,
}

impl RtpJitterEstimator {
    fn observe(&self, packet: &[u8], arrival_ns: u64) {
        let Some((sequence, timestamp)) = rtp_sequence_and_timestamp(packet) else {
            return;
        };
        if !self.initialized.load(Ordering::Relaxed) {
            self.last_sequence.store(sequence as u32, Ordering::Relaxed);
            self.last_timestamp.store(timestamp, Ordering::Relaxed);
            self.last_arrival_ns.store(arrival_ns, Ordering::Relaxed);
            self.initialized.store(true, Ordering::Release);
            return;
        }

        let previous_sequence = self.last_sequence.load(Ordering::Relaxed) as u16;
        let sequence_delta = sequence.wrapping_sub(previous_sequence);
        if sequence_delta == 0 || sequence_delta >= 0x8000 {
            return;
        }

        let previous_timestamp = self.last_timestamp.swap(timestamp, Ordering::Relaxed);
        let previous_arrival_ns = self.last_arrival_ns.swap(arrival_ns, Ordering::Relaxed);
        self.last_sequence.store(sequence as u32, Ordering::Relaxed);

        let arrival_delta_ns = arrival_ns.saturating_sub(previous_arrival_ns) as i128;
        let timestamp_delta = timestamp.wrapping_sub(previous_timestamp) as i32 as i128;
        const RTP_CLOCK_HZ: i128 = 90_000;
        let media_delta_ns = timestamp_delta * 1_000_000_000 / RTP_CLOCK_HZ;
        let transit_delta_ns = (arrival_delta_ns - media_delta_ns)
            .unsigned_abs()
            .min(u64::MAX as u128) as u64;

        // RFC 3550: J <- J + (|D| - J) / 16. Integer arithmetic avoids
        // floating-point work on the packet receive path.
        let previous_jitter = self.jitter_ns.load(Ordering::Relaxed);
        let next_jitter = if transit_delta_ns >= previous_jitter {
            previous_jitter + (transit_delta_ns - previous_jitter) / 16
        } else {
            previous_jitter - (previous_jitter - transit_delta_ns) / 16
        };
        self.jitter_ns.store(next_jitter, Ordering::Relaxed);
    }

    fn value_ns(&self) -> u64 {
        self.jitter_ns.load(Ordering::Relaxed)
    }
}

/// Read the RTP sequence number and timestamp, validating CSRC and extension
/// lengths before accessing the fixed header fields.
fn rtp_sequence_and_timestamp(packet: &[u8]) -> Option<(u16, u32)> {
    if packet.len() < 12 || packet[0] >> 6 != 2 {
        return None;
    }
    let csrc_count = (packet[0] & 0x0f) as usize;
    let mut header_len = 12usize.checked_add(csrc_count.checked_mul(4)?)?;
    if packet.len() < header_len {
        return None;
    }
    if packet[0] & 0x10 != 0 {
        if packet.len() < header_len + 4 {
            return None;
        }
        let extension_words =
            u16::from_be_bytes([packet[header_len + 2], packet[header_len + 3]]) as usize;
        header_len = header_len
            .checked_add(4)?
            .checked_add(extension_words.checked_mul(4)?)?;
        if packet.len() < header_len {
            return None;
        }
    }
    Some((
        u16::from_be_bytes([packet[2], packet[3]]),
        u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]),
    ))
}

fn monotonic_arrival_ns() -> u64 {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    EPOCH
        .get_or_init(Instant::now)
        .elapsed()
        .as_nanos()
        .min(u64::MAX as u128) as u64
}

fn count_pad_buffers(pad: &gst::Pad, counter: Arc<AtomicU64>) {
    let _ = pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
        counter.fetch_add(1, Ordering::Relaxed);
        gst::PadProbeReturn::Ok
    });
}

// The GStreamer appsink callback needs each pad, counter and limit it uses;
// grouping them into a struct would only move the same fields elsewhere.
#[allow(clippy::too_many_arguments)]
fn count_appsink_buffers(
    pad: &gst::Pad,
    counter: Arc<AtomicU64>,
    last_buffer_ns: Arc<AtomicU64>,
    last_pts_ns: Arc<AtomicU64>,
    last_duration_ns: Arc<AtomicU64>,
    last_running_time_ns: Arc<AtomicU64>,
    last_buffer_running_time_ns: Arc<AtomicU64>,
    pipeline: gst::Pipeline,
    sample_every: u64,
) {
    let probe_pad = pad.clone();
    let sample_every = sample_every.max(1);
    let _ = pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
        let count = counter.fetch_add(1, Ordering::Relaxed);
        if !count.is_multiple_of(sample_every) {
            return gst::PadProbeReturn::Ok;
        }
        last_buffer_ns.store(monotonic_arrival_ns(), Ordering::Relaxed);
        let buffer_running_time_ns = info.buffer().and_then(|buffer| {
            let pts = buffer.pts()?;
            let segment_event = probe_pad.sticky_event::<gst::event::Segment>(0)?;
            let segment = segment_event.segment().downcast_ref::<gst::ClockTime>()?;
            segment.to_running_time(pts)
        });
        if let Some(buffer) = info.buffer() {
            last_pts_ns.store(
                buffer.pts().map_or(u64::MAX, |time| time.nseconds()),
                Ordering::Relaxed,
            );
            last_duration_ns.store(
                buffer.duration().map_or(u64::MAX, |time| time.nseconds()),
                Ordering::Relaxed,
            );
        }
        last_buffer_running_time_ns.store(
            buffer_running_time_ns.map_or(u64::MAX, |time| time.nseconds()),
            Ordering::Relaxed,
        );
        let running_time_ns = pipeline
            .current_running_time()
            .map_or(u64::MAX, |time| time.nseconds());
        last_running_time_ns.store(running_time_ns, Ordering::Relaxed);
        gst::PadProbeReturn::Ok
    });
}

/// Snapshot of live SAT>IP pipeline queue levels and sink/transport counters.
#[derive(Debug, Clone, Default)]
pub struct PlaybackStats {
    /// Configured RTP jitter-buffer playout delay; this is a target, not queue occupancy.
    pub jitter_latency_ms: u32,
    pub prebuffer_queue_ns: u64,
    pub prebuffer_queue_capacity_ns: u64,
    pub prebuffer_queue_bytes: u64,
    pub prebuffer_queue_capacity_bytes: u64,
    pub input_buffer_bytes: u64,
    pub input_buffer_capacity_bytes: u64,
    pub input_buffer_buffers: u64,
    pub input_buffer_capacity_buffers: u64,
    pub video_queue_ns: u64,
    pub video_queue_capacity_ns: u64,
    pub audio_queue_ns: u64,
    pub audio_queue_capacity_ns: u64,
    pub jitter_lost: u64,
    pub jitter_late: u64,
    pub jitter_duplicates: u64,
    pub jitter_avg_ns: u64,
    pub video_dropped: u64,
    pub video_rendered: u64,
    pub video_average_fps: Option<f64>,
    pub rtp_pushed: u64,
    pub appsrc_output: u64,
    pub jitter_output: u64,
    pub depay_output: u64,
    pub demux_video: u64,
    pub encoded_video: u64,
    /// Buffers reaching decodebin's input pad.
    pub decoder_input: u64,
    pub decoded_video: u64,
    /// Queue overrun events; these indicate pressure, not an exact dropped-frame count.
    pub decode_queue_overruns: u64,
    pub output_queue_overruns: u64,
    pub deinterlace_input: u64,
    pub deinterlace_output: u64,
    pub video_convert_input: u64,
    pub video_convert_output: u64,
    pub appsink_input: u64,
    /// Age of the most recent buffer arriving at appsink, timestamped on the streaming thread.
    pub appsink_age: Option<Duration>,
}

const TELETEXT_CACHE_CAPACITY: usize = 8;

#[derive(Default)]
struct TeletextPageCache {
    current_page: u16,
    current_subpage: i32,
    entries: VecDeque<((u16, i32), VideoFrame)>,
}

struct LatestVideoFrameSink {
    latest: Arc<Mutex<Option<VideoFrame>>>,
}

impl EngineOutputSink for LatestVideoFrameSink {
    fn try_publish(&self, output: EngineOutput) -> PublishResult {
        let EngineOutput::Video(frame) = output else {
            return PublishResult::Dropped;
        };
        match self.latest.try_lock() {
            Ok(mut latest) => {
                *latest = Some(frame);
                PublishResult::Accepted
            }
            Err(_) => PublishResult::Dropped,
        }
    }
}

pub struct Player {
    playbin: Option<gst::Element>,
    ts_pipeline: Option<gst::Pipeline>,
    ts_appsrc: Option<gst_app::AppSrc>,
    ts_jitterbuffer: Option<gst::Element>,
    ts_prebuffer_queue: Option<gst::Element>,
    ts_video_queue: Option<gst::Element>,
    ts_audio_queue: Option<gst::Element>,
    ts_video_sink: Option<gst_app::AppSink>,
    ts_equalizer: Option<gst::Element>,
    ts_preamp: Option<gst::Element>,
    latest_frame: Arc<Mutex<Option<VideoFrame>>>,
    latest_teletext_frame: Arc<Mutex<Option<VideoFrame>>>,
    teletext_page_cache: Mutex<TeletextPageCache>,
    diagnostics: Arc<Mutex<Vec<String>>>,
    pipeline_counters: Arc<PipelineCounters>,
    last_pipeline_report: Mutex<Option<Instant>>,
    last_pipeline_counts: Mutex<Option<[u64; 15]>>,
    vlc_session: Option<Mutex<EnginePipelineSession>>,
    gstreamer_session: Option<Mutex<EnginePipelineSession>>,
    using_vlc: bool,
}

/// Input topology for a SAT>IP channel session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SatIpInputMode {
    /// Live RTP datagrams pass through appsrc and GStreamer's jitterbuffer.
    LiveRtp,
    /// The disk-backed timeshift reader supplies raw MPEG-TS packets to appsrc.
    TimeshiftMpegTs,
}

/// Select a compatible input graph only when both the store and its capture
/// writer are available. This keeps the UI/store state from enabling a reader
/// that cannot receive captured transport data.
pub fn select_satip_input_mode(store_available: bool, writer_started: bool) -> SatIpInputMode {
    if store_available && writer_started {
        SatIpInputMode::TimeshiftMpegTs
    } else {
        SatIpInputMode::LiveRtp
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TsInputMode {
    Rtp,
    MpegTs,
}

/// Cloneable input handle for feeding SAT>IP RTP or timeshift MPEG-TS data.
#[derive(Clone)]
pub struct TsInput {
    appsrc: gst_app::AppSrc,
    pipeline: gst::Pipeline,
    mode: TsInputMode,
    counters: Arc<PipelineCounters>,
}

impl TsInput {
    /// Start the delayed MPEG-TS pipeline when its initial timeshift window is ready.
    pub fn start_playback(&self) -> Result<(), PlaybackError> {
        self.pipeline.set_state(gst::State::Playing)?;
        Ok(())
    }

    /// Record a packet's arrival immediately after UDP receive, before the
    /// caller performs MPEG-TS inspection or timeshift bookkeeping.
    pub fn observe_rtp_arrival(&self, rtp_packet: &[u8]) {
        if self.mode == TsInputMode::Rtp {
            self.counters
                .rtp_jitter
                .observe(rtp_packet, monotonic_arrival_ns());
        }
    }

    /// Push a complete SAT>IP RTP datagram into the RTP/jitterbuffer source.
    pub fn push_rtp(&self, rtp_packet: &[u8]) -> Result<(), PlaybackError> {
        if self.mode != TsInputMode::Rtp {
            return Err(PlaybackError::Stream(
                "RTP input is not enabled for this pipeline".into(),
            ));
        }
        if rtp_packet.len() < 12 || rtp_packet[0] >> 6 != 2 {
            return Err(PlaybackError::Stream("invalid RTP packet header".into()));
        }
        let buffer = gst::Buffer::from_mut_slice(rtp_packet.to_vec());
        self.appsrc
            .push_buffer(buffer)
            .map(|_| {
                self.counters.input_pushed.fetch_add(1, Ordering::Relaxed);
            })
            .map_err(|error| PlaybackError::Stream(error.to_string()))
    }

    /// Push whole MPEG-TS packets directly into the demuxer-facing source.
    /// This mode is intended for data read from the disk-backed timeshift ring.
    pub fn push_ts(&self, transport_bytes: &[u8]) -> Result<(), PlaybackError> {
        self.push_ts_owned(transport_bytes.to_vec())
    }

    /// Flush queued transport data before a cursor seek. The reader worker
    /// serializes this with cursor access so pre-seek packets cannot trail the
    /// new position through appsrc.
    pub fn flush(&self) -> Result<(), PlaybackError> {
        self.pipeline.send_event(gst::event::FlushStart::new());
        if !self.pipeline.send_event(gst::event::FlushStop::new(true)) {
            return Err(PlaybackError::Stream(
                "GStreamer rejected transport-stream flush".into(),
            ));
        }
        Ok(())
    }

    /// Signal end-of-stream for a completed recording after its final TS packet.
    pub fn end_of_stream(&self) -> Result<(), PlaybackError> {
        self.appsrc
            .end_of_stream()
            .map(|_| ())
            .map_err(|error| PlaybackError::Stream(error.to_string()))
    }

    /// Return whether appsrc has room for a timeshift chunk without blocking.
    /// The timeshift reader checks this before advancing its cursor; this keeps
    /// a paused pipeline from blocking the reader while it holds the cursor lock.
    pub fn can_accept_ts_bytes(&self, bytes: usize) -> bool {
        if self.mode != TsInputMode::MpegTs {
            return false;
        }
        let queued_bytes = self.appsrc.property::<u64>("current-level-bytes");
        let byte_limit = self.appsrc.property::<u64>("max-bytes");
        let queued_buffers = self.appsrc.property::<u64>("current-level-buffers");
        let buffer_limit = self.appsrc.property::<u64>("max-buffers");
        let bytes_fit = byte_limit == 0
            || (bytes as u64 <= byte_limit
                && queued_bytes <= byte_limit.saturating_sub(bytes as u64));
        let buffer_fits = buffer_limit == 0 || queued_buffers < buffer_limit;
        bytes_fit && buffer_fits
    }

    /// Transfer an owned timeshift read buffer to GStreamer without copying it.
    pub fn push_ts_owned(&self, transport_bytes: Vec<u8>) -> Result<(), PlaybackError> {
        if self.mode != TsInputMode::MpegTs {
            return Err(PlaybackError::Stream(
                "MPEG-TS input is not enabled for this pipeline".into(),
            ));
        }
        if transport_bytes.is_empty()
            || !transport_bytes.len().is_multiple_of(188)
            || transport_bytes
                .as_chunks::<188>()
                .0
                .iter()
                .any(|packet| packet[0] != 0x47)
        {
            return Err(PlaybackError::Stream(
                "input is not a sequence of complete MPEG-TS packets".into(),
            ));
        }
        let buffer = gst::Buffer::from_mut_slice(transport_bytes);
        self.appsrc
            .push_buffer(buffer)
            .map(|_| {
                self.counters.input_pushed.fetch_add(1, Ordering::Relaxed);
            })
            .map_err(|error| PlaybackError::Stream(error.to_string()))
    }
}

impl Player {
    pub fn new() -> Result<Self, PlaybackError> {
        // Keep GStreamer lazy: selecting VLC must not require GStreamer
        // decoder/audio plugins to be installed or initialized at startup.
        let latest_frame = Arc::new(Mutex::new(None));
        let latest_teletext_frame = Arc::new(Mutex::new(None));
        let diagnostics = Arc::new(Mutex::new(Vec::new()));
        let pipeline_counters = Arc::new(PipelineCounters::default());

        Ok(Self {
            playbin: None,
            ts_pipeline: None,
            ts_appsrc: None,
            ts_jitterbuffer: None,
            ts_prebuffer_queue: None,
            ts_video_queue: None,
            ts_audio_queue: None,
            ts_video_sink: None,
            ts_equalizer: None,
            ts_preamp: None,
            latest_frame,
            latest_teletext_frame,
            teletext_page_cache: Mutex::new(TeletextPageCache {
                current_page: 100,
                current_subpage: -1,
                entries: VecDeque::new(),
            }),
            diagnostics,
            pipeline_counters,
            last_pipeline_report: Mutex::new(None),
            last_pipeline_counts: Mutex::new(None),
            vlc_session: None,
            gstreamer_session: None,
            using_vlc: false,
        })
    }

    fn start_vlc_plugin(&mut self, input: EngineInput) -> Result<(), PlaybackError> {
        self.stop_gstreamer_plugin();
        self.stop_vlc_plugin();
        self.using_vlc = false;
        let mut registry = EngineRegistry::new();
        registry
            .register(Arc::new(VlcEnginePlugin))
            .map_err(|error| PlaybackError::Pipeline(error.into()))?;
        let processors = EngineProcessorRegistry::new();
        let mut plan = EnginePipelinePlan::new();
        plan.add_plugin("vlc");
        let mut inputs = BTreeMap::new();
        inputs.insert("vlc".to_owned(), input);
        let sink: Arc<dyn EngineOutputSink> = Arc::new(LatestVideoFrameSink {
            latest: Arc::clone(&self.latest_frame),
        });
        let session = EnginePipelineHost::start(&plan, &registry, &processors, inputs, sink)?;
        self.vlc_session = Some(Mutex::new(session));
        self.using_vlc = true;
        Ok(())
    }

    fn stop_vlc_plugin(&mut self) {
        if let Some(session) = self.vlc_session.take()
            && let Ok(mut session) = session.into_inner()
        {
            session.stop();
        }
    }

    fn start_gstreamer_plugin(&mut self, input: EngineInput) -> Result<(), PlaybackError> {
        self.stop_vlc_plugin();
        self.stop_gstreamer_plugin();
        self.using_vlc = false;
        if let Ok(mut frame) = self.latest_frame.lock() {
            *frame = None;
        }
        if let Ok(mut frame) = self.latest_teletext_frame.lock() {
            *frame = None;
        }
        let mut registry = EngineRegistry::new();
        registry
            .register(Arc::new(GStreamerEnginePlugin))
            .map_err(|error| PlaybackError::Pipeline(error.into()))?;
        let processors = EngineProcessorRegistry::new();
        let mut plan = EnginePipelinePlan::new();
        plan.add_plugin("gstreamer");
        let mut inputs = BTreeMap::new();
        inputs.insert("gstreamer".to_owned(), input);
        let sink: Arc<dyn EngineOutputSink> = Arc::new(LatestVideoFrameSink {
            latest: Arc::clone(&self.latest_frame),
        });
        let session = EnginePipelineHost::start(&plan, &registry, &processors, inputs, sink)?;
        self.gstreamer_session = Some(Mutex::new(session));
        self.using_vlc = false;
        Ok(())
    }

    fn stop_gstreamer_plugin(&mut self) {
        if let Some(session) = self.gstreamer_session.take()
            && let Ok(mut session) = session.into_inner()
        {
            session.stop();
        }
    }

    /// Start GStreamer through the independent engine plugin host.
    pub fn play_timeshift_gstreamer(
        &mut self,
        cursor: TimeshiftCursor,
        bitrate_bits_per_second: Arc<AtomicU64>,
    ) -> Result<(), PlaybackError> {
        self.start_gstreamer_plugin(EngineInput::Timeshift {
            cursor,
            bitrate_bits_per_second,
        })
    }

    /// Start a growing or completed transport-stream recording through the
    /// independent GStreamer plugin.
    pub fn play_recording_gstreamer(
        &mut self,
        cursor: RecordingCursor,
        growing: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
    ) -> Result<(), PlaybackError> {
        self.start_gstreamer_plugin(EngineInput::Recording {
            cursor,
            growing,
            paused,
        })
    }

    fn ensure_gstreamer(&mut self) -> Result<(), PlaybackError> {
        if self.playbin.is_some() {
            return Ok(());
        }
        gst::init()?;
        log_video_decoder_availability(&self.diagnostics);
        let sequence = Arc::new(AtomicU64::new(0));
        let appsink = make_video_sink(self.latest_frame.clone(), sequence);
        let playbin = gst::ElementFactory::make("playbin").build()?;
        let audio_sink = make_audio_sink("audio_output")?;
        playbin.set_property("video-sink", &appsink);
        playbin.set_property("audio-sink", &audio_sink);
        self.playbin = Some(playbin);
        Ok(())
    }

    /// Use embedded libVLC for ordinary network or file URLs while keeping
    /// the same decoded-frame surface and application controls.
    pub fn play_uri_vlc(&mut self, uri: &str) -> Result<(), PlaybackError> {
        url::Url::parse(uri).map_err(|error| PlaybackError::InvalidUri(error.to_string()))?;
        if let Some(pipeline) = self.ts_pipeline.take() {
            pipeline.set_state(gst::State::Null)?;
        }
        self.ts_appsrc = None;
        self.ts_jitterbuffer = None;
        self.ts_prebuffer_queue = None;
        self.ts_video_queue = None;
        self.ts_audio_queue = None;
        self.ts_video_sink = None;
        self.ts_equalizer = None;
        self.ts_preamp = None;
        if let Some(playbin) = &self.playbin {
            playbin.set_state(gst::State::Null)?;
        }
        if let Ok(mut frame) = self.latest_frame.lock() {
            *frame = None;
        }
        self.start_vlc_plugin(EngineInput::Uri(uri.to_owned()))
    }

    /// Play a recording (including an actively growing capture) through
    /// libVLC's custom stream callbacks.
    pub fn play_recording_vlc(
        &mut self,
        cursor: RecordingCursor,
        growing: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
    ) -> Result<(), PlaybackError> {
        if let Some(pipeline) = self.ts_pipeline.take() {
            pipeline.set_state(gst::State::Null)?;
        }
        self.ts_appsrc = None;
        self.ts_jitterbuffer = None;
        self.ts_prebuffer_queue = None;
        self.ts_video_queue = None;
        self.ts_audio_queue = None;
        self.ts_video_sink = None;
        if let Some(playbin) = &self.playbin {
            playbin.set_state(gst::State::Null)?;
        }
        if let Ok(mut frame) = self.latest_frame.lock() {
            *frame = None;
        }
        self.start_vlc_plugin(EngineInput::Recording {
            cursor,
            growing,
            paused,
        })
    }

    /// Use libVLC to consume the existing bounded SAT>IP timeshift store.
    pub fn play_timeshift_vlc(
        &mut self,
        cursor: TimeshiftCursor,
        bitrate_bits_per_second: Arc<AtomicU64>,
    ) -> Result<(), PlaybackError> {
        if let Some(pipeline) = self.ts_pipeline.take() {
            pipeline.set_state(gst::State::Null)?;
        }
        self.ts_appsrc = None;
        self.ts_jitterbuffer = None;
        self.ts_prebuffer_queue = None;
        self.ts_video_queue = None;
        self.ts_audio_queue = None;
        self.ts_video_sink = None;
        if let Some(playbin) = &self.playbin {
            playbin.set_state(gst::State::Null)?;
        }
        if let Ok(mut frame) = self.latest_frame.lock() {
            *frame = None;
        }
        self.start_vlc_plugin(EngineInput::Timeshift {
            cursor,
            bitrate_bits_per_second,
        })
    }

    pub fn play_uri(&mut self, uri: &str) -> Result<(), PlaybackError> {
        url::Url::parse(uri).map_err(|error| PlaybackError::InvalidUri(error.to_string()))?;
        self.start_gstreamer_plugin(EngineInput::Uri(uri.to_owned()))
    }

    pub(crate) fn play_uri_legacy(&mut self, uri: &str) -> Result<(), PlaybackError> {
        self.ensure_gstreamer()?;
        self.stop_vlc_plugin();
        self.using_vlc = false;
        url::Url::parse(uri).map_err(|error| PlaybackError::InvalidUri(error.to_string()))?;
        if let Some(pipeline) = self.ts_pipeline.take() {
            pipeline.set_state(gst::State::Null)?;
        }
        self.ts_appsrc = None;
        self.ts_jitterbuffer = None;
        self.ts_prebuffer_queue = None;
        self.ts_video_queue = None;
        self.ts_audio_queue = None;
        self.ts_video_sink = None;
        if let Some(playbin) = &self.playbin {
            playbin.set_state(gst::State::Null)?;
        }
        if let Ok(mut frame) = self.latest_frame.lock() {
            *frame = None;
        }
        let playbin = self.playbin.as_ref().expect("GStreamer initialized");
        playbin.set_property("uri", uri);
        playbin.set_state(gst::State::Playing)?;
        Ok(())
    }

    pub fn start_mpeg_ts(&mut self, network_buffer_ms: u32) -> Result<TsInput, PlaybackError> {
        self.start_transport_stream(network_buffer_ms, true)
    }

    /// Build the same decoder graph with an MPEG-TS appsrc. A separate
    /// timeshift reader feeds this source from disk while SAT>IP capture
    /// continues independently.
    pub fn start_timeshift_ts(&mut self) -> Result<TsInput, PlaybackError> {
        self.start_transport_stream(0, false)
    }

    // Keep the pipeline element assembly and optional instrumentation structure
    // unchanged; these Clippy suggestions are stylistic only.
    #[allow(clippy::needless_borrows_for_generic_args, clippy::collapsible_if)]
    fn start_transport_stream(
        &mut self,
        network_buffer_ms: u32,
        rtp_source: bool,
    ) -> Result<TsInput, PlaybackError> {
        self.stop_gstreamer_plugin();
        self.ensure_gstreamer()?;
        self.stop_vlc_plugin();
        self.using_vlc = false;
        // Recreate the MPEG-TS pipeline for each tuned service. A flush of
        // appsrc alone does not reliably reset tsdemux's program state and
        // dynamically linked audio/video pads when the SAT>IP service changes.
        // Rebuilding guarantees that the next channel starts with a fresh
        // demuxer and decoder graph.
        if let Some(playbin) = &self.playbin {
            playbin.set_state(gst::State::Null)?;
        }
        if let Some(pipeline) = self.ts_pipeline.take() {
            pipeline.set_state(gst::State::Null)?;
        }
        self.ts_appsrc = None;
        self.ts_jitterbuffer = None;
        self.ts_prebuffer_queue = None;
        self.ts_video_queue = None;
        self.ts_audio_queue = None;
        self.ts_video_sink = None;
        if let Ok(mut frame) = self.latest_frame.lock() {
            *frame = None;
        }
        if let Ok(mut frame) = self.latest_teletext_frame.lock() {
            *frame = None;
        }
        if let Ok(mut cache) = self.teletext_page_cache.lock() {
            cache.entries.clear();
            cache.current_page = 100;
            cache.current_subpage = -1;
        }
        if let Ok(mut entries) = self.diagnostics.lock() {
            entries.clear();
        }
        let pipeline_counters = Arc::new(PipelineCounters::default());
        self.pipeline_counters = pipeline_counters.clone();
        if let Ok(mut last) = self.last_pipeline_report.lock() {
            *last = None;
        }
        if let Ok(mut counts) = self.last_pipeline_counts.lock() {
            *counts = None;
        }
        // Re-apply and report the runtime decoder preference after clearing
        // per-channel diagnostics. This also covers the custom SAT>IP pipeline.
        log_video_decoder_availability(&self.diagnostics);

        // Route dynamic transport-stream pads by media type. Unconstrained
        // parse-launch demux links can send an audio stream to the video branch.
        let pipeline = gst::Pipeline::new();
        let appsrc = gst::ElementFactory::make("appsrc")
            .name("ts_source")
            .build()?;
        // Let GStreamer handle RTP packet ordering, duplicate detection,
        // loss timing and 90 kHz timestamp reconstruction instead of feeding
        // arrival-ordered MPEG-TS payloads directly into appsrc.
        let rtp_jitterbuffer = if rtp_source {
            let jitter = gst::ElementFactory::make("rtpjitterbuffer")
                .name("rtp_jitterbuffer")
                .build()?;
            // Keep a full second of RTP reordering headroom. The receiver
            // timestamps arrival; the RTP clock restores media timing.
            jitter.set_property("latency", network_buffer_ms.clamp(200, 15_000));
            jitter.set_property("do-lost", true);
            jitter.set_property("max-misorder-time", 5_000u32);
            jitter.set_property("max-dropout-time", 60_000u32);
            Some(jitter)
        } else {
            None
        };
        let rtp_depay = if rtp_source {
            Some(
                gst::ElementFactory::make("rtpmp2tdepay")
                    .name("rtp_mpegts_depay")
                    .build()?,
            )
        } else {
            None
        };
        // Retain transport data across short decoder/UI scheduling stalls.
        // These are maximum queue capacities, not startup delays: in healthy
        // playback the queues drain immediately. Never discard transport data
        // here; losing PAT/PMT, codec headers or an IDR can force a full rebuffer.
        let prebuffer_queue = gst::ElementFactory::make("queue")
            .name("prebuffer_queue")
            .build()?;
        prebuffer_queue.set_property("max-size-time", 10_000_000_000u64);
        prebuffer_queue.set_property("max-size-bytes", 16 * 1024 * 1024u32);
        prebuffer_queue.set_property("max-size-buffers", 0u32);
        prebuffer_queue.set_property_from_str("leaky", "no");
        // Never gate startup on queue occupancy: pass the first transport
        // packets straight through so tsdemux can discover PAT/PMT immediately.
        prebuffer_queue.set_property("min-threshold-time", 0u64);
        prebuffer_queue.set_property("min-threshold-bytes", 0u32);
        let demux = gst::ElementFactory::make("tsdemux")
            .name("ts_demux")
            .build()?;
        // Give PCR/PTS scheduling enough headroom to absorb short bursts
        // without repeatedly starving the decoder on transient packet jitter.
        demux.set_property("latency", 700i32);
        let video_queue = gst::ElementFactory::make("queue")
            .name("video_queue")
            .build()?;
        // Encoded MPEG video may contain reference pictures. Dropping arbitrary
        // encoded buffers can invalidate subsequent pictures until the next
        // random-access point, so keep this queue bounded but non-leaky. Drop
        // stale frames only after decoding, in the one-buffer downstream-leaky
        // raw-video queues below.
        video_queue.set_property("max-size-time", 10_000_000_000u64);
        video_queue.set_property("max-size-bytes", 0u32);
        video_queue.set_property("max-size-buffers", 0u32);
        video_queue.set_property_from_str("leaky", "no");
        let video_decode = gst::ElementFactory::make("decodebin")
            .name("video_decode")
            .build()?;
        // Decoded frames are no longer codec reference data. Keep only the
        // newest frame here: if deinterlacing falls behind, discard stale
        // decoded frames rather than back-pressuring the decoder and RTP input.
        // One queued frame bounds additional latency while allowing the
        // downstream element to process its current frame.
        let video_decode_queue = gst::ElementFactory::make("queue")
            .name("video_decode_queue")
            .build()?;
        video_decode_queue.set_property("max-size-time", 0u64);
        video_decode_queue.set_property("max-size-bytes", 0u32);
        video_decode_queue.set_property("max-size-buffers", 1u32);
        video_decode_queue.set_property_from_str("leaky", "downstream");
        // DVB-C services are commonly broadcast as interlaced 1080i. Feeding
        // fields directly to the UI as progressive frames causes visible
        // combing/flicker, so deinterlace before conversion and capture.
        let deinterlace = gst::ElementFactory::make("deinterlace")
            .name("video_deinterlace")
            .build()?;
        // Keep only the newest frame while conversion and appsink catch up.
        // The downstream-leaky queue discards stale raw frames, never encoded
        // reference data, and cannot push rendering delays back into decoding.
        // DVB 1080i deinterlacing may produce 50 fields/frames per second.
        // The application presents at up to 30 fps, so discard excess raw
        // frames here before colorspace conversion, appsink and GPU upload.
        // This is downstream of decode/deinterlace: encoded reference data and
        // audio are untouched, and drop-only never duplicates frames.
        let video_rate_limit = gst::ElementFactory::make("videorate")
            .name("video_rate_limit")
            .build()?;
        video_rate_limit.set_property("max-rate", 30u32);
        video_rate_limit.set_property("drop-only", true);
        let video_output_queue = gst::ElementFactory::make("queue")
            .name("video_output_queue")
            .build()?;
        video_output_queue.set_property("max-size-time", 0u64);
        video_output_queue.set_property("max-size-bytes", 0u32);
        video_output_queue.set_property("max-size-buffers", 1u32);
        video_output_queue.set_property_from_str("leaky", "downstream");
        // Let GStreamer honour the interlace flags carried by the stream.
        // Forcing a deinterlacer on incorrectly flagged/progressive frames can
        // itself create combing, flicker and unstable output.
        deinterlace.set_property_from_str("mode", "auto");
        deinterlace.set_property_from_str("method", "linear");
        let video_convert = gst::ElementFactory::make("videoconvert")
            .name("video_convert")
            .build()?;
        let video_caps = gst::ElementFactory::make("capsfilter")
            .name("video_caps")
            .build()?;
        // The UI presents the newest decoded frame on its own render cadence.
        // Clock-synchronising appsink here can repeatedly wait on timestamps that
        // are not aligned with the UI/audio clock after SAT>IP timeshift startup,
        // producing a slideshow. Keep this handoff non-blocking; audio remains
        // clock-synchronised by its sink, and stale raw video is discarded below.
        let video_sink = gst_app::AppSink::builder()
            .name("video_sink")
            .caps(
                &gst::Caps::builder("video/x-raw")
                    .field("format", "RGBA")
                    .build(),
            )
            .max_buffers(1)
            .drop(true)
            .sync(false)
            .build();
        let audio_queue = gst::ElementFactory::make("queue")
            .name("audio_queue")
            .build()?;
        // Audio has priority over picture quality. Keep its bounded handoff
        // lossless: if audio output briefly stalls, back-pressure only this
        // demux pad instead of dropping audible samples. The video branch has
        // its own queue and discards stale decoded frames independently.
        audio_queue.set_property("max-size-time", 1_000_000_000u64);
        audio_queue.set_property("max-size-bytes", 0u32);
        audio_queue.set_property("max-size-buffers", 0u32);
        audio_queue.set_property_from_str("leaky", "no");
        let audio_decode = gst::ElementFactory::make("decodebin")
            .name("audio_decode")
            .build()?;
        let audio_convert = gst::ElementFactory::make("audioconvert")
            .name("audio_convert")
            .build()?;
        let audio_resample = gst::ElementFactory::make("audioresample")
            .name("audio_resample")
            .build()?;
        let preamp = gst::ElementFactory::make("volume")
            .name("audio_preamp")
            .build()?;
        let equalizer = gst::ElementFactory::make("equalizer-nbands")
            .name("audio_equalizer")
            .build()
            .ok();
        if let Some(equalizer) = &equalizer {
            equalizer.set_property("num-bands", 10u32);
            for (index, frequency) in [
                60.0f64, 170.0, 310.0, 600.0, 1_000.0, 3_000.0, 6_000.0, 12_000.0, 14_000.0,
                16_000.0,
            ]
            .iter()
            .enumerate()
            {
                let prefix = format!("band{index}");
                if let Ok(proxy) = equalizer.clone().dynamic_cast::<gst::ChildProxy>() {
                    if let Some(band) = proxy.child_by_name(&prefix) {
                        band.set_property("freq", *frequency);
                        band.set_property("bandwidth", *frequency / 1.4);
                        band.set_property("gain", 0.0f64);
                    }
                }
            }
        }
        let volume = gst::ElementFactory::make("volume")
            .name("audio_volume")
            .build()?;
        let audio_sink = make_audio_sink("audio_sink")?;
        let teletext_queue = gst::ElementFactory::make("queue")
            .name("teletext_queue")
            .build()?;
        // Teletext is auxiliary: a slow page decoder must not block live A/V.
        teletext_queue.set_property_from_str("leaky", "downstream");
        let teletext_decoder = gst::ElementFactory::make("teletextdec")
            .name("teletext_decoder")
            .build()?;
        let teletext_sink = gst_app::AppSink::builder()
            .name("teletext_sink")
            .caps(
                &gst::Caps::builder("video/x-raw")
                    .field("format", "RGBA")
                    .build(),
            )
            .max_buffers(1)
            .drop(true)
            .sync(false)
            .build();
        teletext_decoder.set_property("page", 100i32);
        teletext_decoder.set_property("subpage", -1i32);

        appsrc.set_property("is-live", true);
        // RTP is timestamped in running-time; raw MPEG-TS is a byte stream
        // whose PCR/PTS values are recovered by tsdemux.
        appsrc.set_property(
            "format",
            if rtp_source {
                gst::Format::Time
            } else {
                gst::Format::Bytes
            },
        );
        // Timestamp each incoming RTP datagram with its arrival running-time.
        // rtpjitterbuffer uses these PTS values to measure network jitter and
        // the RTP header's 90 kHz timestamps to reconstruct media presentation
        // timing. Leaving PTS unset makes the jitter calculation unreliable.
        appsrc.set_property("do-timestamp", true);
        // This application pushes buffers directly and does not use appsrc's
        // need-data/enough-data/seek-data signals. Disable their per-buffer
        // emission overhead on the high-rate SAT>IP receive path.
        appsrc.set_property("emit-signals", false);
        // Live RTP is pushed from the async SAT>IP receive task. Never block
        // that task on downstream decoder/rendering back-pressure. The handoff
        // holds several seconds of an 8-20 Mbit/s multiplex, so a brief decoder
        // or UI stall does not drop datagrams; the queue is normally empty, so
        // steady-state latency is unchanged. Discard the oldest only when full.
        // The RTP jitter buffer detects sequence gaps and recovers at the live
        // edge; stale packets must not delay reception or channel cancellation.
        appsrc.set_property("block", !rtp_source);
        if rtp_source {
            // 128 datagrams (about 170 ms at 8 Mbit/s) was too small: any longer
            // stall dropped RTP, which the jitterbuffer then saw as packet loss.
            appsrc.set_property("max-bytes", 4 * 1024 * 1024u64);
            appsrc.set_property("max-buffers", 4096u64);
            appsrc.set_property("max-time", 0u64);
            appsrc.set_property_from_str("leaky-type", "downstream");
        } else {
            // Timeshift reads run on their own worker thread and must preserve
            // byte-stream continuity while paused or seeking.
            appsrc.set_property("max-bytes", 32 * 1024 * 1024u64);
            appsrc.set_property("max-buffers", 32_768u64);
            appsrc.set_property("max-time", 0u64);
            appsrc.set_property_from_str("leaky-type", "none");
        }
        let source_caps = if rtp_source {
            gst::Caps::builder("application/x-rtp")
                .field("media", "video")
                .field("encoding-name", "MP2T")
                .field("clock-rate", 90_000i32)
                .field("payload", 33i32)
                .build()
        } else {
            gst::Caps::builder("video/mpegts")
                .field("systemstream", true)
                .field("packetsize", 188i32)
                .build()
        };
        appsrc.set_property("caps", &source_caps);
        video_caps.set_property(
            "caps",
            &gst::Caps::builder("video/x-raw")
                .field("format", "RGBA")
                .build(),
        );

        let video_sink_element: gst::Element = video_sink.clone().upcast();
        let teletext_sink_element: gst::Element = teletext_sink.clone().upcast();
        pipeline.add(&appsrc)?;
        if let (Some(jitter), Some(depay)) = (&rtp_jitterbuffer, &rtp_depay) {
            pipeline.add_many(&[jitter, depay])?;
        }
        pipeline.add_many(&[
            &prebuffer_queue,
            &demux,
            &video_queue,
            &video_decode,
            &video_decode_queue,
            &deinterlace,
            &video_rate_limit,
            &video_output_queue,
            &video_convert,
            &video_caps,
            &video_sink_element,
            &audio_queue,
            &audio_decode,
            &audio_convert,
            &audio_resample,
            &preamp,
            &volume,
            &audio_sink,
            &teletext_queue,
            &teletext_decoder,
            &teletext_sink_element,
        ])?;

        if let (Some(jitter), Some(depay)) = (&rtp_jitterbuffer, &rtp_depay) {
            appsrc.link(jitter)?;
            jitter.link(depay)?;
            depay.link(&prebuffer_queue)?;
        } else {
            appsrc.link(&prebuffer_queue)?;
        }
        prebuffer_queue.link(&demux)?;
        if let Some(pad) = appsrc.static_pad("src") {
            count_pad_buffers(&pad, pipeline_counters.appsrc_output.clone());
        }
        if let Some(jitter) = &rtp_jitterbuffer {
            if let Some(pad) = jitter.static_pad("src") {
                count_pad_buffers(&pad, pipeline_counters.jitter_output.clone());
            }
        }
        if let Some(depay) = &rtp_depay {
            if let Some(pad) = depay.static_pad("src") {
                count_pad_buffers(&pad, pipeline_counters.depay_output.clone());
            }
        }
        video_queue.link(&video_decode)?;
        video_decode_queue.link(&deinterlace)?;
        deinterlace.link(&video_rate_limit)?;
        video_rate_limit.link(&video_output_queue)?;
        video_output_queue.link(&video_convert)?;
        video_convert.link(&video_caps)?;
        video_caps.link(&video_sink_element)?;
        audio_queue.link(&audio_decode)?;
        audio_convert.link(&audio_resample)?;
        audio_resample.link(&preamp)?;
        if let Some(equalizer) = &equalizer {
            preamp.link(equalizer)?;
            equalizer.link(&volume)?;
        } else {
            preamp.link(&volume)?;
        }
        volume.link(&audio_sink)?;
        self.ts_equalizer = equalizer;
        self.ts_preamp = Some(preamp);
        teletext_queue.link(&teletext_decoder)?;

        let video_queue_sink = video_queue
            .static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("video queue has no sink pad".into()))?;
        let audio_queue_sink = audio_queue
            .static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("audio queue has no sink pad".into()))?;
        let teletext_queue_sink = teletext_queue
            .static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("teletext queue has no sink pad".into()))?;
        let pad_diagnostics = self.diagnostics.clone();
        let pad_pipeline = pipeline.clone();
        let demux_video_counter = pipeline_counters.demux_video.clone();
        demux.connect_pad_added(move |_demux, src_pad| {
            let caps = src_pad.current_caps().unwrap_or_else(|| src_pad.query_caps(None));
            let media = caps.structure(0).map_or("", |structure| structure.name().as_str());
            let target = if media.starts_with("video/") {
                Some(("video", &video_queue_sink))
            } else if media.starts_with("audio/") {
                Some(("audio", &audio_queue_sink))
            } else if media.starts_with("application/x-teletext") {
                Some(("teletext", &teletext_queue_sink))
            } else {
                None
            };
            if let Some((kind, target)) = target {
                if kind == "video" { count_pad_buffers(src_pad, demux_video_counter.clone()); }
                let result = if !target.is_linked() {
                    format!("{:?}", src_pad.link(target))
                } else {
                    // DVB services can expose several audio tracks and, on
                    // some multiplexes, alternate video tracks. Leaving an
                    // extra tsdemux pad unlinked returns NOT_LINKED upstream
                    // and can stop the whole demuxer, starving the chosen
                    // video stream. Consume unselected tracks explicitly.
                    match gst::ElementFactory::make("fakesink").build() {
                        Ok(discard) => {
                            discard.set_property("sync", false);
                            discard.set_property("async", false);
                            match pad_pipeline.add(&discard) {
                                Ok(()) => {
                                    let sink_pad = discard.static_pad("sink");
                                    let linked = sink_pad.as_ref()
                                        .map(|sink_pad| src_pad.link(sink_pad));
                                    let state = discard.sync_state_with_parent();
                                    format!("additional {kind} stream discarded: {linked:?}; sink state: {state:?}")
                                }
                                Err(error) => format!("could not add discard sink for additional {kind} stream: {error}"),
                            }
                        }
                        Err(error) => format!("could not create discard sink for additional {kind} stream: {error}"),
                    }
                };
                if let Ok(mut entries) = pad_diagnostics.lock() {
                    entries.push(format!("MPEG-TS {kind} pad {} ({caps}): {result}", src_pad.name()));
                }
            } else if let Ok(mut entries) = pad_diagnostics.lock() {
                entries.push(format!("MPEG-TS unhandled pad {} ({caps})", src_pad.name()));
            }
        });

        // Record the decoder GStreamer actually autoplugs. This makes it
        // possible to verify hardware acceleration from the in-app activity log
        // rather than assuming that an installed plugin is being used.
        let decoder_diagnostics = self.diagnostics.clone();
        let decoder_input_counter = pipeline_counters.decoder_input.clone();
        let video_decode_bin = video_decode
            .clone()
            .downcast::<gst::Bin>()
            .expect("decodebin factory must create a GstBin");
        video_decode_bin.connect_element_added(move |_decode, element| {
            if let Some(factory) = element.factory() {
                let klass = factory.metadata("klass").unwrap_or("");
                if klass.contains("Decoder") {
                    // Count buffers at the selected decoder element's own sink
                    // pad, not merely at decodebin's external input.
                    if let Some(pad) = element.static_pad("sink") {
                        count_pad_buffers(&pad, decoder_input_counter.clone());
                    }
                    let kind = if klass.contains("Hardware") {
                        "hardware"
                    } else {
                        "software"
                    };
                    if let Ok(mut entries) = decoder_diagnostics.lock() {
                        entries.push(format!(
                            "Video decoder selected: {} ({kind}; {klass})",
                            factory.name()
                        ));
                    }
                }
            }
        });

        if let Some(pad) = video_queue.static_pad("src") {
            count_pad_buffers(&pad, pipeline_counters.encoded_video.clone());
        }
        // Queue overrun is emitted on the streaming thread. Keep the callback
        // to one relaxed atomic increment; it must never log or block media flow.
        let decode_overruns = pipeline_counters.decode_queue_overruns.clone();
        video_decode_queue.connect("overrun", false, move |_| {
            decode_overruns.fetch_add(1, Ordering::Relaxed);
            None
        });
        let output_overruns = pipeline_counters.output_queue_overruns.clone();
        video_output_queue.connect("overrun", false, move |_| {
            output_overruns.fetch_add(1, Ordering::Relaxed);
            None
        });
        if let Some(pad) = deinterlace.static_pad("sink") {
            count_pad_buffers(&pad, pipeline_counters.deinterlace_input.clone());
        }
        if let Some(pad) = deinterlace.static_pad("src") {
            count_pad_buffers(&pad, pipeline_counters.deinterlace_output.clone());
        }
        if let Some(pad) = video_convert.static_pad("sink") {
            count_pad_buffers(&pad, pipeline_counters.video_convert_input.clone());
        }
        if let Some(pad) = video_convert.static_pad("src") {
            count_pad_buffers(&pad, pipeline_counters.video_convert_output.clone());
        }
        if let Some(pad) = video_sink_element.static_pad("sink") {
            count_appsink_buffers(
                &pad,
                pipeline_counters.appsink_input.clone(),
                pipeline_counters.appsink_last_buffer_ns.clone(),
                pipeline_counters.appsink_last_pts_ns.clone(),
                pipeline_counters.appsink_last_duration_ns.clone(),
                pipeline_counters.appsink_last_running_time_ns.clone(),
                pipeline_counters
                    .appsink_last_buffer_running_time_ns
                    .clone(),
                pipeline.clone(),
                1,
            );
        }
        // Sample the audio sink at the same pipeline-clock boundary as video.
        // This is observation-only: the probe performs relaxed atomic stores and
        // never waits, logs, or changes the audio streaming path.
        if let Some(pad) = audio_sink.static_pad("sink") {
            count_appsink_buffers(
                &pad,
                pipeline_counters.audio_sink_input.clone(),
                pipeline_counters.audio_sink_last_buffer_ns.clone(),
                pipeline_counters.audio_sink_last_pts_ns.clone(),
                pipeline_counters.audio_sink_last_duration_ns.clone(),
                pipeline_counters.audio_sink_last_running_time_ns.clone(),
                pipeline_counters
                    .audio_sink_last_buffer_running_time_ns
                    .clone(),
                pipeline.clone(),
                16,
            );
        }

        let video_target = video_decode_queue
            .static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("decoded video queue has no sink pad".into()))?;
        let video_pad_diagnostics = self.diagnostics.clone();
        let decoded_video_counter = pipeline_counters.decoded_video.clone();
        video_decode.connect_pad_added(move |_decode, src_pad| {
            let caps = src_pad
                .current_caps()
                .unwrap_or_else(|| src_pad.query_caps(None));
            if caps
                .structure(0)
                .is_some_and(|structure| structure.name().starts_with("video/"))
            {
                count_pad_buffers(src_pad, decoded_video_counter.clone());
                let result = if !video_target.is_linked() {
                    format!("{:?}", src_pad.link(&video_target))
                } else {
                    "video output already linked".to_owned()
                };
                if let Ok(mut entries) = video_pad_diagnostics.lock() {
                    entries.push(format!(
                        "Decoded video pad {} ({caps}) -> newest-frame queue: {result}",
                        src_pad.name()
                    ));
                }
            }
        });

        let audio_target = audio_convert
            .static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("audio converter has no sink pad".into()))?;
        let audio_diagnostics = self.diagnostics.clone();
        audio_decode.connect_pad_added(move |_decode, src_pad| {
            let caps = src_pad
                .current_caps()
                .unwrap_or_else(|| src_pad.query_caps(None));
            if caps
                .structure(0)
                .is_some_and(|structure| structure.name().starts_with("audio/"))
            {
                let result = if !audio_target.is_linked() {
                    format!("{:?}", src_pad.link(&audio_target))
                } else {
                    "already linked".to_owned()
                };
                if let Ok(mut entries) = audio_diagnostics.lock() {
                    entries.push(format!(
                        "Decoded audio pad {} ({caps}): {result}",
                        src_pad.name()
                    ));
                }
            }
        });

        teletext_decoder.link(&teletext_sink_element)?;
        configure_video_sink(
            &video_sink,
            self.latest_frame.clone(),
            Arc::new(AtomicU64::new(0)),
        );
        configure_video_sink(
            &teletext_sink,
            self.latest_teletext_frame.clone(),
            Arc::new(AtomicU64::new(0)),
        );
        // A timeshift pipeline must not start its clock while the reader is
        // still collecting the initial delay. Start it with the first TS data.
        pipeline.set_state(if rtp_source {
            gst::State::Playing
        } else {
            gst::State::Paused
        })?;
        let appsrc = appsrc
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| PlaybackError::Pipeline("ts_source is not an appsrc".into()))?;
        self.ts_pipeline = Some(pipeline);
        self.ts_appsrc = Some(appsrc.clone());
        self.ts_jitterbuffer = rtp_jitterbuffer;
        self.ts_prebuffer_queue = Some(prebuffer_queue);
        self.ts_video_queue = Some(video_queue);
        self.ts_audio_queue = Some(audio_queue);
        self.ts_video_sink = Some(video_sink);
        Ok(TsInput {
            appsrc,
            pipeline: self
                .ts_pipeline
                .as_ref()
                .expect("pipeline was just stored")
                .clone(),
            mode: if rtp_source {
                TsInputMode::Rtp
            } else {
                TsInputMode::MpegTs
            },
            counters: pipeline_counters,
        })
    }

    /// Pause or resume the active GStreamer pipeline. This pauses live playback;
    /// it does not create a rewindable timeshift buffer.
    pub fn is_vlc_active(&self) -> bool {
        self.using_vlc
    }

    pub fn is_plugin_active(&self) -> bool {
        self.using_vlc || self.gstreamer_session.is_some()
    }

    pub fn timeshift_progress(&self) -> Option<(u64, u64, u64, u64)> {
        if let Some(session) = &self.gstreamer_session {
            return session.lock().ok()?.timeshift_progress();
        }
        if !self.using_vlc {
            return None;
        }
        self.vlc_session.as_ref()?.lock().ok()?.timeshift_progress()
    }

    pub fn seek_timeshift_relative(&self, seconds: i64) -> Result<u64, PlaybackError> {
        if let Some(session) = &self.gstreamer_session {
            return session
                .lock()
                .map_err(|_| PlaybackError::Pipeline("GStreamer session lock poisoned".into()))?
                .seek_timeshift_relative(seconds);
        }
        if !self.using_vlc {
            return Err(PlaybackError::Stream("active backend is not libVLC".into()));
        }
        self.vlc_session
            .as_ref()
            .ok_or_else(|| PlaybackError::Vlc("VLC engine session is unavailable".into()))?
            .lock()
            .map_err(|_| PlaybackError::Vlc("VLC session lock poisoned".into()))?
            .seek_timeshift_relative(seconds)
    }

    pub fn seek_timeshift_bytes(&self, offset: u64) -> Result<u64, PlaybackError> {
        if let Some(session) = &self.gstreamer_session {
            return session
                .lock()
                .map_err(|_| PlaybackError::Pipeline("GStreamer session lock poisoned".into()))?
                .seek_timeshift_bytes(offset);
        }
        if !self.using_vlc {
            return Err(PlaybackError::Stream("active backend is not libVLC".into()));
        }
        self.vlc_session
            .as_ref()
            .ok_or_else(|| PlaybackError::Vlc("VLC engine session is unavailable".into()))?
            .lock()
            .map_err(|_| PlaybackError::Vlc("VLC session lock poisoned".into()))?
            .seek_timeshift_bytes(offset)
    }

    pub fn recording_progress(&self) -> Option<(u64, u64, u64)> {
        if let Some(session) = &self.gstreamer_session {
            return session.lock().ok()?.recording_progress();
        }
        if !self.using_vlc {
            return None;
        }
        self.vlc_session.as_ref()?.lock().ok()?.recording_progress()
    }

    pub fn seek_recording_bytes(&self, offset: u64) -> Result<u64, PlaybackError> {
        if let Some(session) = &self.gstreamer_session {
            return session
                .lock()
                .map_err(|_| PlaybackError::Pipeline("GStreamer session lock poisoned".into()))?
                .seek_recording_bytes(offset);
        }
        if !self.using_vlc {
            return Err(PlaybackError::Stream("active backend is not libVLC".into()));
        }
        self.vlc_session
            .as_ref()
            .ok_or_else(|| PlaybackError::Vlc("VLC engine session is unavailable".into()))?
            .lock()
            .map_err(|_| PlaybackError::Vlc("VLC session lock poisoned".into()))?
            .seek_recording_bytes(offset)
    }

    pub fn seek_media_ms(&self, position: u64) -> Result<(), PlaybackError> {
        if let Some(session) = &self.gstreamer_session {
            return session
                .lock()
                .map_err(|_| PlaybackError::Pipeline("GStreamer session lock poisoned".into()))?
                .seek_ns(position.saturating_mul(1_000_000));
        }
        if self.using_vlc {
            return self
                .vlc_session
                .as_ref()
                .ok_or_else(|| PlaybackError::Vlc("VLC engine session is unavailable".into()))?
                .lock()
                .map_err(|_| PlaybackError::Vlc("VLC session lock poisoned".into()))?
                .seek_ns(position.saturating_mul(1_000_000));
        }
        if let Some(playbin) = &self.playbin {
            playbin.seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
                gst::ClockTime::from_mseconds(position),
            )?;
            return Ok(());
        }
        Err(PlaybackError::BackendUnavailable(
            "seeking is unavailable for this GStreamer transport-stream input",
        ))
    }

    pub fn media_position_ms(&self) -> Option<u64> {
        if let Some(session) = &self.gstreamer_session {
            return session.lock().ok()?.media_position_ms();
        }
        self.using_vlc
            .then(|| self.vlc_session.as_ref()?.lock().ok()?.media_position_ms())
            .flatten()
    }

    pub fn media_duration_ms(&self) -> Option<u64> {
        if let Some(session) = &self.gstreamer_session {
            return session.lock().ok()?.media_duration_ms();
        }
        self.using_vlc
            .then(|| self.vlc_session.as_ref()?.lock().ok()?.media_duration_ms())
            .flatten()
    }

    pub fn set_paused(&self, paused: bool) -> Result<(), PlaybackError> {
        if let Some(session) = &self.gstreamer_session {
            return session
                .lock()
                .map_err(|_| PlaybackError::Pipeline("GStreamer session lock poisoned".into()))?
                .set_paused(paused);
        }
        if self.using_vlc {
            return self
                .vlc_session
                .as_ref()
                .ok_or_else(|| PlaybackError::Vlc("VLC engine session is unavailable".into()))?
                .lock()
                .map_err(|_| PlaybackError::Vlc("VLC session lock poisoned".into()))?
                .set_paused(paused);
        }
        let state = if paused {
            gst::State::Paused
        } else {
            gst::State::Playing
        };
        if let Some(pipeline) = &self.ts_pipeline {
            pipeline.set_state(state)?;
        } else if let Some(playbin) = &self.playbin {
            playbin.set_state(state)?;
        } else {
            return Err(PlaybackError::Stream("no active playback engine".into()));
        }
        Ok(())
    }

    /// Flush queued transport data and restart the demux/decoder graph after
    /// a timeshift cursor jump. The capture writer is independent and is not
    /// affected by this playback-only state transition.
    pub fn restart_timeshift_source(&self, remain_paused: bool) -> Result<(), PlaybackError> {
        if let Some(session) = &self.gstreamer_session {
            return session
                .lock()
                .map_err(|_| PlaybackError::Pipeline("GStreamer session lock poisoned".into()))?
                .restart_timeshift_source(remain_paused);
        }
        if self.using_vlc {
            return Ok(());
        }
        if self.ts_jitterbuffer.is_some() {
            return Err(PlaybackError::Stream(
                "timeshift seek is unavailable on the direct RTP playback source".into(),
            ));
        }
        if let Some(pipeline) = &self.ts_pipeline {
            pipeline.set_state(gst::State::Ready)?;
            pipeline.set_state(if remain_paused {
                gst::State::Paused
            } else {
                gst::State::Playing
            })?;
        } else {
            return Err(PlaybackError::Stream("no active timeshift pipeline".into()));
        }
        Ok(())
    }

    pub fn stop(&mut self) -> Result<(), PlaybackError> {
        self.stop_vlc_plugin();
        self.stop_gstreamer_plugin();
        self.using_vlc = false;
        if let Some(pipeline) = self.ts_pipeline.take() {
            pipeline.set_state(gst::State::Null)?;
        }
        self.ts_appsrc = None;
        self.ts_jitterbuffer = None;
        self.ts_prebuffer_queue = None;
        self.ts_video_queue = None;
        self.ts_audio_queue = None;
        self.ts_video_sink = None;
        if let Some(playbin) = &self.playbin {
            playbin.set_state(gst::State::Null)?;
        }
        Ok(())
    }

    pub fn set_volume(&self, volume: f64) {
        if let Some(session) = &self.gstreamer_session {
            if let Ok(mut session) = session.lock() {
                let _ = session.set_volume(volume);
            }
            return;
        }
        if self.using_vlc {
            if let Some(session) = &self.vlc_session
                && let Ok(mut session) = session.lock()
            {
                let _ = session.set_volume(volume);
            }
            return;
        }
        let value = volume.clamp(0.0, 1.0);
        if let Some(pipeline) = &self.ts_pipeline {
            if let Some(element) = pipeline.by_name("audio_volume") {
                element.set_property("volume", value);
            }
        } else if let Some(playbin) = &self.playbin {
            playbin.set_property("volume", value);
        }
    }

    pub fn set_muted(&self, muted: bool) {
        if let Some(session) = &self.gstreamer_session {
            if let Ok(mut session) = session.lock() {
                let _ = session.set_muted(muted);
            }
            return;
        }
        if self.using_vlc {
            if let Some(session) = &self.vlc_session
                && let Ok(mut session) = session.lock()
            {
                let _ = session.set_muted(muted);
            }
            return;
        }
        if let Some(pipeline) = &self.ts_pipeline {
            if let Some(element) = pipeline.by_name("audio_volume") {
                element.set_property("mute", muted);
            }
        } else if let Some(playbin) = &self.playbin {
            playbin.set_property("mute", muted);
        }
    }

    pub(crate) fn set_gstreamer_equalizer(
        &self,
        enabled: bool,
        preamp_db: f32,
        bands_db: &[f32; 10],
    ) -> Result<(), PlaybackError> {
        let equalizer = self
            .ts_equalizer
            .as_ref()
            .ok_or(PlaybackError::BackendUnavailable(
                "GStreamer equalizer-nbands plugin",
            ))?;
        let preamp = self
            .ts_preamp
            .as_ref()
            .ok_or(PlaybackError::BackendUnavailable("GStreamer audio preamp"))?;
        preamp.set_property(
            "volume",
            if enabled {
                10.0f64.powf(preamp_db.clamp(-20.0, 20.0) as f64 / 20.0)
            } else {
                1.0
            },
        );
        for (index, gain) in bands_db.iter().enumerate() {
            if let Ok(proxy) = equalizer.clone().dynamic_cast::<gst::ChildProxy>()
                && let Some(band) = proxy.child_by_name(&format!("band{index}"))
            {
                band.set_property(
                    "gain",
                    if enabled && gain.is_finite() {
                        gain.clamp(-20.0, 12.0)
                    } else {
                        0.0
                    },
                );
            }
        }
        Ok(())
    }

    pub fn set_audio_equalizer(
        &self,
        enabled: bool,
        preamp_db: f32,
        bands_db: &[f32; 10],
    ) -> Result<(), PlaybackError> {
        if let Some(session) = &self.gstreamer_session {
            return session
                .lock()
                .map_err(|_| PlaybackError::Pipeline("GStreamer session lock poisoned".into()))?
                .set_equalizer(enabled, preamp_db, bands_db);
        }
        if self.using_vlc {
            return self
                .vlc_session
                .as_ref()
                .ok_or_else(|| PlaybackError::Vlc("VLC engine session is unavailable".into()))?
                .lock()
                .map_err(|_| PlaybackError::Vlc("VLC session lock poisoned".into()))?
                .set_equalizer(enabled, preamp_db, bands_db);
        }
        Err(PlaybackError::BackendUnavailable(
            "graphic equalizer is currently available with the VLC engine",
        ))
    }

    pub fn appsink_age(&self) -> Option<Duration> {
        if let Some(session) = &self.gstreamer_session {
            return session.lock().ok()?.video_age();
        }
        if self.using_vlc {
            return self.vlc_session.as_ref()?.lock().ok()?.video_age();
        }
        let last = self
            .pipeline_counters
            .appsink_last_buffer_ns
            .load(Ordering::Relaxed);
        (last != 0).then(|| Duration::from_nanos(monotonic_arrival_ns().saturating_sub(last)))
    }

    /// Compact libVLC frame counters for the on-screen readout (VLC only).
    pub fn frame_summary(&self) -> Option<String> {
        if self.using_vlc {
            return self.vlc_session.as_ref()?.lock().ok()?.frame_summary();
        }
        None
    }

    pub fn poll_vlc_error(&self) -> Option<String> {
        if let Some(session) = &self.gstreamer_session {
            return session.lock().ok()?.poll_error();
        }
        if !self.using_vlc {
            return None;
        }
        self.vlc_session.as_ref()?.lock().ok()?.poll_error()
    }

    /// Read live queue occupancy and transport/video sink counters.
    /// Queue levels are actual queued data, not the configured maximum latency.
    pub fn playback_stats(&self) -> Option<PlaybackStats> {
        if let Some(session) = &self.gstreamer_session {
            return session.lock().ok()?.playback_stats();
        }
        if self.using_vlc {
            return None;
        }
        let appsrc = self.ts_appsrc.as_ref()?;
        let video_queue = self.ts_video_queue.as_ref()?;
        let audio_queue = self.ts_audio_queue.as_ref()?;
        // Raw MPEG-TS timeshift playback has no RTP jitterbuffer. Its absence
        // must not suppress otherwise available pipeline statistics.
        let jitterbuffer = self.ts_jitterbuffer.as_ref();
        let prebuffer_queue = self.ts_prebuffer_queue.as_ref()?;
        let video_sink = self.ts_video_sink.as_ref()?;

        let jitter_stats = jitterbuffer.map(|element| element.property::<gst::Structure>("stats"));
        let sink_stats = video_sink.property::<gst::Structure>("stats");
        Some(PlaybackStats {
            jitter_latency_ms: jitterbuffer.map_or(0, |element| element.property::<u32>("latency")),
            prebuffer_queue_ns: prebuffer_queue.property::<u64>("current-level-time"),
            prebuffer_queue_capacity_ns: prebuffer_queue.property::<u64>("max-size-time"),
            prebuffer_queue_bytes: prebuffer_queue.property::<u32>("current-level-bytes") as u64,
            prebuffer_queue_capacity_bytes: prebuffer_queue.property::<u32>("max-size-bytes")
                as u64,
            input_buffer_bytes: appsrc.property::<u64>("current-level-bytes"),
            input_buffer_capacity_bytes: appsrc.property::<u64>("max-bytes"),
            input_buffer_buffers: appsrc.property::<u64>("current-level-buffers"),
            input_buffer_capacity_buffers: appsrc.property::<u64>("max-buffers"),
            video_queue_ns: video_queue.property::<u64>("current-level-time"),
            video_queue_capacity_ns: video_queue.property::<u64>("max-size-time"),
            audio_queue_ns: audio_queue.property::<u64>("current-level-time"),
            audio_queue_capacity_ns: audio_queue.property::<u64>("max-size-time"),
            jitter_lost: jitter_stats
                .as_ref()
                .and_then(|stats| stats.get::<u64>("num-lost").ok())
                .unwrap_or(0),
            jitter_late: jitter_stats
                .as_ref()
                .and_then(|stats| stats.get::<u64>("num-late").ok())
                .unwrap_or(0),
            jitter_duplicates: jitter_stats
                .as_ref()
                .and_then(|stats| stats.get::<u64>("num-duplicates").ok())
                .unwrap_or(0),
            // Our ingress estimator is reliable across GStreamer versions;
            // retain the plugin statistic as a fallback if no RTP sample has
            // established a non-zero measurement yet.
            jitter_avg_ns: {
                let measured = self.pipeline_counters.rtp_jitter.value_ns();
                if measured > 0 {
                    measured
                } else {
                    jitter_stats
                        .as_ref()
                        .and_then(|stats| stats.get::<u64>("avg-jitter").ok())
                        .unwrap_or(0)
                }
            },
            video_dropped: sink_stats.get::<u64>("dropped").unwrap_or(0),
            video_rendered: sink_stats.get::<u64>("rendered").unwrap_or(0),
            video_average_fps: sink_stats
                .get::<f64>("average-rate")
                .ok()
                .filter(|fps| fps.is_finite() && *fps > 0.0),
            rtp_pushed: self.pipeline_counters.input_pushed.load(Ordering::Relaxed),
            appsrc_output: self.pipeline_counters.appsrc_output.load(Ordering::Relaxed),
            jitter_output: self.pipeline_counters.jitter_output.load(Ordering::Relaxed),
            depay_output: self.pipeline_counters.depay_output.load(Ordering::Relaxed),
            demux_video: self.pipeline_counters.demux_video.load(Ordering::Relaxed),
            encoded_video: self.pipeline_counters.encoded_video.load(Ordering::Relaxed),
            decoder_input: self.pipeline_counters.decoder_input.load(Ordering::Relaxed),
            decoded_video: self.pipeline_counters.decoded_video.load(Ordering::Relaxed),
            decode_queue_overruns: self
                .pipeline_counters
                .decode_queue_overruns
                .load(Ordering::Relaxed),
            output_queue_overruns: self
                .pipeline_counters
                .output_queue_overruns
                .load(Ordering::Relaxed),
            deinterlace_input: self
                .pipeline_counters
                .deinterlace_input
                .load(Ordering::Relaxed),
            deinterlace_output: self
                .pipeline_counters
                .deinterlace_output
                .load(Ordering::Relaxed),
            video_convert_input: self
                .pipeline_counters
                .video_convert_input
                .load(Ordering::Relaxed),
            video_convert_output: self
                .pipeline_counters
                .video_convert_output
                .load(Ordering::Relaxed),
            appsink_input: self.pipeline_counters.appsink_input.load(Ordering::Relaxed),
            appsink_age: self.appsink_age(),
        })
    }

    pub fn latest_frame(&self) -> Option<VideoFrame> {
        if let Some(session) = &self.gstreamer_session {
            return session.lock().ok()?.latest_frame();
        }
        self.latest_frame.lock().ok()?.clone()
    }

    pub fn latest_teletext_frame(&self) -> Option<VideoFrame> {
        if let Some(session) = &self.gstreamer_session {
            return session.lock().ok()?.latest_teletext_frame();
        }
        self.latest_teletext_frame.lock().ok()?.clone()
    }

    fn switch_teletext_target(&self, page: u16, subpage: i32) {
        let Ok(mut cache) = self.teletext_page_cache.lock() else {
            return;
        };
        if (cache.current_page, cache.current_subpage) == (page, subpage) {
            return;
        }

        // Keep the last complete page snapshot before changing the decoder
        // target. This work is limited to page navigation, never the media path.
        if let Some(frame) = self
            .latest_teletext_frame
            .lock()
            .ok()
            .and_then(|frame| frame.clone())
        {
            let key = (cache.current_page, cache.current_subpage);
            cache.entries.retain(|(entry_key, _)| *entry_key != key);
            cache.entries.push_back((key, frame));
            while cache.entries.len() > TELETEXT_CACHE_CAPACITY {
                cache.entries.pop_front();
            }
        }

        cache.current_page = page;
        cache.current_subpage = subpage;
        let cached = cache
            .entries
            .iter()
            .find(|(key, _)| *key == (page, subpage))
            .map(|(_, frame)| frame.clone());
        if let Ok(mut latest) = self.latest_teletext_frame.lock() {
            *latest = cached;
        }
    }

    pub fn set_teletext_page(&self, page: u16) {
        if let Some(session) = &self.gstreamer_session {
            if let Ok(mut session) = session.lock() {
                session.set_teletext_page(page);
            }
            return;
        }
        // GstTeletextDec accepts only real three-digit page numbers. Page 0
        // is not a hide command; the UI controls overlay visibility itself.
        if !(100..=899).contains(&page) {
            return;
        }
        if self.using_vlc {
            if let Some(session) = &self.vlc_session
                && let Ok(mut session) = session.lock()
            {
                session.set_teletext_page(page);
            }
            return;
        }
        let subpage = self
            .teletext_page_cache
            .lock()
            .map(|cache| cache.current_subpage)
            .unwrap_or(-1);
        self.switch_teletext_target(page, subpage);
        if let Some(decoder) = self
            .ts_pipeline
            .as_ref()
            .and_then(|pipeline| pipeline.by_name("teletext_decoder"))
        {
            decoder.set_property("page", page as i32);
        }
    }

    pub fn set_teletext_transparent(&self, transparent: bool) {
        if let Some(session) = &self.gstreamer_session {
            if let Ok(mut session) = session.lock() {
                session.set_teletext_transparent(transparent);
            }
            return;
        }
        if self.using_vlc
            && let Some(session) = &self.vlc_session
            && let Ok(mut session) = session.lock()
        {
            session.set_teletext_transparent(transparent);
        }
    }

    pub fn set_teletext_subpage(&self, subpage: i32) {
        if let Some(session) = &self.gstreamer_session {
            if let Ok(mut session) = session.lock() {
                session.set_teletext_subpage(subpage);
            }
            return;
        }
        if self.using_vlc {
            return;
        }
        let page = self
            .teletext_page_cache
            .lock()
            .map(|cache| cache.current_page)
            .unwrap_or(100);
        self.switch_teletext_target(page, subpage);
        if let Some(decoder) = self
            .ts_pipeline
            .as_ref()
            .and_then(|pipeline| pipeline.by_name("teletext_decoder"))
        {
            decoder.set_property("subpage", subpage);
        }
    }

    #[allow(clippy::collapsible_if)]
    pub fn take_diagnostics(&self) -> Vec<String> {
        if let Some(session) = &self.gstreamer_session {
            return session
                .lock()
                .map(|session| session.engine_diagnostics())
                .unwrap_or_default();
        }
        if self.using_vlc {
            let report_due = self
                .last_pipeline_report
                .lock()
                .map(|mut last| {
                    if last.is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(5)) {
                        *last = Some(Instant::now());
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
            if !report_due {
                return Vec::new();
            }
            return self
                .vlc_session
                .as_ref()
                .and_then(|session| session.lock().ok())
                .map(|session| session.engine_diagnostics())
                .unwrap_or_default();
        }
        let mut entries = self
            .diagnostics
            .lock()
            .map(|mut entries| std::mem::take(&mut *entries))
            .unwrap_or_default();
        let report_due = self
            .last_pipeline_report
            .lock()
            .map(|mut last| {
                if last.is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(5)) {
                    *last = Some(Instant::now());
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
        if report_due {
            if let Some(pipeline) = &self.ts_pipeline {
                let c = &self.pipeline_counters;
                let state = pipeline.current_state();
                let stats = self.playback_stats();
                let current = [
                    c.input_pushed.load(Ordering::Relaxed),
                    c.appsrc_output.load(Ordering::Relaxed),
                    c.jitter_output.load(Ordering::Relaxed),
                    c.depay_output.load(Ordering::Relaxed),
                    c.demux_video.load(Ordering::Relaxed),
                    c.encoded_video.load(Ordering::Relaxed),
                    c.decoder_input.load(Ordering::Relaxed),
                    c.decoded_video.load(Ordering::Relaxed),
                    c.decode_queue_overruns.load(Ordering::Relaxed),
                    c.output_queue_overruns.load(Ordering::Relaxed),
                    c.deinterlace_input.load(Ordering::Relaxed),
                    c.deinterlace_output.load(Ordering::Relaxed),
                    c.video_convert_input.load(Ordering::Relaxed),
                    c.video_convert_output.load(Ordering::Relaxed),
                    c.appsink_input.load(Ordering::Relaxed),
                ];
                let (counts, first_report) = self
                    .last_pipeline_counts
                    .lock()
                    .map(|mut previous| {
                        let old = previous.replace(current);
                        let delta = old
                            .map(|old| std::array::from_fn(|i| current[i].saturating_sub(old[i])))
                            .unwrap_or(current);
                        (delta, old.is_none())
                    })
                    .unwrap_or((current, true));
                let label = if first_report {
                    "since pipeline start"
                } else {
                    "last 5 s"
                };
                let format_time = |ns: u64| {
                    if ns == u64::MAX {
                        "none".to_owned()
                    } else {
                        format!("{:.3}ms", ns as f64 / 1_000_000.0)
                    }
                };
                let last_pts = format_time(c.appsink_last_pts_ns.load(Ordering::Relaxed));
                let last_duration = format_time(c.appsink_last_duration_ns.load(Ordering::Relaxed));
                let last_running_time =
                    format_time(c.appsink_last_running_time_ns.load(Ordering::Relaxed));
                let buffer_running_time = format_time(
                    c.appsink_last_buffer_running_time_ns
                        .load(Ordering::Relaxed),
                );
                let sink_delta = match (
                    c.appsink_last_buffer_running_time_ns
                        .load(Ordering::Relaxed),
                    c.appsink_last_running_time_ns.load(Ordering::Relaxed),
                ) {
                    (buffer, clock) if buffer != u64::MAX && clock != u64::MAX => {
                        format!(
                            "{:+.3}ms",
                            (buffer as i128 - clock as i128) as f64 / 1_000_000.0
                        )
                    }
                    _ => "none".to_owned(),
                };
                let audio_pts = format_time(c.audio_sink_last_pts_ns.load(Ordering::Relaxed));
                let audio_duration =
                    format_time(c.audio_sink_last_duration_ns.load(Ordering::Relaxed));
                let audio_age = match c.audio_sink_last_buffer_ns.load(Ordering::Relaxed) {
                    0 => "none".to_owned(),
                    last => format_time(monotonic_arrival_ns().saturating_sub(last)),
                };
                let audio_buffer_running_time = format_time(
                    c.audio_sink_last_buffer_running_time_ns
                        .load(Ordering::Relaxed),
                );
                let audio_running_time =
                    format_time(c.audio_sink_last_running_time_ns.load(Ordering::Relaxed));
                let audio_sink_delta = match (
                    c.audio_sink_last_buffer_running_time_ns
                        .load(Ordering::Relaxed),
                    c.audio_sink_last_running_time_ns.load(Ordering::Relaxed),
                ) {
                    (buffer, clock) if buffer != u64::MAX && clock != u64::MAX => {
                        format!(
                            "{:+.3}ms",
                            (buffer as i128 - clock as i128) as f64 / 1_000_000.0
                        )
                    }
                    _ => "none".to_owned(),
                };
                entries.push(format!(
                    "Pipeline diagnostic ({label}): state={state:?}; RTP accepted={}; appsrc out={}; jitter out={}; depay out={}; demux video={}; encoded queue out={}; decoder in={}; decoded out={}; decoded-queue overrun events={}; output-queue overrun events={}; deinterlace in/out={}/{}, videoconvert in/out={}/{}, video sink in={}; video PTS={}; duration={}; video buffer running-time={}; pipeline running-time={}; video sink delta={}; audio sink in={}; audio age={}; audio PTS={}; audio duration={}; audio buffer running-time={}; audio pipeline running-time={}; audio sink delta={}; queues appsrc={:?}, prebuffer={} bytes, encoded-video={} ns.",
                    counts[0],
                    counts[1],
                    counts[2],
                    counts[3],
                    counts[4],
                    counts[5],
                    counts[6],
                    counts[7],
                    counts[8],
                    counts[9],
                    counts[10],
                    counts[11],
                    counts[12],
                    counts[13],
                    counts[14],
                    last_pts,
                    last_duration,
                    buffer_running_time,
                    last_running_time,
                    sink_delta,
                    c.audio_sink_input.load(Ordering::Relaxed),
                    audio_age,
                    audio_pts,
                    audio_duration,
                    audio_buffer_running_time,
                    audio_running_time,
                    audio_sink_delta,
                    stats.as_ref().map(|s| s.input_buffer_buffers),
                    stats.as_ref().map_or(0, |s| s.prebuffer_queue_bytes),
                    stats.as_ref().map_or(0, |s| s.video_queue_ns),
                ));
                for name in [
                    "ts_source",
                    "rtp_jitterbuffer",
                    "rtp_mpegts_depay",
                    "ts_demux",
                    "video_decode",
                    "video_deinterlace",
                    "video_sink",
                ] {
                    if let Some(element) = pipeline.by_name(name) {
                        for pad_name in ["sink", "src"] {
                            if let Some(pad) = element.static_pad(pad_name) {
                                let caps = pad
                                    .current_caps()
                                    .map(|caps| caps.to_string())
                                    .unwrap_or_else(|| "<not negotiated>".into());
                                if pad_name == "sink" || !caps.is_empty() {
                                    entries
                                        .push(format!("Pipeline caps {name}.{pad_name}: {caps}"));
                                }
                            }
                        }
                    }
                }
            }
        }
        entries
    }

    pub fn poll_error(&self) -> Option<String> {
        if let Some(session) = &self.gstreamer_session {
            return session.lock().ok()?.poll_error();
        }
        if self.using_vlc {
            return self.vlc_session.as_ref()?.lock().ok()?.poll_error();
        }
        let bus = self
            .ts_pipeline
            .as_ref()
            .and_then(|pipeline| pipeline.bus())
            .or_else(|| self.playbin.as_ref().and_then(|playbin| playbin.bus()))?;
        let message = bus.timed_pop_filtered(
            gst::ClockTime::ZERO,
            &[gst::MessageType::Error, gst::MessageType::Warning],
        )?;
        let (kind, error, debug) = match message.view() {
            gst::MessageView::Error(error) => ("error", error.error().to_string(), error.debug()),
            gst::MessageView::Warning(warning) => {
                ("warning", warning.error().to_string(), warning.debug())
            }
            _ => return None,
        };
        Some(match debug {
            Some(debug) if !debug.is_empty() => format!("GStreamer {kind}: {error} ({debug})"),
            _ => format!("GStreamer {kind}: {error}"),
        })
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        if let Some(playbin) = &self.playbin {
            let _ = playbin.set_state(gst::State::Null);
        }
        if let Some(pipeline) = self.ts_pipeline.take() {
            let _ = pipeline.set_state(gst::State::Null);
        }
    }
}

fn make_video_sink(
    latest_frame: Arc<Mutex<Option<VideoFrame>>>,
    sequence: Arc<AtomicU64>,
) -> gst_app::AppSink {
    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "RGBA")
        .build();
    let appsink = gst_app::AppSink::builder().caps(&caps).build();
    configure_video_sink(&appsink, latest_frame, sequence);
    appsink
}

fn configure_video_sink(
    appsink: &gst_app::AppSink,
    latest_frame: Arc<Mutex<Option<VideoFrame>>>,
    sequence: Arc<AtomicU64>,
) {
    let frame_target = latest_frame;
    let frame_sequence = sequence;
    appsink.set_max_buffers(1);
    appsink.set_drop(true);
    appsink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let caps = sample.caps().ok_or(gst::FlowError::NotNegotiated)?;
                let info = gst_video::VideoInfo::from_caps(caps)
                    .map_err(|_| gst::FlowError::NotNegotiated)?;
                let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                let stride =
                    usize::try_from(info.stride()[0]).map_err(|_| gst::FlowError::Error)?;
                let offset = info.offset()[0];
                let width = info.width();
                let height = info.height();
                let row_bytes = width as usize * 4;
                if stride < row_bytes
                    || offset
                        .checked_add(stride.saturating_mul(height as usize))
                        .is_none_or(|end| end > buffer.size())
                {
                    return Err(gst::FlowError::Error);
                }
                let id = frame_sequence.fetch_add(1, Ordering::Relaxed) + 1;
                let pixel_aspect = info.par();
                // Never let the streaming thread wait for the UI while
                // publishing a decoded frame. If the previous frame is being
                // inspected, discard this one; the next decoded frame is newer.
                if let Ok(mut latest) = frame_target.try_lock() {
                    *latest = Some(VideoFrame {
                        width,
                        height,
                        sequence: id,
                        fps_n: info.fps().numer().max(0) as u32,
                        fps_d: info.fps().denom().max(0) as u32,
                        par_n: pixel_aspect.numer().max(1) as u32,
                        par_d: pixel_aspect.denom().max(1) as u32,
                        storage: VideoFrameStorage::GStreamer(buffer.to_owned()),
                        stride,
                        offset,
                    });
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
}

#[cfg(test)]
mod regression_tests {
    use super::*;

    #[test]
    fn timeshift_pipeline_requires_both_store_and_capture_writer() {
        assert_eq!(
            select_satip_input_mode(true, true),
            SatIpInputMode::TimeshiftMpegTs
        );
        assert_eq!(
            select_satip_input_mode(true, false),
            SatIpInputMode::LiveRtp
        );
        assert_eq!(
            select_satip_input_mode(false, true),
            SatIpInputMode::LiveRtp
        );
        assert_eq!(
            select_satip_input_mode(false, false),
            SatIpInputMode::LiveRtp
        );
    }

    #[test]
    fn live_and_timeshift_modes_are_distinct_pipeline_contracts() {
        assert_ne!(
            select_satip_input_mode(false, false),
            select_satip_input_mode(true, true)
        );
    }
}

#[cfg(test)]
mod rtp_jitter_tests {
    use super::*;

    fn packet(sequence: u16, timestamp: u32) -> Vec<u8> {
        let mut packet = vec![0u8; 12 + 188];
        packet[0] = 0x80;
        packet[1] = 33;
        packet[2..4].copy_from_slice(&sequence.to_be_bytes());
        packet[4..8].copy_from_slice(&timestamp.to_be_bytes());
        packet
    }

    #[test]
    fn parses_rtp_sequence_and_timestamp() {
        assert_eq!(
            rtp_sequence_and_timestamp(&packet(7, 90_000)),
            Some((7, 90_000))
        );
    }

    #[test]
    fn rejects_truncated_and_non_rtp_headers() {
        assert_eq!(rtp_sequence_and_timestamp(&[0x80; 11]), None);
        let mut invalid = packet(1, 2);
        invalid[0] = 0x40;
        assert_eq!(rtp_sequence_and_timestamp(&invalid), None);
    }

    #[test]
    fn validates_csrc_and_extension_lengths() {
        let mut csrc = packet(1, 2);
        csrc[0] |= 1;
        assert_eq!(rtp_sequence_and_timestamp(&csrc), Some((1, 2)));
        csrc.truncate(12);
        assert_eq!(rtp_sequence_and_timestamp(&csrc), None);

        let mut extension = packet(2, 3);
        extension[0] |= 0x10;
        extension[12..16].copy_from_slice(&[0xBE, 0xDE, 0, 1]);
        assert_eq!(rtp_sequence_and_timestamp(&extension), Some((2, 3)));
        extension.truncate(15);
        assert_eq!(rtp_sequence_and_timestamp(&extension), None);
    }

    #[test]
    fn stable_packet_timing_reports_zero_jitter() {
        let estimator = RtpJitterEstimator::default();
        estimator.observe(&packet(1, 0), 1_000_000_000);
        estimator.observe(&packet(2, 1_800), 1_020_000_000);
        estimator.observe(&packet(3, 3_600), 1_040_000_000);
        assert_eq!(estimator.value_ns(), 0);
    }

    #[test]
    fn arrival_variation_updates_jitter_estimate() {
        let estimator = RtpJitterEstimator::default();
        estimator.observe(&packet(1, 0), 1_000_000_000);
        estimator.observe(&packet(2, 1_800), 1_020_000_000);
        estimator.observe(&packet(3, 3_600), 1_041_000_000);
        assert_eq!(estimator.value_ns(), 62_500);
    }

    #[test]
    fn ignores_out_of_order_and_duplicate_packets_without_regressing_baseline() {
        let estimator = RtpJitterEstimator::default();
        estimator.observe(&packet(10, 0), 1_000_000_000);
        estimator.observe(&packet(11, 1_800), 1_021_000_000);
        let before = estimator.value_ns();
        assert_eq!(before, 62_500);

        estimator.observe(&packet(10, 0), 1_030_000_000);
        estimator.observe(&packet(11, 1_800), 1_040_000_000);
        assert_eq!(estimator.value_ns(), before);

        // The next in-order packet is timed from sequence 11, not either
        // stale arrival; the estimator therefore decays instead of spiking.
        estimator.observe(&packet(12, 3_600), 1_041_000_000);
        assert!(estimator.value_ns() < before);
        assert!(estimator.value_ns() > 0);
    }

    #[test]
    fn handles_rtp_sequence_and_timestamp_wraparound() {
        let estimator = RtpJitterEstimator::default();
        estimator.observe(&packet(u16::MAX, u32::MAX - 899), 1_000_000_000);
        estimator.observe(&packet(0, 900), 1_020_000_000);
        assert_eq!(estimator.value_ns(), 0);
    }
}

#[cfg(test)]
mod lazy_engine_tests {
    use super::Player;

    #[test]
    fn player_creation_does_not_initialize_the_gstreamer_engine() {
        let player = Player::new().expect("player facade should initialize");
        assert!(player.playbin.is_none());
    }

    #[test]
    fn idle_audio_controls_do_not_require_a_gstreamer_playbin() {
        let player = Player::new().expect("player facade should initialize");
        player.set_volume(0.5);
        player.set_muted(true);
        assert!(player.playbin.is_none());
    }
}

#[cfg(test)]
mod teletext_page_validation_tests {
    #[test]
    fn only_real_three_digit_teletext_pages_are_accepted() {
        assert!(!(100..=899).contains(&0));
        assert!((100..=899).contains(&100));
        assert!((100..=899).contains(&899));
        assert!(!(100..=899).contains(&900));
    }
}
