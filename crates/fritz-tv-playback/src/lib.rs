pub mod recording;
pub use recording::RecordingCursor;
pub mod timeshift;
pub use timeshift::{TimeshiftCursor, TimeshiftError, TimeshiftStore, TimeshiftWindow, TimeshiftWriter};

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::Instant;
use gstreamer as gst;
use gst::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use thiserror::Error;

#[derive(Debug, Clone)]
pub struct VideoFrame {
    /// Stable identity for this Player instance; separate GPU resources are kept per stream.
    pub stream_id: u64,
    pub width: u32,
    pub height: u32,
    pub sequence: u64,
    /// Negotiated decoded output frame rate (after deinterlacing).
    pub fps_n: u32,
    pub fps_d: u32,
    /// Pixel aspect ratio from negotiated video caps (display width / stored width).
    pub par_n: u32,
    pub par_d: u32,
    /// Packed RGBA pixels for the renderer.
    pub pixels: Arc<Vec<u8>>,
}

#[derive(Debug, Error)]
pub enum PlaybackError {
    #[error("GStreamer initialization failed: {0}")]
    Init(#[from] gst::glib::Error),
    #[error("GStreamer element creation failed: {0}")]
    Element(#[from] gst::glib::BoolError),
    #[error("GStreamer state change failed: {0}")]
    State(#[from] gst::StateChangeError),
    #[error("invalid stream URL: {0}")]
    InvalidUri(String),
    #[error("GStreamer transport-stream pipeline failed: {0}")]
    Pipeline(String),
    #[error("MPEG transport-stream input failed: {0}")]
    Stream(String),
}

/// Prefer PulseAudio compatibility: COSMIC desktops commonly route audio through
/// PipeWire's PulseAudio server. autoaudiosink can otherwise select a hardware
/// sink that bypasses the desktop's default output and remains silent.
fn make_audio_sink(name: &str) -> Result<gst::Element, PlaybackError> {
    // Prefer the native PipeWire backend on COSMIC desktops. Keep PulseAudio
    // compatibility and GStreamer's generic sink as fallbacks so systems
    // without the PipeWire GStreamer plugin continue to work.
    gst::ElementFactory::make("pipewiresink")
        .name(name)
        .build()
        .or_else(|_| gst::ElementFactory::make("pulsesink").name(name).build())
        .or_else(|_| gst::ElementFactory::make("autoaudiosink").name(name).build())
        .map_err(PlaybackError::from)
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
    pub video_queue_buffers: u64,
    pub video_queue_capacity_buffers: u64,
    pub video_queue_bytes: u64,
    pub video_queue_capacity_bytes: u64,
    pub source_queue_buffers: u64,
    pub source_queue_capacity_buffers: u64,
    pub source_queue_bytes: u64,
    pub source_queue_capacity_bytes: u64,
    pub source_queue_ns: u64,
    pub source_queue_capacity_ns: u64,
    pub demux_input_buffers: u64,
    pub video_queue_input_buffers: u64,
    pub video_queue_output_buffers: u64,
    pub h264_parser_input_buffers: u64,
    pub h264_parser_output_buffers: u64,
    pub video_decoder_input_buffers: u64,
    pub audio_queue_ns: u64,
    pub audio_queue_capacity_ns: u64,
    pub audio_queue_buffers: u64,
    pub audio_queue_capacity_buffers: u64,
    pub teletext_queue_buffers: u64,
    pub teletext_queue_capacity_buffers: u64,
    pub jitter_lost: u64,
    pub jitter_late: u64,
    pub jitter_duplicates: u64,
    pub jitter_avg_ns: u64,
    pub video_dropped: u64,
    /// Frames emitted by the decoder before deinterlacing.
    pub decoder_output_fps: Option<f64>,
    /// Frames emitted after deinterlacing and before color conversion.
    pub deinterlace_output_fps: Option<f64>,
    /// Number of decoded frames actually delivered to the application's frame sink.
    pub video_rendered: u64,
    pub video_width: u32,
    pub video_height: u32,
    /// Negotiated output frame rate from the decoded video caps.
    pub video_average_fps: Option<f64>,
    /// Smoothed observed rate of decoded frames delivered to the application.
    pub video_observed_fps: Option<f64>,
    /// Age of the most recently delivered decoded video frame.
    pub video_last_buffer_age_ms: Option<u64>,
    /// Cumulative audio buffers observed at the audio sink input.
    pub audio_decode_input_buffers: u64,
    pub audio_output_buffers: u64,
    pub audio_convert_output_buffers: u64,
    pub audio_buffers: u64,
    /// Smoothed observed audio buffer delivery rate at the audio sink input.
    pub audio_observed_buffers_per_sec: Option<f64>,
    /// Cumulative audio bytes observed at the audio sink input.
    pub audio_bytes: u64,
    /// Age of the most recent audio buffer entering the audio sink.
    pub audio_last_buffer_age_ms: Option<u64>,
    /// Audio buffers accepted by the clock-synchronized sink for rendering.
    pub audio_sink_rendered: Option<u64>,
    pub audio_sink_dropped: Option<u64>,
    /// Effective gain and mute state at the live audio volume element.
    pub audio_volume: Option<f64>,
    pub audio_muted: Option<bool>,
    pub audio_sink_sync: Option<bool>,
    pub audio_sink_caps: Option<String>,
    /// Peak absolute S16 sample value in the most recent sink buffer.
    pub audio_last_peak: u64,
    /// Number of non-zero S16 samples in the most recent sink buffer.
    pub audio_last_nonzero_samples: u64,
    pub audio_last_sample_count: u64,
    pub audio_last_pts_ns: Option<u64>,
    pub audio_last_duration_ns: Option<u64>,
    pub audio_sink_factory: Option<String>,
}

struct OutputRateState {
    last_sample_at: Instant,
    last_frame_count: u64,
    smoothed_rate: f64,
}

impl OutputRateState {
    fn update(&mut self, count: u64, now: Instant) -> Option<f64> {
        let elapsed = now.duration_since(self.last_sample_at).as_secs_f64();
        let delta = count.saturating_sub(self.last_frame_count);
        if elapsed >= 0.25 {
            let sample_rate = delta as f64 / elapsed;
            self.smoothed_rate = if self.smoothed_rate <= 0.0 {
                sample_rate
            } else {
                self.smoothed_rate * 0.7 + sample_rate * 0.3
            };
            self.last_sample_at = now;
            self.last_frame_count = count;
        }
        (self.smoothed_rate > 0.0).then_some(self.smoothed_rate)
    }
}

pub struct Player {
    stream_id: u64,
    deinterlace_mode: String,
    deinterlace_method: String,
    deinterlace_field_order: String,
    playbin: gst::Element,
    ts_pipeline: Option<gst::Pipeline>,
    ts_appsrc: Option<gst_app::AppSrc>,
    ts_jitterbuffer: Option<gst::Element>,
    ts_input_selector: Option<gst::Element>,
    ts_live_selector_pad: Option<gst::Pad>,
    ts_timeshift_selector_pad: Option<gst::Pad>,
    ts_prebuffer_queue: Option<gst::Element>,
    ts_video_queue: Option<gst::Element>,
    ts_audio_queue: Option<gst::Element>,
    ts_video_sink: Option<gst_app::AppSink>,
    latest_frame: Arc<Mutex<Option<VideoFrame>>>,
    latest_teletext_frame: Arc<Mutex<Option<VideoFrame>>>,
    video_frame_sequence: Arc<AtomicU64>,
    decoder_frame_count: Arc<AtomicU64>,
    deinterlace_frame_count: Arc<AtomicU64>,
    h264_parser_input_count: Arc<AtomicU64>,
    h264_parser_output_count: Arc<AtomicU64>,
    video_decoder_input_count: Arc<AtomicU64>,
    demux_input_count: Arc<AtomicU64>,
    video_queue_input_count: Arc<AtomicU64>,
    video_queue_output_count: Arc<AtomicU64>,
    decoder_rate_state: Mutex<OutputRateState>,
    deinterlace_rate_state: Mutex<OutputRateState>,
    video_last_sample_ns: Arc<AtomicU64>,
    audio_decode_input_count: Arc<AtomicU64>,
    audio_output_count: Arc<AtomicU64>,
    audio_convert_count: Arc<AtomicU64>,
    audio_buffer_count: Arc<AtomicU64>,
    audio_byte_count: Arc<AtomicU64>,
    audio_last_buffer_ns: Arc<AtomicU64>,
    audio_last_peak: Arc<AtomicU64>,
    audio_last_nonzero_samples: Arc<AtomicU64>,
    audio_last_sample_count: Arc<AtomicU64>,
    audio_last_pts_ns: Arc<AtomicU64>,
    audio_last_duration_ns: Arc<AtomicU64>,
    video_rate_state: Mutex<OutputRateState>,
    audio_rate_state: Mutex<OutputRateState>,
    diagnostics: Arc<Mutex<Vec<String>>>,
}

/// Cloneable input handle for feeding MPEG-TS packets from a SAT>IP RTP receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TsInputMode {
    Rtp,
    MpegTs,
}

#[derive(Clone)]
pub struct TsInput {
    appsrc: gst_app::AppSrc,
    timeshift_appsrc: Option<gst_app::AppSrc>,
    mode: TsInputMode,
}

impl TsInput {
    /// Current bytes waiting in the GStreamer appsrc queue.
    /// This reports the primary appsrc queue occupancy.
    pub fn queued_bytes(&self) -> u64 {
        self.appsrc.property::<u64>("current-level-bytes")
    }

    /// Push a complete SAT>IP RTP datagram into the RTP/jitterbuffer source.
    pub fn push_rtp(&self, rtp_packet: &[u8]) -> Result<(), PlaybackError> {
        if self.mode != TsInputMode::Rtp {
            return Err(PlaybackError::Stream("RTP input is not enabled for this pipeline".into()));
        }
        let buffer = gst::Buffer::from_mut_slice(rtp_packet.to_vec());
        self.appsrc.push_buffer(buffer)
            .map(|_| ())
            .map_err(|error| PlaybackError::Stream(error.to_string()))
    }

    /// Signal the end of a completed file-backed MPEG-TS stream.
    pub fn end_of_stream(&self) -> Result<(), PlaybackError> {
        if self.mode != TsInputMode::MpegTs {
            return Err(PlaybackError::Stream("EOS is only valid for MPEG-TS input".into()));
        }
        self.appsrc.end_of_stream()
            .map(|_| ())
            .map_err(|error| PlaybackError::Stream(error.to_string()))
    }

    /// Push whole MPEG-TS packets directly into the demuxer-facing source.
    /// This mode is intended for data read from the disk-backed timeshift ring.
    pub fn push_ts(&self, transport_bytes: &[u8]) -> Result<(), PlaybackError> {
        let appsrc = if self.mode == TsInputMode::MpegTs {
            &self.appsrc
        } else {
            self.timeshift_appsrc.as_ref().ok_or_else(|| PlaybackError::Stream("timeshift input is not enabled for this pipeline".into()))?
        };
        // This is an internal disk-reader path. Preserve packet batches as
        // supplied; validating every 188-byte sync byte here adds work without
        // improving live reception or the decoder's own error handling.
        if transport_bytes.is_empty() || transport_bytes.len() % 188 != 0 {
            return Err(PlaybackError::Stream("input is not a whole MPEG-TS packet batch".into()));
        }
        let buffer = gst::Buffer::from_mut_slice(transport_bytes.to_vec());
        appsrc.push_buffer(buffer)
            .map(|_| ())
            .map_err(|error| PlaybackError::Stream(error.to_string()))
    }
}

static NEXT_STREAM_ID: AtomicU64 = AtomicU64::new(1);

impl Player {
    pub fn new() -> Result<Self, PlaybackError> {
        gst::init()?;

        let stream_id = NEXT_STREAM_ID.fetch_add(1, Ordering::Relaxed);
        let latest_frame = Arc::new(Mutex::new(None));
        let latest_teletext_frame = Arc::new(Mutex::new(None));
        let video_frame_sequence = Arc::new(AtomicU64::new(0));
        let decoder_frame_count = Arc::new(AtomicU64::new(0));
        let deinterlace_frame_count = Arc::new(AtomicU64::new(0));
        let h264_parser_input_count = Arc::new(AtomicU64::new(0));
        let h264_parser_output_count = Arc::new(AtomicU64::new(0));
        let video_decoder_input_count = Arc::new(AtomicU64::new(0));
        let demux_input_count = Arc::new(AtomicU64::new(0));
        let video_queue_input_count = Arc::new(AtomicU64::new(0));
        let video_queue_output_count = Arc::new(AtomicU64::new(0));
        let video_last_sample_ns = Arc::new(AtomicU64::new(0));
        let audio_buffer_count = Arc::new(AtomicU64::new(0));
        let audio_byte_count = Arc::new(AtomicU64::new(0));
        let audio_decode_input_count = Arc::new(AtomicU64::new(0));
        let audio_output_count = Arc::new(AtomicU64::new(0));
        let audio_convert_count = Arc::new(AtomicU64::new(0));
        let audio_last_buffer_ns = Arc::new(AtomicU64::new(0));
        let audio_last_peak = Arc::new(AtomicU64::new(0));
        let audio_last_nonzero_samples = Arc::new(AtomicU64::new(0));
        let audio_last_sample_count = Arc::new(AtomicU64::new(0));
        let audio_last_pts_ns = Arc::new(AtomicU64::new(0));
        let audio_last_duration_ns = Arc::new(AtomicU64::new(0));
        let diagnostics = Arc::new(Mutex::new(Vec::new()));
        let appsink = make_video_sink(latest_frame.clone(), video_frame_sequence.clone(), video_last_sample_ns.clone(), stream_id);

        let playbin = gst::ElementFactory::make("playbin").build()?;
        let audio_sink = make_audio_sink("audio_output")?;
        playbin.set_property("video-sink", &appsink);
        playbin.set_property("audio-sink", &audio_sink);

        Ok(Self {
            stream_id,
            deinterlace_mode: "interlaced".into(),
            deinterlace_method: "yadif".into(),
            deinterlace_field_order: "auto".into(),
            playbin,
            ts_pipeline: None,
            ts_appsrc: None,
            ts_jitterbuffer: None,
            ts_input_selector: None,
            ts_live_selector_pad: None,
            ts_timeshift_selector_pad: None,
            ts_prebuffer_queue: None,
            ts_video_queue: None,
            ts_audio_queue: None,
            ts_video_sink: None,
            latest_frame,
            latest_teletext_frame,
            video_frame_sequence,
            decoder_frame_count,
            deinterlace_frame_count,
            h264_parser_input_count,
            h264_parser_output_count,
            video_decoder_input_count,
            demux_input_count,
            video_queue_input_count,
            video_queue_output_count,
            decoder_rate_state: Mutex::new(OutputRateState { last_sample_at: Instant::now(), last_frame_count: 0, smoothed_rate: 0.0 }),
            deinterlace_rate_state: Mutex::new(OutputRateState { last_sample_at: Instant::now(), last_frame_count: 0, smoothed_rate: 0.0 }),
            video_last_sample_ns,
            audio_decode_input_count,
            audio_output_count,
            audio_convert_count,
            audio_buffer_count,
            audio_byte_count,
            audio_last_buffer_ns,
            audio_last_peak,
            audio_last_nonzero_samples,
            audio_last_sample_count,
            audio_last_pts_ns,
            audio_last_duration_ns,
            video_rate_state: Mutex::new(OutputRateState {
                last_sample_at: Instant::now(),
                last_frame_count: 0,
                smoothed_rate: 0.0,
            }),
            audio_rate_state: Mutex::new(OutputRateState {
                last_sample_at: Instant::now(),
                last_frame_count: 0,
                smoothed_rate: 0.0,
            }),
            diagnostics,
        })
    }

    pub fn play_uri(&mut self, uri: &str) -> Result<(), PlaybackError> {
        url::Url::parse(uri).map_err(|error| PlaybackError::InvalidUri(error.to_string()))?;
        if let Some(pipeline) = self.ts_pipeline.take() { pipeline.set_state(gst::State::Null)?; }
        self.ts_appsrc = None;
        self.ts_jitterbuffer = None;
        self.ts_input_selector = None;
        self.ts_live_selector_pad = None;
        self.ts_timeshift_selector_pad = None;
        self.ts_prebuffer_queue = None;
        self.ts_video_queue = None;
        self.ts_audio_queue = None;
        self.ts_video_sink = None;
        self.playbin.set_state(gst::State::Null)?;
        if let Ok(mut frame) = self.latest_frame.lock() { *frame = None; }
        self.playbin.set_property("uri", uri);
        self.playbin.set_state(gst::State::Playing)?;
        Ok(())
    }

    /// Configure live DVB deinterlacing. Invalid values are ignored so a bad
    /// preference can never prevent the playback pipeline from starting.
    pub fn set_deinterlacing(&mut self, mode: &str, method: &str) {
        if ["auto", "interlaced", "disabled", "auto-strict"].contains(&mode) {
            self.deinterlace_mode = mode.to_owned();
        }
        if ["yadif", "tomsmocomp", "greedyh", "greedyl", "linear", "scalerbob"].contains(&method) {
            self.deinterlace_method = method.to_owned();
        }
    }

    /// Set field order to auto-detect, top-field-first, or bottom-field-first.
    pub fn set_deinterlace_field_order(&mut self, field_order: &str) {
        if ["auto", "tff", "bff"].contains(&field_order) {
            self.deinterlace_field_order = field_order.to_owned();
        }
    }

    pub fn start_mpeg_ts(&mut self, network_buffer_ms: u32) -> Result<TsInput, PlaybackError> {
        self.start_transport_stream(network_buffer_ms, true)
    }

    /// Build the decoder graph with an MPEG-TS appsrc for disk-backed
    /// recording/timeshift playback. The reader applies back-pressure here,
    /// never on the live SAT>IP receive path.
    pub fn start_timeshift_ts(&mut self) -> Result<TsInput, PlaybackError> {
        self.start_transport_stream(0, false)
    }

    fn start_transport_stream(
        &mut self,
        network_buffer_ms: u32,
        rtp_source: bool,
    ) -> Result<TsInput, PlaybackError> {
        // Recreate the MPEG-TS pipeline for each tuned service. A flush of
        // appsrc alone does not reliably reset tsdemux's program state and
        // dynamically linked audio/video pads when the SAT>IP service changes.
        // Rebuilding guarantees that the next channel starts with a fresh
        // demuxer and decoder graph.
        self.playbin.set_state(gst::State::Null)?;
        if let Some(pipeline) = self.ts_pipeline.take() { pipeline.set_state(gst::State::Null)?; }
        self.ts_appsrc = None;
        self.ts_jitterbuffer = None;
        self.ts_input_selector = None;
        self.ts_live_selector_pad = None;
        self.ts_timeshift_selector_pad = None;
        self.ts_prebuffer_queue = None;
        self.ts_video_queue = None;
        self.ts_audio_queue = None;
        self.ts_video_sink = None;
        if let Ok(mut frame) = self.latest_frame.lock() { *frame = None; }
        if let Ok(mut frame) = self.latest_teletext_frame.lock() { *frame = None; }
        self.video_frame_sequence.store(0, Ordering::Relaxed);
        self.h264_parser_input_count.store(0, Ordering::Relaxed);
        self.h264_parser_output_count.store(0, Ordering::Relaxed);
        self.video_decoder_input_count.store(0, Ordering::Relaxed);
        self.demux_input_count.store(0, Ordering::Relaxed);
        self.video_queue_input_count.store(0, Ordering::Relaxed);
        self.video_queue_output_count.store(0, Ordering::Relaxed);
        self.audio_decode_input_count.store(0, Ordering::Relaxed);
        self.audio_output_count.store(0, Ordering::Relaxed);
        self.audio_convert_count.store(0, Ordering::Relaxed);
        self.audio_buffer_count.store(0, Ordering::Relaxed);
        self.decoder_frame_count.store(0, Ordering::Relaxed);
        self.deinterlace_frame_count.store(0, Ordering::Relaxed);
        self.video_last_sample_ns.store(0, Ordering::Relaxed);
        self.audio_buffer_count.store(0, Ordering::Relaxed);
        self.audio_byte_count.store(0, Ordering::Relaxed);
        self.audio_last_buffer_ns.store(0, Ordering::Relaxed);
        self.audio_last_peak.store(0, Ordering::Relaxed);
        self.audio_last_nonzero_samples.store(0, Ordering::Relaxed);
        self.audio_last_sample_count.store(0, Ordering::Relaxed);
        self.audio_last_pts_ns.store(0, Ordering::Relaxed);
        self.audio_last_duration_ns.store(0, Ordering::Relaxed);
        if let Ok(mut rate) = self.video_rate_state.lock() {
            rate.last_sample_at = Instant::now();
            rate.last_frame_count = 0;
            rate.smoothed_rate = 0.0;
        }
        if let Ok(mut rate) = self.audio_rate_state.lock() {
            rate.last_sample_at = Instant::now();
            rate.last_frame_count = 0;
            rate.smoothed_rate = 0.0;
        }
        if let Ok(mut entries) = self.diagnostics.lock() { entries.clear(); }

        // Keep the live media graph deliberately small:
        //
        // RTP appsrc -> jitterbuffer -> depay -> selector -> TS demux
        //   video: queue -> codec decoder -> deinterlace -> convert -> appsink
        //   audio: queue -> decodebin -> convert/resample -> audio sink
        //
        // The selector exists only for disk-backed timeshift. EPG, recording
        // and UI work stay outside this pipeline.
        let pipeline = gst::Pipeline::new();
        let appsrc = gst::ElementFactory::make("appsrc").name("ts_source").build()?;
        appsrc.set_property("is-live", true);
        appsrc.set_property("format", if rtp_source { gst::Format::Time } else { gst::Format::Bytes });
        // Timestamp packet arrival at the live source. rtpjitterbuffer uses the
        // RTP header clock to reconstruct stream PTS; do not synthesize audio or
        // video timestamps here or apply per-stream timing offsets.
        appsrc.set_property("do-timestamp", rtp_source);
        appsrc.set_property("emit-signals", false);
        appsrc.set_property("block", !rtp_source);
        appsrc.set_property("max-bytes", 2 * 1024 * 1024u64);
        appsrc.set_property("max-buffers", 0u64);
        appsrc.set_property("max-time", 0u64);
        appsrc.set_property_from_str("leaky-type", if rtp_source { "downstream" } else { "none" });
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

        let jitter = if rtp_source {
            let element = gst::ElementFactory::make("rtpjitterbuffer")
                .name("rtp_jitterbuffer").build()?;
            // Start output after a short run of consecutive packets rather than
            // waiting for the full configured latency before the first picture.
            // The latency remains unchanged as the packet reordering allowance.
            element.set_property("latency", network_buffer_ms);
            element.set_property("faststart-min-packets", 3u32);
            Some(element)
        } else { None };
        let depay = if rtp_source {
            Some(gst::ElementFactory::make("rtpmp2tdepay")
                .name("rtp_mpegts_depay").build()?)
        } else { None };
        let timeshift_source = if rtp_source {
            let source = gst::ElementFactory::make("appsrc").name("timeshift_source").build()?;
            source.set_property("is-live", true);
            source.set_property("format", gst::Format::Bytes);
            source.set_property("do-timestamp", false);
            source.set_property("emit-signals", false);
            source.set_property("block", true);
            source.set_property("max-bytes", 1024 * 1024u64);
            source.set_property("caps", &gst::Caps::builder("video/mpegts")
                .field("systemstream", true).field("packetsize", 188i32).build());
            Some(source)
        } else { None };
        let selector = if rtp_source {
            let element = gst::ElementFactory::make("input-selector")
                .name("live_timeshift_selector").build()?;
            element.set_property("sync-streams", false);
            element.set_property("cache-buffers", false);
            Some(element)
        } else { None };

        let source_queue = gst::ElementFactory::make("queue").name("source_queue").build()?;
        let demux = gst::ElementFactory::make("tsdemux").name("ts_demux").build()?;
        let video_queue = gst::ElementFactory::make("queue").name("video_queue").build()?;
        video_queue.set_property("max-size-buffers", 4u32);
        video_queue.set_property("max-size-bytes", 0u32);
        video_queue.set_property("max-size-time", 0u64);
        let video_queue_sink = video_queue.static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("video queue has no sink pad".into()))?;
        let video_queue_src = video_queue.static_pad("src")
            .ok_or_else(|| PlaybackError::Pipeline("video queue has no source pad".into()))?;
        let decoder_diagnostics = self.diagnostics.clone();
        attach_first_buffer_diagnostic(&video_queue_sink, "Compressed video entering queue", decoder_diagnostics.clone());
        attach_first_buffer_diagnostic(&video_queue_src, "Compressed video leaving queue", decoder_diagnostics.clone());
        let deinterlace = gst::ElementFactory::make("deinterlace").name("video_deinterlace").build()?;
        // YADIF is the default high-detail method for live broadcast video.
        // The selected mode controls whether progressive or ambiguously flagged
        // services are also processed; field order remains broadcaster-configurable.
        deinterlace.set_property_from_str("mode", &self.deinterlace_mode);
        deinterlace.set_property_from_str("method", &self.deinterlace_method);
        deinterlace.set_property_from_str("tff", &self.deinterlace_field_order);
        let deinterlace_count = self.deinterlace_frame_count.clone();
        deinterlace.static_pad("src")
            .ok_or_else(|| PlaybackError::Pipeline("deinterlacer has no source pad".into()))?
            .add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
                deinterlace_count.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        let video_convert = gst::ElementFactory::make("videoconvert").name("video_convert").build()?;
        let video_sink = gst_app::AppSink::builder().name("video_sink")
            .caps(&gst::Caps::builder("video/x-raw").field("format", "RGBA").build())
            .max_buffers(1).drop(true).sync(true).build();

        let audio_queue = gst::ElementFactory::make("queue").name("audio_queue").build()?;
        let audio_decode = gst::ElementFactory::make("decodebin").name("audio_decode").build()?;
        // Keep decoded audio independent from sink-clock scheduling.
        // This small bounded queue is a scheduling cushion, not a long-term buffer.
        let audio_output_queue = gst::ElementFactory::make("queue").name("audio_output_queue").build()?;
        audio_output_queue.set_property("max-size-time", 100_000_000u64);
        audio_output_queue.set_property("max-size-bytes", 256 * 1024u32);
        audio_output_queue.set_property("max-size-buffers", 0u32);
        let audio_convert = gst::ElementFactory::make("audioconvert").name("audio_convert").build()?;
        // Format/rate adaptation only; preserve the timestamps carried by
        // MPEG-TS through decode and into the clock-synchronized audio sink.
        let audio_resample = gst::ElementFactory::make("audioresample").name("audio_resample").build()?;
        let volume = gst::ElementFactory::make("volume").name("audio_volume").build()?;
        let audio_sink = make_audio_sink("audio_sink")?;
        // Keep audio on the pipeline clock, just like the live video appsink.
        // No audio-specific delay or retimestamping is applied.
        audio_sink.set_property("sync", true);

        let teletext_queue = gst::ElementFactory::make("queue").name("teletext_queue").build()?;
        // Teletext is auxiliary metadata, not part of A/V continuity. Never
        // allow a stalled teletext decoder to back-pressure the live demuxer.
        // Keep only a small recent window and discard the oldest queued data.
        teletext_queue.set_property("max-size-buffers", 8u32);
        teletext_queue.set_property("max-size-bytes", 0u32);
        teletext_queue.set_property("max-size-time", 0u64);
        teletext_queue.set_property_from_str("leaky", "downstream");
        let teletext_decoder = gst::ElementFactory::make("teletextdec").name("teletext_decoder").build()?;
        // The decoder's raw-video format is not guaranteed to match the
        // application's RGBA frame representation. Convert only this
        // auxiliary path; never put conversion work on the live A/V branches.
        let teletext_convert = gst::ElementFactory::make("videoconvert").name("teletext_convert").build()?;
        let teletext_sink = gst_app::AppSink::builder().name("teletext_sink")
            .caps(&gst::Caps::builder("video/x-raw").field("format", "RGBA").build())
            .max_buffers(1).drop(true).sync(false).build();
        teletext_decoder.set_property("page", 100i32);
        teletext_decoder.set_property("subpage", -1i32);

        let video_sink_element: gst::Element = video_sink.clone().upcast();
        let teletext_sink_element: gst::Element = teletext_sink.clone().upcast();
        pipeline.add(&appsrc)?;
        if let (Some(jitter), Some(depay), Some(selector), Some(timeshift)) =
            (&jitter, &depay, &selector, &timeshift_source) {
            pipeline.add_many(&[jitter, depay, selector, timeshift])?;
        } else if let (Some(jitter), Some(depay)) = (&jitter, &depay) {
            pipeline.add_many(&[jitter, depay])?;
        }
        pipeline.add_many(&[
            &source_queue, &demux, &video_queue, &deinterlace,
            &video_convert, &video_sink_element, &audio_queue, &audio_decode,
            &audio_output_queue, &audio_convert, &audio_resample, &volume, &audio_sink,
            &teletext_queue, &teletext_decoder, &teletext_convert, &teletext_sink_element,
        ])?;

        let mut live_selector_pad = None;
        let mut timeshift_selector_pad = None;
        if let (Some(jitter), Some(depay), Some(selector), Some(timeshift)) =
            (&jitter, &depay, &selector, &timeshift_source) {
            appsrc.link(jitter)?;
            jitter.link(depay)?;
            let live_pad = selector.request_pad_simple("sink_%u")
                .ok_or_else(|| PlaybackError::Pipeline("input-selector could not allocate live input".into()))?;
            let disk_pad = selector.request_pad_simple("sink_%u")
                .ok_or_else(|| PlaybackError::Pipeline("input-selector could not allocate timeshift input".into()))?;
            live_pad.set_property("always-ok", true);
            disk_pad.set_property("always-ok", true);
            depay.static_pad("src")
                .ok_or_else(|| PlaybackError::Pipeline("RTP depayloader has no source pad".into()))?
                .link(&live_pad)
                .map_err(|error| PlaybackError::Pipeline(format!("could not link live input: {error:?}")))?;
            timeshift.static_pad("src")
                .ok_or_else(|| PlaybackError::Pipeline("timeshift appsrc has no source pad".into()))?
                .link(&disk_pad)
                .map_err(|error| PlaybackError::Pipeline(format!("could not link timeshift input: {error:?}")))?;
            selector.set_property("active-pad", &live_pad);
            selector.link(&source_queue)?;
            live_selector_pad = Some(live_pad);
            timeshift_selector_pad = Some(disk_pad);
        } else if let (Some(jitter), Some(depay)) = (&jitter, &depay) {
            appsrc.link(jitter)?;
            jitter.link(depay)?;
            depay.link(&source_queue)?;
        } else {
            appsrc.link(&source_queue)?;
        }
        source_queue.link(&demux)?;
        let demux_sink = demux.static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("tsdemux has no sink pad".into()))?;
        attach_buffer_counter(&demux_sink, self.demux_input_count.clone());
        attach_buffer_counter(&video_queue_sink, self.video_queue_input_count.clone());
        attach_buffer_counter(&video_queue_src, self.video_queue_output_count.clone());
        deinterlace.link(&video_convert)?;
        video_convert.link(&video_sink_element)?;
        audio_queue.link(&audio_decode)?;
        audio_output_queue.link(&audio_convert)?;
        audio_convert.link(&audio_resample)?;
        audio_resample.link(&volume)?;
        volume.link(&audio_sink)?;
        teletext_queue.link(&teletext_decoder)?;
        teletext_decoder.link(&teletext_convert)?;
        teletext_convert.link(&teletext_sink_element)?;

        let video_target = video_queue.static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("video queue has no sink pad".into()))?;
        let audio_target = audio_queue.static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("audio queue has no sink pad".into()))?;
        let teletext_target = teletext_queue.static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("teletext queue has no sink pad".into()))?;
        // These one-shot probes show whether the DVB Teletext PID reaches the
        // queue, whether teletextdec emits a page, and whether RGBA reaches
        // the UI appsink. They run only for the first buffer at each stage.
        attach_first_buffer_diagnostic(
            &teletext_target,
            "Teletext demux input",
            self.diagnostics.clone(),
        );
        if let Some(pad) = teletext_decoder.static_pad("src") {
            attach_first_buffer_diagnostic(
                &pad,
                "Teletext decoder output",
                self.diagnostics.clone(),
            );
        }
        if let Some(pad) = teletext_sink.static_pad("sink") {
            attach_first_buffer_diagnostic(
                &pad,
                "Teletext RGBA appsink input",
                self.diagnostics.clone(),
            );
        }
        let pad_pipeline = pipeline.clone();
        let video_queue_for_decoder = video_queue.clone();
        let deinterlace_for_decoder = deinterlace.clone();
        let decoder_count = self.decoder_frame_count.clone();
        let parser_input_count = self.h264_parser_input_count.clone();
        let parser_output_count = self.h264_parser_output_count.clone();
        let decoder_input_count = self.video_decoder_input_count.clone();
        let pad_log = self.diagnostics.clone();
        demux.connect_pad_added(move |_demux, src_pad| {
            let caps = src_pad.current_caps().unwrap_or_else(|| src_pad.query_caps(None));
            let media = caps.structure(0).map_or("", |structure| structure.name().as_str());
            let target = if media.starts_with("video/") {
                Some(("video", &video_target))
            } else if media.starts_with("audio/") {
                Some(("audio", &audio_target))
            } else if media.starts_with("application/x-teletext") {
                Some(("teletext", &teletext_target))
            } else { None };
            if let Some((kind, target)) = target {
                let result = if !target.is_linked() && kind == "video" {
                    let structure = caps.structure(0);
                    // Prefer VA-API for H.264 when the plugin is installed.
                    // Keep the software decoder as a construction-time fallback;
                    // MPEG-2 remains software-decoded when vampeg2dec is unavailable.
                    let decoder_factory = if media == "video/x-h264" {
                        Some(if gst::ElementFactory::find("vah264dec").is_some() {
                            "vah264dec"
                        } else {
                            "avdec_h264"
                        })
                    } else if media == "video/mpeg"
                        && structure.and_then(|s| s.get::<i32>("mpegversion").ok()) == Some(2)
                    {
                        Some("avdec_mpeg2video")
                    } else {
                        None
                    };
                    match decoder_factory {
                        Some(factory) => {
                            let setup = (|| -> Result<(), String> {
                                let decoder = gst::ElementFactory::make(factory)
                                    .name("video_decoder").build()
                                    .map_err(|error| error.to_string())?;
                                pad_pipeline.add(&decoder).map_err(|error| error.to_string())?;

                                // tsdemux exposes H.264 as a byte-stream elementary
                                // stream. Parse it before either decoder so access-unit
                                // boundaries and codec configuration are explicit.
                                // MPEG-2 can be fed directly to its decoder.
                                let parser = if media == "video/x-h264" {
                                    let parser = gst::ElementFactory::make("h264parse")
                                        .name("video_parser").build()
                                        .map_err(|error| format!("could not create h264parse: {error}"))?;
                                    pad_pipeline.add(&parser).map_err(|error| error.to_string())?;
                                    let parser_sink = parser.static_pad("sink")
                                        .ok_or_else(|| "H.264 parser has no sink pad".to_string())?;
                                    let parser_src = parser.static_pad("src")
                                        .ok_or_else(|| "H.264 parser has no source pad".to_string())?;
                                    attach_first_buffer_diagnostic(
                                        &parser_sink, "Compressed H.264 entering parser", pad_log.clone()
                                    );
                                    attach_first_buffer_diagnostic(
                                        &parser_src, "Parsed H.264 leaving parser", pad_log.clone()
                                    );
                                    attach_buffer_counter(&parser_sink, parser_input_count.clone());
                                    attach_buffer_counter(&parser_src, parser_output_count.clone());
                                    Some(parser)
                                } else {
                                    None
                                };

                                if let Some(parser) = &parser {
                                    video_queue_for_decoder.link(parser)
                                        .map_err(|error| format!("queue-to-H.264-parser link failed: {error:?}"))?;
                                    parser.link(&decoder)
                                        .map_err(|error| format!("H.264-parser-to-decoder link failed: {error:?}"))?;
                                } else {
                                    video_queue_for_decoder.link(&decoder)
                                        .map_err(|error| format!("queue-to-decoder link failed: {error:?}"))?;
                                }
                                decoder.link(&deinterlace_for_decoder)
                                    .map_err(|error| format!("decoder-to-deinterlacer link failed: {error:?}"))?;
                                let decoder_sink = decoder.static_pad("sink")
                                    .ok_or_else(|| "decoder has no sink pad".to_string())?;
                                let decoder_src = decoder.static_pad("src")
                                    .ok_or_else(|| "decoder has no source pad".to_string())?;
                                attach_first_buffer_diagnostic(
                                    &decoder_sink, "Compressed video entering decoder", pad_log.clone()
                                );
                                attach_buffer_counter(&decoder_sink, decoder_input_count.clone());
                                attach_first_buffer_diagnostic(
                                    &decoder_src, "Decoded video leaving decoder", pad_log.clone()
                                );
                                let count = decoder_count.clone();
                                decoder_src.add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
                                    count.fetch_add(1, Ordering::Relaxed);
                                    gst::PadProbeReturn::Ok
                                });
                                decoder.sync_state_with_parent().map_err(|error| error.to_string())?;
                                if let Some(parser) = &parser {
                                    parser.sync_state_with_parent().map_err(|error| error.to_string())?;
                                }
                                src_pad.link(target)
                                    .map_err(|error| format!("demux-to-video-queue link failed: {error:?}"))?;
                                Ok(())
                            })();
                            match setup {
                                Ok(()) => format!("direct {factory} decoder started and linked"),
                                Err(error) => format!("could not start {factory}: {error}"),
                            }
                        }
                        None => format!("unsupported video caps; no decoder selected ({caps})"),
                    }
                } else if !target.is_linked() {
                    format!("{:?}", src_pad.link(target))
                } else {
                    match gst::ElementFactory::make("fakesink").build() {
                        Ok(discard) => {
                            discard.set_property("sync", false);
                            discard.set_property("async", false);
                            let added = pad_pipeline.add(&discard);
                            let linked = if added.is_ok() {
                                discard.static_pad("sink").map(|sink| src_pad.link(&sink))
                            } else { None };
                            let state = discard.sync_state_with_parent();
                            format!("extra {kind} track discarded: {linked:?}; {state:?}")
                        }
                        Err(error) => format!("could not discard extra {kind} track: {error}"),
                    }
                };
                if let Ok(mut entries) = pad_log.lock() {
                    entries.push(format!("MPEG-TS {kind} pad {} ({caps}): {result}", src_pad.name()));
                }
            }
        });
        let audio_pad = audio_output_queue.static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("audio output queue has no sink pad".into()))?;
        let audio_decode_log = self.diagnostics.clone();
        audio_decode.connect_pad_added(move |_decode, src_pad| {
            let caps = src_pad.current_caps().unwrap_or_else(|| src_pad.query_caps(None));
            let media = caps.structure(0).map_or("", |s| s.name().as_str());
            if media.starts_with("audio/x-raw") {
                let result = if !audio_pad.is_linked() {
                    format!("{:?}", src_pad.link(&audio_pad))
                } else {
                    "audio output queue already linked".to_string()
                };
                if let Ok(mut entries) = audio_decode_log.lock() {
                    entries.push(format!("Audio decoder output pad {} ({caps}): {result}", src_pad.name()));
                }
            } else if let Ok(mut entries) = audio_decode_log.lock() {
                entries.push(format!("Audio decoder non-raw pad {} ({caps}) ignored", src_pad.name()));
            }
        });
        let audio_decode_sink = audio_decode.static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("audio decoder has no sink pad".into()))?;
        let audio_decode_input_count = self.audio_decode_input_count.clone();
        attach_buffer_counter(&audio_decode_sink, audio_decode_input_count);
        let audio_output_src = audio_output_queue.static_pad("src")
            .ok_or_else(|| PlaybackError::Pipeline("audio output queue has no source pad".into()))?;
        let audio_output_count = self.audio_output_count.clone();
        attach_buffer_counter(&audio_output_src, audio_output_count);
        let audio_convert_src = audio_convert.static_pad("src")
            .ok_or_else(|| PlaybackError::Pipeline("audio converter has no source pad".into()))?;
        let audio_convert_count = self.audio_convert_count.clone();
        attach_buffer_counter(&audio_convert_src, audio_convert_count);

        let audio_sink_pad = audio_sink.static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("audio sink has no input pad".into()))?;
        let audio_count = self.audio_buffer_count.clone();
        let audio_bytes = self.audio_byte_count.clone();
        let audio_last = self.audio_last_buffer_ns.clone();
        let audio_peak = self.audio_last_peak.clone();
        let audio_nonzero = self.audio_last_nonzero_samples.clone();
        let audio_samples = self.audio_last_sample_count.clone();
        let audio_pts = self.audio_last_pts_ns.clone();
        let audio_duration = self.audio_last_duration_ns.clone();
        audio_sink_pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
            if let Some(buffer) = info.buffer() {
                audio_count.fetch_add(1, Ordering::Relaxed);
                audio_bytes.fetch_add(buffer.size() as u64, Ordering::Relaxed);
                audio_last.store(monotonic_ns(), Ordering::Relaxed);
                audio_pts.store(buffer.pts().map(|time| time.nseconds()).unwrap_or(0), Ordering::Relaxed);
                audio_duration.store(buffer.duration().map(|time| time.nseconds()).unwrap_or(0), Ordering::Relaxed);
                if let Ok(mapped) = buffer.map_readable() {
                    let mut peak = 0u64;
                    let mut nonzero = 0u64;
                    let mut samples = 0u64;
                    for chunk in mapped.as_slice().chunks_exact(2) {
                        let sample = i16::from_le_bytes([chunk[0], chunk[1]]);
                        let magnitude = sample.unsigned_abs() as u64;
                        peak = peak.max(magnitude);
                        nonzero += u64::from(magnitude != 0);
                        samples += 1;
                    }
                    audio_peak.store(peak, Ordering::Relaxed);
                    audio_nonzero.store(nonzero, Ordering::Relaxed);
                    audio_samples.store(samples, Ordering::Relaxed);
                }
            }
            gst::PadProbeReturn::Ok
        });
        configure_video_sink(&video_sink, self.latest_frame.clone(), self.video_frame_sequence.clone(), self.video_last_sample_ns.clone(), self.stream_id);
        configure_video_sink(&teletext_sink, self.latest_teletext_frame.clone(), Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)), self.stream_id);

        pipeline.set_state(gst::State::Playing)?;
        let appsrc = appsrc.downcast::<gst_app::AppSrc>()
            .map_err(|_| PlaybackError::Pipeline("ts_source is not an appsrc".into()))?;
        self.ts_pipeline = Some(pipeline);
        self.ts_appsrc = Some(appsrc.clone());
        self.ts_jitterbuffer = jitter;
        self.ts_input_selector = selector;
        self.ts_live_selector_pad = live_selector_pad;
        self.ts_timeshift_selector_pad = timeshift_selector_pad;
        self.ts_prebuffer_queue = Some(source_queue);
        self.ts_video_queue = Some(video_queue);
        self.ts_audio_queue = Some(audio_queue);
        self.ts_video_sink = Some(video_sink);
        let timeshift_appsrc = timeshift_source
            .map(|source| source.downcast::<gst_app::AppSrc>()
                .map_err(|_| PlaybackError::Pipeline("timeshift_source is not an appsrc".into())))
            .transpose()?;
        Ok(TsInput {
            appsrc,
            timeshift_appsrc,
            mode: if rtp_source { TsInputMode::Rtp } else { TsInputMode::MpegTs },
        })
    }

    /// Select the direct network source or the independent disk-backed
    /// timeshift source. The transport receiver remains active in both modes.
    pub fn set_timeshift_source(&self, enabled: bool) -> Result<(), PlaybackError> {
        let selector = self.ts_input_selector.as_ref()
            .ok_or_else(|| PlaybackError::Stream("timeshift source is unavailable on this pipeline".into()))?;
        let selected = if enabled {
            self.ts_timeshift_selector_pad.as_ref()
        } else {
            self.ts_live_selector_pad.as_ref()
        }.ok_or_else(|| PlaybackError::Pipeline("input-selector source pad is missing".into()))?;
        selector.set_property("active-pad", selected);
        // Do not cycle the pipeline through READY here: the UDP receiver must
        // continue publishing RTP throughout a timeshift source transition.
        Ok(())
    }

    /// Pause or resume the active GStreamer pipeline. This pauses live playback;
    /// it does not create a rewindable timeshift buffer.
    pub fn set_paused(&self, paused: bool) -> Result<(), PlaybackError> {
        let state = if paused { gst::State::Paused } else { gst::State::Playing };
        if let Some(pipeline) = &self.ts_pipeline {
            pipeline.set_state(state)?;
        } else {
            self.playbin.set_state(state)?;
        }
        Ok(())
    }

    /// Flush queued transport data and restart the demux/decoder graph after
    /// a timeshift cursor jump. The capture writer is independent and is not
    /// affected by this playback-only state transition.
    pub fn restart_timeshift_source(&self, remain_paused: bool) -> Result<(), PlaybackError> {
        if self.ts_jitterbuffer.is_some() {
            return Err(PlaybackError::Stream(
                "timeshift seek is unavailable on the direct RTP playback source".into(),
            ));
        }
        if let Some(pipeline) = &self.ts_pipeline {
            pipeline.set_state(gst::State::Ready)?;
            pipeline.set_state(if remain_paused { gst::State::Paused } else { gst::State::Playing })?;
        } else {
            return Err(PlaybackError::Stream("no active timeshift pipeline".into()));
        }
        Ok(())
    }

    pub fn stop(&mut self) -> Result<(), PlaybackError> {
        if let Some(pipeline) = self.ts_pipeline.take() { pipeline.set_state(gst::State::Null)?; }
        self.ts_appsrc = None;
        self.ts_jitterbuffer = None;
        self.ts_input_selector = None;
        self.ts_prebuffer_queue = None;
        self.ts_video_queue = None;
        self.ts_audio_queue = None;
        self.ts_video_sink = None;
        self.playbin.set_state(gst::State::Null)?;
        Ok(())
    }

    pub fn set_volume(&self, volume: f64) {
        let value = volume.clamp(0.0, 1.0);
        if let Some(pipeline) = &self.ts_pipeline {
            if let Some(element) = pipeline.by_name("audio_volume") { element.set_property("volume", value); }
        } else {
            self.playbin.set_property("volume", value);
        }
    }

    pub fn set_muted(&self, muted: bool) {
        if let Some(pipeline) = &self.ts_pipeline {
            if let Some(element) = pipeline.by_name("audio_volume") { element.set_property("mute", muted); }
        } else {
            self.playbin.set_property("mute", muted);
        }
    }

    /// Read live queue occupancy and transport/video sink counters.
    /// Queue levels are actual queued data, not the configured maximum latency.
    pub fn playback_stats(&self) -> Option<PlaybackStats> {
        let appsrc = self.ts_appsrc.as_ref()?;
        let video_queue = self.ts_video_queue.as_ref()?;
        let audio_queue = self.ts_audio_queue.as_ref()?;
        let prebuffer_queue = self.ts_prebuffer_queue.as_ref()?;
        let video_sink = self.ts_video_sink.as_ref()?;

        // Direct disk-timeshift input intentionally has no RTP jitterbuffer.
        // Its absence must not suppress the queue and decoded-frame metrics.
        let jitter_stats = self.ts_jitterbuffer.as_ref()
            .map(|jitterbuffer| jitterbuffer.property::<gst::Structure>("stats"));
        let jitter_latency_ms = self.ts_jitterbuffer.as_ref()
            .map(|jitterbuffer| jitterbuffer.property::<u32>("latency"))
            .unwrap_or(0);
        let sink_stats = video_sink.property::<gst::Structure>("stats");
        // Appsink's optional "rendered" counter is not consistently populated
        // across GStreamer releases. The sequence is incremented by our own
        // new-sample callback for every decoded frame delivered to the app.
        let frame = self.latest_frame.lock().ok().and_then(|slot| slot.clone());
        let video_rendered = self.video_frame_sequence.load(Ordering::Relaxed);
        let now = Instant::now();
        let video_observed_fps = self.video_rate_state.lock().ok()
            .and_then(|mut state| state.update(video_rendered, now));
        let decoder_output_fps = self.decoder_rate_state.lock().ok()
            .and_then(|mut state| state.update(self.decoder_frame_count.load(Ordering::Relaxed), now));
        let deinterlace_output_fps = self.deinterlace_rate_state.lock().ok()
            .and_then(|mut state| state.update(self.deinterlace_frame_count.load(Ordering::Relaxed), now));
        let audio_buffers = self.audio_buffer_count.load(Ordering::Relaxed);
        let audio_observed_buffers_per_sec = self.audio_rate_state.lock().ok()
            .and_then(|mut state| state.update(audio_buffers, Instant::now()));
        let video_width = frame.as_ref().map(|frame| frame.width).unwrap_or(0);
        let video_height = frame.as_ref().map(|frame| frame.height).unwrap_or(0);
        let video_average_fps = frame.as_ref().and_then(|frame| {
            (frame.fps_n > 0 && frame.fps_d > 0)
                .then_some(frame.fps_n as f64 / frame.fps_d as f64)
        });
        let now_ns = monotonic_ns();
        let video_last_ns = self.video_last_sample_ns.load(Ordering::Relaxed);
        let audio_last_ns = self.audio_last_buffer_ns.load(Ordering::Relaxed);
        let age_ms = |last_ns: u64| (last_ns > 0).then(|| now_ns.saturating_sub(last_ns) / 1_000_000);
        let audio_sink = self.ts_pipeline.as_ref().and_then(|pipeline| pipeline.by_name("audio_sink"));
        let audio_volume = self.ts_pipeline.as_ref().and_then(|pipeline| pipeline.by_name("audio_volume"));
        let audio_sink_stats = audio_sink.as_ref().map(|sink| sink.property::<gst::Structure>("stats"));
        let audio_sink_pad = audio_sink.as_ref().and_then(|sink| sink.static_pad("sink"));
        let audio_sink_caps = audio_sink_pad.as_ref().and_then(|pad| pad.current_caps()).map(|caps| caps.to_string());
        Some(PlaybackStats {
            jitter_latency_ms,
            prebuffer_queue_ns: prebuffer_queue.property::<u64>("current-level-time"),
            prebuffer_queue_capacity_ns: prebuffer_queue.property::<u64>("max-size-time"),
            prebuffer_queue_bytes: prebuffer_queue.property::<u32>("current-level-bytes") as u64,
            prebuffer_queue_capacity_bytes: prebuffer_queue.property::<u32>("max-size-bytes") as u64,
            input_buffer_bytes: appsrc.property::<u64>("current-level-bytes"),
            input_buffer_capacity_bytes: appsrc.property::<u64>("max-bytes"),
            input_buffer_buffers: appsrc.property::<u64>("current-level-buffers"),
            input_buffer_capacity_buffers: appsrc.property::<u64>("max-buffers"),
            video_queue_ns: video_queue.property::<u64>("current-level-time"),
            video_queue_capacity_ns: video_queue.property::<u64>("max-size-time"),
            video_queue_buffers: video_queue.property::<u32>("current-level-buffers") as u64,
            video_queue_capacity_buffers: video_queue.property::<u32>("max-size-buffers") as u64,
            video_queue_bytes: video_queue.property::<u32>("current-level-bytes") as u64,
            video_queue_capacity_bytes: video_queue.property::<u32>("max-size-bytes") as u64,
            source_queue_buffers: prebuffer_queue.property::<u32>("current-level-buffers") as u64,
            source_queue_capacity_buffers: prebuffer_queue.property::<u32>("max-size-buffers") as u64,
            source_queue_bytes: prebuffer_queue.property::<u32>("current-level-bytes") as u64,
            source_queue_capacity_bytes: prebuffer_queue.property::<u32>("max-size-bytes") as u64,
            source_queue_ns: prebuffer_queue.property::<u64>("current-level-time"),
            source_queue_capacity_ns: prebuffer_queue.property::<u64>("max-size-time"),
            demux_input_buffers: self.demux_input_count.load(Ordering::Relaxed),
            video_queue_input_buffers: self.video_queue_input_count.load(Ordering::Relaxed),
            video_queue_output_buffers: self.video_queue_output_count.load(Ordering::Relaxed),
            h264_parser_input_buffers: self.h264_parser_input_count.load(Ordering::Relaxed),
            h264_parser_output_buffers: self.h264_parser_output_count.load(Ordering::Relaxed),
            video_decoder_input_buffers: self.video_decoder_input_count.load(Ordering::Relaxed),
            audio_queue_ns: audio_queue.property::<u64>("current-level-time"),
            audio_queue_capacity_ns: audio_queue.property::<u64>("max-size-time"),
            audio_queue_buffers: audio_queue.property::<u32>("current-level-buffers") as u64,
            audio_queue_capacity_buffers: audio_queue.property::<u32>("max-size-buffers") as u64,
            audio_decode_input_buffers: self.audio_decode_input_count.load(Ordering::Relaxed),
            audio_output_buffers: self.audio_output_count.load(Ordering::Relaxed),
            audio_convert_output_buffers: self.audio_convert_count.load(Ordering::Relaxed),
            teletext_queue_buffers: self.ts_pipeline.as_ref()
                .and_then(|pipeline| pipeline.by_name("teletext_queue"))
                .map(|queue| queue.property::<u32>("current-level-buffers") as u64)
                .unwrap_or(0),
            teletext_queue_capacity_buffers: self.ts_pipeline.as_ref()
                .and_then(|pipeline| pipeline.by_name("teletext_queue"))
                .map(|queue| queue.property::<u32>("max-size-buffers") as u64)
                .unwrap_or(0),
            jitter_lost: jitter_stats.as_ref().and_then(|stats| stats.get::<u64>("num-lost").ok()).unwrap_or(0),
            jitter_late: jitter_stats.as_ref().and_then(|stats| stats.get::<u64>("num-late").ok()).unwrap_or(0),
            jitter_duplicates: jitter_stats.as_ref().and_then(|stats| stats.get::<u64>("num-duplicates").ok()).unwrap_or(0),
            jitter_avg_ns: jitter_stats.as_ref().and_then(|stats| stats.get::<u64>("avg-jitter").ok()).unwrap_or(0),
            video_dropped: sink_stats.get::<u64>("dropped").unwrap_or(0),
            decoder_output_fps,
            deinterlace_output_fps,
            video_rendered,
            video_width,
            video_height,
            video_average_fps,
            video_observed_fps,
            video_last_buffer_age_ms: age_ms(video_last_ns),
            audio_buffers,
            audio_observed_buffers_per_sec,
            audio_bytes: self.audio_byte_count.load(Ordering::Relaxed),
            audio_last_buffer_age_ms: age_ms(audio_last_ns),
            audio_sink_rendered: audio_sink_stats.as_ref().and_then(|stats| stats.get::<u64>("rendered").ok()),
            audio_sink_dropped: audio_sink_stats.as_ref().and_then(|stats| stats.get::<u64>("dropped").ok()),
            audio_volume: audio_volume.as_ref().map(|volume| volume.property::<f64>("volume")),
            audio_muted: audio_volume.as_ref().map(|volume| volume.property::<bool>("mute")),
            audio_sink_sync: audio_sink.as_ref().map(|sink| sink.property::<bool>("sync")),
            audio_sink_caps,
            audio_last_peak: self.audio_last_peak.load(Ordering::Relaxed),
            audio_last_nonzero_samples: self.audio_last_nonzero_samples.load(Ordering::Relaxed),
            audio_last_sample_count: self.audio_last_sample_count.load(Ordering::Relaxed),
            audio_last_pts_ns: { let value = self.audio_last_pts_ns.load(Ordering::Relaxed); (value > 0).then_some(value) },
            audio_last_duration_ns: { let value = self.audio_last_duration_ns.load(Ordering::Relaxed); (value > 0).then_some(value) },
            audio_sink_factory: audio_sink.as_ref().and_then(|sink| sink.factory()).map(|factory| factory.name().to_string()),
        })
    }

    pub fn latest_frame(&self) -> Option<VideoFrame> {
        self.latest_frame.lock().ok()?.clone()
    }

    pub fn latest_teletext_frame(&self) -> Option<VideoFrame> {
        self.latest_teletext_frame.lock().ok()?.clone()
    }

    pub fn set_teletext_page(&self, page: u16) {
        if let Some(decoder) = self.ts_pipeline.as_ref().and_then(|pipeline| pipeline.by_name("teletext_decoder")) {
            decoder.set_property("page", page as i32);
        }
    }

    pub fn set_teletext_subpage(&self, subpage: i32) {
        if let Some(decoder) = self.ts_pipeline.as_ref().and_then(|pipeline| pipeline.by_name("teletext_decoder")) {
            decoder.set_property("subpage", subpage);
        }
    }

    pub fn take_diagnostics(&self) -> Vec<String> {
        self.diagnostics.lock().map(|mut entries| std::mem::take(&mut *entries)).unwrap_or_default()
    }

    /// Return fatal pipeline errors to the app. Warnings are retained as
    /// diagnostics instead of being surfaced as playback failures: MPEG-TS
    /// continuity and decoder warnings can be recoverable during tune/startup.
    pub fn poll_error(&self) -> Option<String> {
        let bus = self.ts_pipeline.as_ref().and_then(|pipeline| pipeline.bus()).or_else(|| self.playbin.bus())?;
        while let Some(message) = bus.timed_pop_filtered(
            gst::ClockTime::ZERO,
            &[gst::MessageType::Warning, gst::MessageType::Element],
        ) {
            let source = message.src().map(|src| src.path_string()).unwrap_or_else(|| "unknown element".into());
            let text = match message.view() {
                gst::MessageView::Warning(warning) => Some(match warning.debug() {
                    Some(debug) if !debug.is_empty() => format!("GStreamer warning from {source}: {} ({debug})", warning.error()),
                    _ => format!("GStreamer warning from {source}: {}", warning.error()),
                }),
                gst::MessageView::Element(_) => message.structure().map(|structure| {
                    format!("GStreamer element message from {source}: {structure}")
                }),
                _ => None,
            };
            if let Some(text) = text {
                if let Ok(mut entries) = self.diagnostics.lock() {
                    entries.push(text);
                }
            }
        }
        let message = bus.timed_pop_filtered(gst::ClockTime::ZERO, &[gst::MessageType::Error])?;
        let gst::MessageView::Error(error) = message.view() else { return None; };
        let source = message.src().map(|src| src.path_string()).unwrap_or_else(|| "unknown element".into());
        Some(match error.debug() {
            Some(debug) if !debug.is_empty() => format!("GStreamer error from {source}: {} ({debug})", error.error()),
            _ => format!("GStreamer error from {source}: {}", error.error()),
        })
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.playbin.set_state(gst::State::Null);
        if let Some(pipeline) = self.ts_pipeline.take() { let _ = pipeline.set_state(gst::State::Null); }
    }
}


fn attach_first_buffer_diagnostic(pad: &gst::Pad, label: &'static str, diagnostics: Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        if !seen.swap(true, Ordering::Relaxed) {
            let caps = pad.current_caps().map(|caps| caps.to_string()).unwrap_or_else(|| "not negotiated".into());
            let details = info.buffer().map(|buffer| format!(
                "size={} PTS={:?} DTS={:?}",
                buffer.size(), buffer.pts(), buffer.dts()
            )).unwrap_or_else(|| "buffer unavailable".into());
            if let Ok(mut entries) = diagnostics.lock() {
                entries.push(format!("{label}: caps={caps}; {details}"));
            }
        }
        gst::PadProbeReturn::Ok
    });
}

fn attach_buffer_counter(pad: &gst::Pad, counter: Arc<AtomicU64>) {
    pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
        counter.fetch_add(1, Ordering::Relaxed);
        gst::PadProbeReturn::Ok
    });
}

fn monotonic_ns() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos().min(u64::MAX as u128) as u64
}

fn make_video_sink(
    latest_frame: Arc<Mutex<Option<VideoFrame>>>,
    sequence: Arc<AtomicU64>,
    last_sample_ns: Arc<AtomicU64>,
    stream_id: u64,
) -> gst_app::AppSink {
    let caps = gst::Caps::builder("video/x-raw").field("format", "RGBA").build();
    let appsink = gst_app::AppSink::builder()
        .caps(&caps).max_buffers(1).drop(true).sync(true).build();
    configure_video_sink(&appsink, latest_frame, sequence, last_sample_ns, stream_id);
    appsink
}

fn configure_video_sink(
    appsink: &gst_app::AppSink,
    latest_frame: Arc<Mutex<Option<VideoFrame>>>,
    sequence: Arc<AtomicU64>,
    last_sample_ns: Arc<AtomicU64>,
    stream_id: u64,
) {
    let frame_target = latest_frame;
    let frame_sequence = sequence;
    let last_frame_ns = last_sample_ns;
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
                let width = info.width();
                let height = info.height();
                let mapped = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                let source = mapped.as_slice();
                let row_bytes = width as usize * 4;
                let stride = usize::try_from(info.stride()[0]).map_err(|_| gst::FlowError::Error)?;
                let offset = info.offset()[0];
                if stride < row_bytes { return Err(gst::FlowError::Error); }
                let mut pixels = Vec::with_capacity(row_bytes * height as usize);
                for row in 0..height as usize {
                    let start = offset + row * stride;
                    let end = start + row_bytes;
                    if end > source.len() { return Err(gst::FlowError::Error); }
                    pixels.extend_from_slice(&source[start..end]);
                }
                let id = frame_sequence.fetch_add(1, Ordering::Relaxed) + 1;
                last_frame_ns.store(monotonic_ns(), Ordering::Relaxed);
                let pixel_aspect = info.par();
                if let Ok(mut latest) = frame_target.lock() {
                    *latest = Some(VideoFrame {
                        stream_id,
                        width, height, sequence: id,
                        fps_n: info.fps().numer().max(0) as u32, fps_d: info.fps().denom().max(0) as u32,
                        par_n: pixel_aspect.numer().max(1) as u32,
                        par_d: pixel_aspect.denom().max(1) as u32,
                        pixels: Arc::new(pixels),
                    });
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
}
