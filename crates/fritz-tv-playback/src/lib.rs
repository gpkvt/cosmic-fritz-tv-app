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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoPixelFormat { Rgba, Nv12 }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoColorMatrix { Bt601, Bt709, Bt2020 }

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
    pub pixel_format: VideoPixelFormat,
    pub color_matrix: VideoColorMatrix,
    pub full_range: bool,
    /// Packed RGBA or packed NV12 (Y plane followed by interleaved UV plane).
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

/// Prefer installed hardware video decoders for formats they advertise.
/// Give known GPU decoder factories a rank above software decoders so decodebin
/// tries them first. Decodebin still falls back to software when the hardware
/// element cannot negotiate the stream's codec profile or memory format.
fn prefer_hardware_video_decoders(diagnostics: &Arc<Mutex<Vec<String>>>) {
    let hardware = [
        "vah264dec", "vah265dec", "vampeg2dec", "vampeg4dec", "vavp9dec", "vaav1dec",
        "vaapih264dec", "vaapih265dec", "vaapimpeg2dec", "vaapimpeg4dec",
        "nvh264dec", "nvh265dec", "nvav1dec",
        "v4l2h264dec", "v4l2h265dec",
        "qsvh264dec", "qsvh265dec", "qsvav1dec",
        "amfh264dec", "amfh265dec",
    ];
    let mut available = Vec::new();
    for name in hardware {
        if let Some(factory) = gst::ElementFactory::find(name) {
            // Rank above the standard PRIMARY software decoder rank. GStreamer
            // still checks caps/negotiation and can select a software fallback.
            factory.set_rank(gst::Rank::PRIMARY + 100);
            available.push(name);
        }
    }
    if let Ok(mut entries) = diagnostics.lock() {
        if available.is_empty() {
            entries.push("No supported hardware video decoder factories found; GStreamer will use software decoding.".into());
        } else {
            entries.push(format!(
                "Hardware video decoding preferred (priority rank PRIMARY+100): {}. Software fallback remains enabled.",
                available.join(", ")
            ));
        }
    }
}

/// Prefer PulseAudio compatibility: COSMIC desktops commonly route audio through
/// PipeWire's PulseAudio server. autoaudiosink can otherwise select a hardware
/// sink that bypasses the desktop's default output and remains silent.
fn make_audio_sink(name: &str) -> Result<gst::Element, PlaybackError> {
    gst::ElementFactory::make("pulsesink")
        .name(name)
        .build()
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
    pub audio_queue_ns: u64,
    pub audio_queue_capacity_ns: u64,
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
    pub audio_buffers: u64,
    /// Smoothed observed audio buffer delivery rate at the audio sink input.
    pub audio_observed_buffers_per_sec: Option<f64>,
    /// Cumulative audio bytes observed at the audio sink input.
    pub audio_bytes: u64,
    /// Age of the most recent audio buffer entering the audio sink.
    pub audio_last_buffer_age_ms: Option<u64>,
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
    decoder_rate_state: Mutex<OutputRateState>,
    deinterlace_rate_state: Mutex<OutputRateState>,
    video_last_sample_ns: Arc<AtomicU64>,
    audio_buffer_count: Arc<AtomicU64>,
    audio_byte_count: Arc<AtomicU64>,
    audio_last_buffer_ns: Arc<AtomicU64>,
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
        let video_last_sample_ns = Arc::new(AtomicU64::new(0));
        let audio_buffer_count = Arc::new(AtomicU64::new(0));
        let audio_byte_count = Arc::new(AtomicU64::new(0));
        let audio_last_buffer_ns = Arc::new(AtomicU64::new(0));
        let diagnostics = Arc::new(Mutex::new(Vec::new()));
        prefer_hardware_video_decoders(&diagnostics);
        let appsink = make_video_sink(latest_frame.clone(), video_frame_sequence.clone(), video_last_sample_ns.clone(), stream_id);

        let playbin = gst::ElementFactory::make("playbin").build()?;
        let audio_sink = make_audio_sink("audio_output")?;
        playbin.set_property("video-sink", &appsink);
        playbin.set_property("audio-sink", &audio_sink);

        Ok(Self {
            stream_id,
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
            decoder_rate_state: Mutex::new(OutputRateState { last_sample_at: Instant::now(), last_frame_count: 0, smoothed_rate: 0.0 }),
            deinterlace_rate_state: Mutex::new(OutputRateState { last_sample_at: Instant::now(), last_frame_count: 0, smoothed_rate: 0.0 }),
            video_last_sample_ns,
            audio_buffer_count,
            audio_byte_count,
            audio_last_buffer_ns,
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
        self.video_last_sample_ns.store(0, Ordering::Relaxed);
        self.audio_buffer_count.store(0, Ordering::Relaxed);
        self.audio_byte_count.store(0, Ordering::Relaxed);
        self.audio_last_buffer_ns.store(0, Ordering::Relaxed);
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
        // Re-apply and report the runtime decoder preference after clearing
        // per-channel diagnostics. This also covers the custom SAT>IP pipeline.
        prefer_hardware_video_decoders(&self.diagnostics);

        // Route dynamic transport-stream pads by media type. Unconstrained
        // parse-launch demux links can send an audio stream to the video branch.
        let pipeline = gst::Pipeline::new();
        let appsrc = gst::ElementFactory::make("appsrc").name("ts_source").build()?;
        // Let GStreamer handle RTP packet ordering, duplicate detection,
        // loss timing and 90 kHz timestamp reconstruction instead of feeding
        // arrival-ordered MPEG-TS payloads directly into appsrc.
        let rtp_jitterbuffer = if rtp_source {
            let jitter = gst::ElementFactory::make("rtpjitterbuffer")
                .name("rtp_jitterbuffer").build()?;
            // The jitterbuffer is the single live RTP reorder point. Keep its
            // latency explicitly bounded by the user's network setting and drop
            // packets that have become too old for live presentation.
            jitter.set_property("latency", network_buffer_ms.clamp(200, 900));
            jitter.set_property("do-lost", true);
            jitter.set_property("drop-on-latency", true);
            jitter.set_property("faststart-min-packets", 2u32);
            jitter.set_property("max-misorder-time", 1_000u32);
            jitter.set_property("max-dropout-time", 5_000u32);
            Some(jitter)
        } else { None };
        let rtp_depay = if rtp_source {
            Some(gst::ElementFactory::make("rtpmp2tdepay")
                .name("rtp_mpegts_depay").build()?)
        } else { None };
        // Live RTP and disk-backed timeshift are independent inputs. The
        // selector keeps live packets flowing directly to the decoder while a
        // separate bounded feeder is idle; rewind switches inputs without
        // routing ordinary live playback through disk.
        let timeshift_appsrc = if rtp_source {
            let source = gst::ElementFactory::make("appsrc").name("timeshift_source").build()?;
            source.set_property("is-live", true);
            source.set_property("format", gst::Format::Bytes);
            source.set_property("do-timestamp", false);
            source.set_property("emit-signals", false);
            source.set_property("block", true);
            source.set_property("max-bytes", 1024 * 1024u64);
            source.set_property("max-buffers", 0u64);
            source.set_property("max-time", 0u64);
            source.set_property_from_str("leaky-type", "none");
            source.set_property("caps", &gst::Caps::builder("video/mpegts")
                .field("systemstream", true).field("packetsize", 188i32).build());
            Some(source)
        } else { None };
        let input_selector = if rtp_source {
            let selector = gst::ElementFactory::make("input-selector").name("live_timeshift_selector").build()?;
            // The MPEG-TS disk source has no appsrc timestamps; switching
            // sources must not make it wait for the inactive RTP clock.
            selector.set_property("sync-streams", false);
            selector.set_property("cache-buffers", false);
            Some(selector)
        } else { None };
        // Keep only a short, bounded transport cushion. This is a maximum,
        // not a startup delay; live freshness wins over retaining stale data.
        let prebuffer_queue = gst::ElementFactory::make("queue").name("prebuffer_queue").build()?;
        prebuffer_queue.set_property("max-size-time", 2_000_000_000u64);
        prebuffer_queue.set_property("max-size-bytes", 4 * 1024 * 1024u32);
        prebuffer_queue.set_property("max-size-buffers", 0u32);
        prebuffer_queue.set_property_from_str("leaky", "no");
        // Never gate startup on queue occupancy: pass the first transport
        // packets straight through so tsdemux can discover PAT/PMT immediately.
        prebuffer_queue.set_property("min-threshold-time", 0u64);
        prebuffer_queue.set_property("min-threshold-bytes", 0u32);
        let demux = gst::ElementFactory::make("tsdemux").name("ts_demux").build()?;
        // RTP reordering is handled upstream. Keep only a small PCR/PTS
        // scheduling allowance here; do not add another large live delay.
        demux.set_property("latency", 700i32);
        let video_queue = gst::ElementFactory::make("queue").name("video_queue").build()?;
        // Bound encoded backlog below one second. Do not make this queue leaky:
        // dropping compressed reference frames can break decoding until an IDR.
        video_queue.set_property("max-size-time", 2_000_000_000u64);
        video_queue.set_property("max-size-bytes", 8 * 1024 * 1024u32);
        video_queue.set_property("max-size-buffers", 0u32);
        // Do not discard encoded frames: a dropped reference frame can make
        // the decoder wait for the next random-access frame and rebuffer.
        // Bounded back-pressure is preferable to silently losing A/V data.
        video_queue.set_property_from_str("leaky", "no");
        let video_decode = gst::ElementFactory::make("decodebin").name("video_decode").build()?;
        // Preserve sequential decoded frames through deinterlacing: dropping
        // fields before this stage damages motion reconstruction. Bound this
        // hand-off by a few frames and apply freshness dropping afterwards.
        let video_decode_queue = gst::ElementFactory::make("queue").name("video_decode_queue").build()?;
        video_decode_queue.set_property("max-size-time", 0u64);
        video_decode_queue.set_property("max-size-bytes", 0u32);
        video_decode_queue.set_property("max-size-buffers", 2u32);
        video_decode_queue.set_property_from_str("leaky", "downstream");
        // DVB-C services are commonly broadcast as interlaced 1080i. Feeding
        // fields directly to the UI as progressive frames causes visible
        // combing/flicker, so deinterlace before conversion and capture.
        let deinterlace = gst::ElementFactory::make("deinterlace").name("video_deinterlace").build()?;
        // Let GStreamer honour the interlace flags carried by the stream.
        // Let GStreamer honour the interlace flags carried by the stream.
        // Forcing a deinterlacer on incorrectly flagged/progressive frames can
        // itself create combing, flicker and unstable output.
        deinterlace.set_property_from_str("mode", "auto");
        deinterlace.set_property_from_str("method", "linear");
        let deinterlace_frame_count = self.deinterlace_frame_count.clone();
        deinterlace.static_pad("src")
            .ok_or_else(|| PlaybackError::Pipeline("deinterlacer has no source pad".into()))?
            .add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
                deinterlace_frame_count.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        // Drop stale progressive frames only after deinterlacing has consumed
        // ordered fields. This bounds display latency without corrupting the
        // deinterlacer's temporal input.
        let video_output_queue = gst::ElementFactory::make("queue").name("video_output_queue").build()?;
        video_output_queue.set_property("max-size-time", 0u64);
        video_output_queue.set_property("max-size-bytes", 0u32);
        video_output_queue.set_property("max-size-buffers", 2u32);
        video_output_queue.set_property_from_str("leaky", "downstream");
        // The appsink's NV12 caps drive negotiation directly; no extra capsfilter is needed.
        let video_convert = gst::ElementFactory::make("videoconvert").name("video_convert").build()?;
        let video_sink = gst_app::AppSink::builder().name("video_sink")
            .caps(&gst::Caps::builder("video/x-raw").field("format", "RGBA").build())
            // Live SAT>IP timestamps can be discontinuous or unusable after
            // MPEG-TS demux/deinterlace. Clock-scheduling each appsink sample
            // was throttling a 50-fps deinterlacer to <1 fps in real playback.
            // RTP arrival is already paced by the broadcast; publish frames as
            // they emerge and let the bounded newest-frame handoff discard stale
            // UI frames. Audio remains clocked by its sink.
            .max_buffers(1).drop(true).sync(false).build();
        let audio_queue = gst::ElementFactory::make("queue").name("audio_queue").build()?;
        // Keep a short independent audio cushion; long stale audio queues are
        // worse than a recoverable underrun in a live stream.
        audio_queue.set_property("max-size-time", 2_000_000_000u64);
        audio_queue.set_property("max-size-bytes", 0u32);
        audio_queue.set_property("max-size-buffers", 0u32);
        // Keep audio data instead of silently dropping it when the audio
        // sink is briefly delayed. The bounded queue absorbs short stalls.
        audio_queue.set_property_from_str("leaky", "no");
        let audio_decode = gst::ElementFactory::make("decodebin").name("audio_decode").build()?;
        // Isolate the audio decoder from conversion/resampling and the real-time
        // sink clock. This queue supplies the small scheduling cushion required
        // by the audio sink without adding a large fixed delay to live playback.
        let audio_output_queue = gst::ElementFactory::make("queue").name("audio_output_queue").build()?;
        audio_output_queue.set_property("max-size-time", 100_000_000u64);
        audio_output_queue.set_property("max-size-bytes", 256 * 1024u32);
        audio_output_queue.set_property("max-size-buffers", 0u32);
        audio_output_queue.set_property_from_str("leaky", "no");
        let audio_convert = gst::ElementFactory::make("audioconvert").name("audio_convert").build()?;
        let audio_resample = gst::ElementFactory::make("audioresample").name("audio_resample").build()?;
        let volume = gst::ElementFactory::make("volume").name("audio_volume").build()?;
        let audio_sink = make_audio_sink("audio_sink")?;
        let teletext_queue = gst::ElementFactory::make("queue").name("teletext_queue").build()?;
        // Teletext is auxiliary: a slow page decoder must not block live A/V.
        teletext_queue.set_property("max-size-buffers", 8u32);
        teletext_queue.set_property("max-size-bytes", 256 * 1024u32);
        teletext_queue.set_property("max-size-time", 0u64);
        teletext_queue.set_property_from_str("leaky", "downstream");
        let teletext_decoder = gst::ElementFactory::make("teletextdec").name("teletext_decoder").build()?;
        let teletext_sink = gst_app::AppSink::builder().name("teletext_sink")
            .caps(&gst::Caps::builder("video/x-raw").field("format", "RGBA").build())
            .max_buffers(1).drop(true).sync(false).build();
        teletext_decoder.set_property("page", 100i32);
        teletext_decoder.set_property("subpage", -1i32);

        appsrc.set_property("is-live", true);
        // RTP is timestamped in running-time; raw MPEG-TS is a byte stream
        // whose PCR/PTS values are recovered by tsdemux.
        appsrc.set_property("format", if rtp_source { gst::Format::Time } else { gst::Format::Bytes });
        // Timestamp live RTP datagrams on arrival so rtpjitterbuffer can
        // measure network jitter. File-backed MPEG-TS carries its own PCR/PTS;
        // adding read-speed timestamps would create a second media clock.
        appsrc.set_property("do-timestamp", rtp_source);
        // This application pushes buffers directly and does not use appsrc's
        // need-data/enough-data/seek-data signals. Disable their per-buffer
        // emission overhead on the high-rate SAT>IP receive path.
        appsrc.set_property("emit-signals", false);
        // The live RTP receiver must never block on a slow decoder: it needs
        // to keep draining the UDP socket, so retain its bounded downstream-drop
        // overload policy. File-backed MPEG-TS playback is different: dropping
        // appsrc buffers permanently loses recorded frames. Apply back-pressure
        // to its reader thread instead, allowing it to pause until GStreamer
        // catches up without losing any transport-stream data.
        appsrc.set_property("block", !rtp_source);
        appsrc.set_property("max-bytes", 2 * 1024 * 1024u64);
        appsrc.set_property("max-buffers", 2_048u64);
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

        let mut live_selector_pad: Option<gst::Pad> = None;
        let mut timeshift_selector_pad: Option<gst::Pad> = None;
        let video_sink_element: gst::Element = video_sink.clone().upcast();
        let teletext_sink_element: gst::Element = teletext_sink.clone().upcast();
        pipeline.add(&appsrc)?;
        if let (Some(jitter), Some(depay), Some(selector), Some(timeshift_source)) =
            (&rtp_jitterbuffer, &rtp_depay, &input_selector, &timeshift_appsrc) {
            pipeline.add_many(&[jitter, depay, selector, timeshift_source])?;
        } else if let (Some(jitter), Some(depay)) = (&rtp_jitterbuffer, &rtp_depay) {
            pipeline.add_many(&[jitter, depay])?;
        }
        pipeline.add_many(&[
            &prebuffer_queue, &demux, &video_queue, &video_decode,
            &video_decode_queue, &deinterlace, &video_output_queue, &video_convert, &video_sink_element, &audio_queue, &audio_decode,
            &audio_output_queue, &audio_convert, &audio_resample, &volume, &audio_sink,
            &teletext_queue, &teletext_decoder, &teletext_sink_element,
        ])?;

        if let (Some(jitter), Some(depay), Some(selector), Some(timeshift_source)) =
            (&rtp_jitterbuffer, &rtp_depay, &input_selector, &timeshift_appsrc) {
            appsrc.link(jitter)?;
            jitter.link(depay)?;
            let live_pad = selector.request_pad_simple("sink_%u")
                .ok_or_else(|| PlaybackError::Pipeline("input-selector could not allocate live input".into()))?;
            let timeshift_pad = selector.request_pad_simple("sink_%u")
                .ok_or_else(|| PlaybackError::Pipeline("input-selector could not allocate timeshift input".into()))?;
            // Inactive selector inputs must accept and discard buffers. This
            // keeps the UDP/RTP branch draining even while timeshift is selected.
            live_pad.set_property("always-ok", true);
            timeshift_pad.set_property("always-ok", true);
            depay.static_pad("src")
                .ok_or_else(|| PlaybackError::Pipeline("RTP depayloader has no source pad".into()))?
                .link(&live_pad)
                .map_err(|error| PlaybackError::Pipeline(format!("could not link live RTP selector input: {error:?}")))?;
            timeshift_source.static_pad("src")
                .ok_or_else(|| PlaybackError::Pipeline("timeshift appsrc has no source pad".into()))?
                .link(&timeshift_pad)
                .map_err(|error| PlaybackError::Pipeline(format!("could not link timeshift selector input: {error:?}")))?;
            selector.set_property("active-pad", &live_pad);
            live_selector_pad = Some(live_pad);
            timeshift_selector_pad = Some(timeshift_pad);
            selector.link(&prebuffer_queue)?;
        } else if let (Some(jitter), Some(depay)) = (&rtp_jitterbuffer, &rtp_depay) {
            appsrc.link(jitter)?;
            jitter.link(depay)?;
            depay.link(&prebuffer_queue)?;
        } else {
            appsrc.link(&prebuffer_queue)?;
        }
        prebuffer_queue.link(&demux)?;
        video_queue.link(&video_decode)?;
        video_decode_queue.link(&deinterlace)?;
        deinterlace.link(&video_output_queue)?;
        video_output_queue.link(&video_convert)?;
        video_convert.link(&video_sink_element)?;
        audio_queue.link(&audio_decode)?;
        audio_output_queue.link(&audio_convert)?;
        audio_convert.link(&audio_resample)?;
        audio_resample.link(&volume)?;
        volume.link(&audio_sink)?;
        teletext_queue.link(&teletext_decoder)?;

        let video_queue_sink = video_queue.static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("video queue has no sink pad".into()))?;
        let audio_queue_sink = audio_queue.static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("audio queue has no sink pad".into()))?;
        let teletext_queue_sink = teletext_queue.static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("teletext queue has no sink pad".into()))?;
        let pad_diagnostics = self.diagnostics.clone();
        let pad_pipeline = pipeline.clone();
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
        let video_decode_bin = video_decode.clone()
            .downcast::<gst::Bin>()
            .expect("decodebin factory must create a GstBin");
        video_decode_bin.connect_element_added(move |_decode, element| {
            if let Some(factory) = element.factory() {
                let klass = factory.metadata("klass").unwrap_or("");
                if klass.contains("Decoder") {
                    let kind = if klass.contains("Hardware") { "hardware" } else { "software" };
                    if let Ok(mut entries) = decoder_diagnostics.lock() {
                        entries.push(format!(
                            "Video decoder selected: {} ({kind}; {klass})",
                            factory.name()
                        ));
                    }
                }
            }
        });

        // decodebin can silently leave a compressed video pad unlinked when no
        // decoder/parser is available or negotiation fails. Record its full
        // lifecycle so zero decoded FPS can be distinguished from downstream
        // rendering starvation. These callbacks only append infrequent events.
        let decode_lifecycle_diagnostics = self.diagnostics.clone();
        video_decode.connect_no_more_pads(move |decode| {
            let children = decode
                .downcast_ref::<gst::Bin>()
                .map(|bin| bin.iterate_elements().into_iter().filter_map(Result::ok)
                    .map(|element| {
                        let factory = element.factory().map(|factory| factory.name().to_string())
                            .unwrap_or_else(|| element.type_().name().to_string());
                        format!("{} ({factory})", element.name())
                    }).collect::<Vec<_>>().join(", "))
                .unwrap_or_else(|| "not a GstBin".into());
            if let Ok(mut entries) = decode_lifecycle_diagnostics.lock() {
                entries.push(format!("Video decodebin no-more-pads; internal elements: {children}"));
            }
        });

        let video_target = video_decode_queue.static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("decoded video queue has no sink pad".into()))?;
        let video_pad_diagnostics = self.diagnostics.clone();
        let decoder_frame_count = self.decoder_frame_count.clone();
        video_decode.connect_pad_added(move |_decode, src_pad| {
            let caps = src_pad.current_caps().unwrap_or_else(|| src_pad.query_caps(None));
            if caps.structure(0).is_some_and(|structure| structure.name().starts_with("video/")) {
                let decoded_count = decoder_frame_count.clone();
                src_pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
                    decoded_count.fetch_add(1, Ordering::Relaxed);
                    gst::PadProbeReturn::Ok
                });
                let result = if !video_target.is_linked() {
                    format!("{:?}", src_pad.link(&video_target))
                } else {
                    "video output already linked".to_owned()
                };
                if let Ok(mut entries) = video_pad_diagnostics.lock() {
                    entries.push(format!("Decoded video pad {} ({caps}) -> newest-frame queue: {result}", src_pad.name()));
                }
            }
        });

        let audio_target = audio_output_queue.static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("decoded audio queue has no sink pad".into()))?;
        let audio_diagnostics = self.diagnostics.clone();
        audio_decode.connect_pad_added(move |_decode, src_pad| {
            let caps = src_pad.current_caps().unwrap_or_else(|| src_pad.query_caps(None));
            if caps.structure(0).is_some_and(|structure| structure.name().starts_with("audio/")) {
                let result = if !audio_target.is_linked() {
                    format!("{:?}", src_pad.link(&audio_target))
                } else {
                    "already linked".to_owned()
                };
                if let Ok(mut entries) = audio_diagnostics.lock() {
                    entries.push(format!("Decoded audio pad {} ({caps}): {result}", src_pad.name()));
                }
            }
        });

        teletext_decoder.link(&teletext_sink_element)?;
        let audio_sink_pad = audio_sink.static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("audio sink has no input pad".into()))?;
        let audio_buffer_count = self.audio_buffer_count.clone();
        let audio_byte_count = self.audio_byte_count.clone();
        let audio_last_buffer_ns = self.audio_last_buffer_ns.clone();
        audio_sink_pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
            if let Some(buffer) = info.buffer() {
                audio_buffer_count.fetch_add(1, Ordering::Relaxed);
                audio_byte_count.fetch_add(buffer.size() as u64, Ordering::Relaxed);
                audio_last_buffer_ns.store(monotonic_ns(), Ordering::Relaxed);
            }
            gst::PadProbeReturn::Ok
        });
        configure_video_sink(&video_sink, self.latest_frame.clone(), self.video_frame_sequence.clone(), self.video_last_sample_ns.clone(), VideoPixelFormat::Rgba, self.stream_id);
        configure_video_sink(&teletext_sink, self.latest_teletext_frame.clone(), Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)), VideoPixelFormat::Rgba, self.stream_id);
        // Observe audio at the sink boundary: pad linking alone does not prove
        // that decoded audio is being delivered. The probe only updates atomics
        // and never parses, copies, logs or waits on the media data.
        pipeline.set_state(gst::State::Playing)?;
        let appsrc = appsrc.downcast::<gst_app::AppSrc>()
            .map_err(|_| PlaybackError::Pipeline("ts_source is not an appsrc".into()))?;
        self.ts_pipeline = Some(pipeline);
        self.ts_appsrc = Some(appsrc.clone());
        self.ts_jitterbuffer = rtp_jitterbuffer;
        self.ts_input_selector = input_selector;
        self.ts_live_selector_pad = live_selector_pad;
        self.ts_timeshift_selector_pad = timeshift_selector_pad;
        self.ts_prebuffer_queue = Some(prebuffer_queue);
        self.ts_video_queue = Some(video_queue);
        self.ts_audio_queue = Some(audio_queue);
        self.ts_video_sink = Some(video_sink);
        let timeshift_appsrc = timeshift_appsrc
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
            audio_queue_ns: audio_queue.property::<u64>("current-level-time"),
            audio_queue_capacity_ns: audio_queue.property::<u64>("max-size-time"),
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
            &[gst::MessageType::Warning],
        ) {
            if let gst::MessageView::Warning(warning) = message.view() {
                let text = match warning.debug() {
                    Some(debug) if !debug.is_empty() => format!("GStreamer warning: {} ({debug})", warning.error()),
                    _ => format!("GStreamer warning: {}", warning.error()),
                };
                if let Ok(mut entries) = self.diagnostics.lock() {
                    entries.push(text);
                }
            }
        }
        let message = bus.timed_pop_filtered(gst::ClockTime::ZERO, &[gst::MessageType::Error])?;
        let gst::MessageView::Error(error) = message.view() else { return None; };
        Some(match error.debug() {
            Some(debug) if !debug.is_empty() => format!("GStreamer error: {} ({debug})", error.error()),
            _ => format!("GStreamer error: {}", error.error()),
        })
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.playbin.set_state(gst::State::Null);
        if let Some(pipeline) = self.ts_pipeline.take() { let _ = pipeline.set_state(gst::State::Null); }
    }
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
    configure_video_sink(&appsink, latest_frame, sequence, last_sample_ns, VideoPixelFormat::Rgba, stream_id);
    appsink
}

fn configure_video_sink(
    appsink: &gst_app::AppSink,
    latest_frame: Arc<Mutex<Option<VideoFrame>>>,
    sequence: Arc<AtomicU64>,
    last_sample_ns: Arc<AtomicU64>,
    pixel_format: VideoPixelFormat,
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
                let (pixels, color_matrix, full_range) = match pixel_format {
                    VideoPixelFormat::Rgba => {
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
                        (pixels, VideoColorMatrix::Bt709, false)
                    }
                    VideoPixelFormat::Nv12 => {
                        if width % 2 != 0 || height % 2 != 0 {
                            return Err(gst::FlowError::NotNegotiated);
                        }
                        let y_stride = usize::try_from(info.stride()[0]).map_err(|_| gst::FlowError::Error)?;
                        let uv_stride = usize::try_from(info.stride()[1]).map_err(|_| gst::FlowError::Error)?;
                        let y_offset = info.offset()[0];
                        let uv_offset = info.offset()[1];
                        let row_bytes = width as usize;
                        if y_stride < row_bytes || uv_stride < row_bytes {
                            return Err(gst::FlowError::Error);
                        }
                        let y_bytes = row_bytes * height as usize;
                        let uv_bytes = row_bytes * (height as usize / 2);
                        let mut pixels = Vec::with_capacity(y_bytes + uv_bytes);
                        for row in 0..height as usize {
                            let start = y_offset + row * y_stride;
                            let end = start + row_bytes;
                            if end > source.len() { return Err(gst::FlowError::Error); }
                            pixels.extend_from_slice(&source[start..end]);
                        }
                        for row in 0..height as usize / 2 {
                            let start = uv_offset + row * uv_stride;
                            let end = start + row_bytes;
                            if end > source.len() { return Err(gst::FlowError::Error); }
                            pixels.extend_from_slice(&source[start..end]);
                        }
                        let colorimetry = caps.structure(0)
                            .and_then(|structure| structure.get::<String>("colorimetry").ok())
                            .unwrap_or_default()
                            .to_ascii_lowercase();
                        let matrix = if colorimetry.contains("bt2020") {
                            VideoColorMatrix::Bt2020
                        } else if colorimetry.contains("bt601") || colorimetry.contains("smpte170m") {
                            VideoColorMatrix::Bt601
                        } else if colorimetry.contains("bt709") {
                            VideoColorMatrix::Bt709
                        } else if width >= 1280 || height >= 720 {
                            VideoColorMatrix::Bt709
                        } else {
                            VideoColorMatrix::Bt601
                        };
                        let full_range = colorimetry == "jpeg" || colorimetry.contains("full");
                        (pixels, matrix, full_range)
                    }
                };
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
                        pixel_format,
                        color_matrix,
                        full_range,
                        pixels: Arc::new(pixels),
                    });
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
}
