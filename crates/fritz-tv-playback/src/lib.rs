use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use gstreamer as gst;
use gst::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use thiserror::Error;

#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub sequence: u64,
    /// Negotiated decoded output frame rate (after deinterlacing).
    pub fps_n: u32,
    pub fps_d: u32,
    /// Pixel aspect ratio from negotiated video caps (display width / stored width).
    pub par_n: u32,
    pub par_d: u32,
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
    gst::ElementFactory::make("pulsesink")
        .name(name)
        .build()
        .or_else(|_| gst::ElementFactory::make("autoaudiosink").name(name).build())
        .map_err(PlaybackError::from)
}

pub struct Player {
    playbin: gst::Element,
    ts_pipeline: Option<gst::Pipeline>,
    ts_appsrc: Option<gst_app::AppSrc>,
    latest_frame: Arc<Mutex<Option<VideoFrame>>>,
    latest_teletext_frame: Arc<Mutex<Option<VideoFrame>>>,
    diagnostics: Arc<Mutex<Vec<String>>>,
}

/// Cloneable input handle for feeding MPEG-TS packets from a SAT>IP RTP receiver.
#[derive(Clone)]
pub struct TsInput {
    appsrc: gst_app::AppSrc,
    rtp_clock: Arc<Mutex<Option<u32>>>,
}

impl TsInput {
    pub fn push(&self, transport_stream: &[u8]) -> Result<(), PlaybackError> {
        self.push_timed(transport_stream, None)
    }

    /// Push an MPEG-TS RTP payload using the broadcaster's 90 kHz RTP clock.
    /// This avoids replacing media timing with jittery local UDP arrival times.
    pub fn push_rtp(&self, transport_stream: &[u8], rtp_timestamp: u32) -> Result<(), PlaybackError> {
        self.push_timed(transport_stream, Some(rtp_timestamp))
    }

    fn push_timed(&self, transport_stream: &[u8], rtp_timestamp: Option<u32>) -> Result<(), PlaybackError> {
        if transport_stream.is_empty() || transport_stream.len() % 188 != 0
            || transport_stream.chunks_exact(188).any(|packet| packet[0] != 0x47)
        {
            return Err(PlaybackError::Stream("input must contain complete 188-byte MPEG-TS packets".into()));
        }
        let pts = if let Some(timestamp) = rtp_timestamp {
            let origin = {
                let mut clock = self.rtp_clock.lock()
                    .map_err(|_| PlaybackError::Stream("RTP timestamp clock poisoned".into()))?;
                *clock.get_or_insert(timestamp)
            };
            let ticks = rtp_ticks_from_origin(origin, timestamp);
            Some(gst::ClockTime::from_nseconds(ticks.saturating_mul(1_000_000_000) / 90_000))
        } else {
            None
        };
        let mut buffer = gst::Buffer::from_mut_slice(transport_stream.to_vec());
        if let Some(pts) = pts {
            buffer.get_mut().ok_or_else(|| PlaybackError::Stream("could not make appsrc buffer writable".into()))?.set_pts(pts);
        }
        self.appsrc.push_buffer(buffer)
            .map(|_| ())
            .map_err(|error| PlaybackError::Stream(error.to_string()))
    }
}

impl Player {
    pub fn new() -> Result<Self, PlaybackError> {
        gst::init()?;

        let latest_frame = Arc::new(Mutex::new(None));
        let latest_teletext_frame = Arc::new(Mutex::new(None));
        let sequence = Arc::new(AtomicU64::new(0));
        let appsink = make_video_sink(latest_frame.clone(), sequence.clone());

        let playbin = gst::ElementFactory::make("playbin").build()?;
        let audio_sink = make_audio_sink("audio_output")?;
        playbin.set_property("video-sink", &appsink);
        playbin.set_property("audio-sink", &audio_sink);

        Ok(Self {
            playbin,
            ts_pipeline: None,
            ts_appsrc: None,
            latest_frame,
            latest_teletext_frame,
            diagnostics: Arc::new(Mutex::new(Vec::new())),
        })
    }

    pub fn play_uri(&mut self, uri: &str) -> Result<(), PlaybackError> {
        url::Url::parse(uri).map_err(|error| PlaybackError::InvalidUri(error.to_string()))?;
        if let Some(pipeline) = self.ts_pipeline.take() { pipeline.set_state(gst::State::Null)?; }
        self.ts_appsrc = None;
        self.playbin.set_state(gst::State::Null)?;
        if let Ok(mut frame) = self.latest_frame.lock() { *frame = None; }
        self.playbin.set_property("uri", uri);
        self.playbin.set_state(gst::State::Playing)?;
        Ok(())
    }

    pub fn start_mpeg_ts(&mut self) -> Result<TsInput, PlaybackError> {
        // Recreate the MPEG-TS pipeline for each tuned service. A flush of
        // appsrc alone does not reliably reset tsdemux's program state and
        // dynamically linked audio/video pads when the SAT>IP service changes.
        // Rebuilding guarantees that the next channel starts with a fresh
        // demuxer and decoder graph.
        self.playbin.set_state(gst::State::Null)?;
        if let Some(pipeline) = self.ts_pipeline.take() { pipeline.set_state(gst::State::Null)?; }
        self.ts_appsrc = None;
        if let Ok(mut frame) = self.latest_frame.lock() { *frame = None; }
        if let Ok(mut frame) = self.latest_teletext_frame.lock() { *frame = None; }
        if let Ok(mut entries) = self.diagnostics.lock() { entries.clear(); }

        // Route dynamic transport-stream pads by media type. Unconstrained
        // parse-launch demux links can send an audio stream to the video branch.
        let pipeline = gst::Pipeline::new();
        let appsrc = gst::ElementFactory::make("appsrc").name("ts_source").build()?;
        let demux = gst::ElementFactory::make("tsdemux").name("ts_demux").build()?;
        // GStreamer's default 700 ms demux latency is intended to smooth
        // broadcast timing. SAT>IP arrives over a low-jitter wired/Wi-Fi LAN;
        // keep a modest buffer for packet jitter without adding most of a
        // second to every initial tune and channel change.
        demux.set_property("latency", 150i32);
        let video_queue = gst::ElementFactory::make("queue").name("video_queue").build()?;
        let video_decode = gst::ElementFactory::make("decodebin").name("video_decode").build()?;
        // DVB-C services are commonly broadcast as interlaced 1080i. Feeding
        // fields directly to the UI as progressive frames causes visible
        // combing/flicker, so deinterlace before conversion and capture.
        let deinterlace = gst::ElementFactory::make("deinterlace").name("video_deinterlace").build()?;
        // Let GStreamer honour the interlace flags carried by the stream.
        // Forcing a deinterlacer on incorrectly flagged/progressive frames can
        // itself create combing, flicker and unstable output.
        deinterlace.set_property_from_str("mode", "auto");
        deinterlace.set_property_from_str("method", "linear");
        let video_convert = gst::ElementFactory::make("videoconvert").name("video_convert").build()?;
        let video_caps = gst::ElementFactory::make("capsfilter").name("video_caps").build()?;
        let video_sink = gst_app::AppSink::builder().name("video_sink")
            .caps(&gst::Caps::builder("video/x-raw").field("format", "RGBA").build())
            // SAT>IP RTP already arrives in real time. Its 90 kHz clock is
            // relative to the first packet, while this live pipeline may have
            // been running for seconds before that packet arrives. Scheduling
            // appsink against the pipeline clock therefore treats valid frames
            // as late and drops them in bursts (visible as video flicker).
            // Let the network pace decoded frames instead of applying a second,
            // incorrectly aligned presentation clock here.
            .max_buffers(1).drop(true).sync(false).build();
        let audio_queue = gst::ElementFactory::make("queue").name("audio_queue").build()?;
        let audio_decode = gst::ElementFactory::make("decodebin").name("audio_decode").build()?;
        let audio_convert = gst::ElementFactory::make("audioconvert").name("audio_convert").build()?;
        let audio_resample = gst::ElementFactory::make("audioresample").name("audio_resample").build()?;
        let volume = gst::ElementFactory::make("volume").name("radio_volume").build()?;
        let audio_sink = make_audio_sink("audio_sink")?;
        let teletext_queue = gst::ElementFactory::make("queue").name("teletext_queue").build()?;
        let teletext_decoder = gst::ElementFactory::make("teletextdec").name("teletext_decoder").build()?;
        let teletext_sink = gst_app::AppSink::builder().name("teletext_sink")
            .caps(&gst::Caps::builder("video/x-raw").field("format", "RGBA").build())
            .max_buffers(1).drop(true).sync(false).build();
        teletext_decoder.set_property("page", 100i32);
        teletext_decoder.set_property("subpage", -1i32);

        appsrc.set_property("is-live", true);
        appsrc.set_property("format", gst::Format::Time);
        // RTP is received outside GStreamer. Timestamp each live buffer on
        // arrival so decoders/deinterlacers receive valid running-time PTS.
        // Input buffers are timestamped from RTP (90 kHz) in push_rtp().
        // Arrival-time stamping would inject UDP jitter into playback cadence.
        appsrc.set_property("do-timestamp", false);
        appsrc.set_property("block", true);
        appsrc.set_property("max-bytes", 4 * 1024 * 1024u64);
        appsrc.set_property("caps", &gst::Caps::builder("video/mpegts")
            .field("systemstream", true).field("packetsize", 188i32).build());
        video_caps.set_property("caps", &gst::Caps::builder("video/x-raw")
            .field("format", "RGBA").build());

        let video_sink_element: gst::Element = video_sink.clone().upcast();
        let teletext_sink_element: gst::Element = teletext_sink.clone().upcast();
        pipeline.add_many(&[
            &appsrc, &demux, &video_queue, &video_decode, &deinterlace,
            &video_convert, &video_caps, &video_sink_element, &audio_queue, &audio_decode,
            &audio_convert, &audio_resample, &volume, &audio_sink,
            &teletext_queue, &teletext_decoder, &teletext_sink_element,
        ])?;

        appsrc.link(&demux)?;
        video_queue.link(&video_decode)?;
        deinterlace.link(&video_convert)?;
        video_convert.link(&video_caps)?;
        video_caps.link(&video_sink_element)?;
        audio_queue.link(&audio_decode)?;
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
                    "already linked".to_owned()
                };
                if let Ok(mut entries) = pad_diagnostics.lock() {
                    entries.push(format!("MPEG-TS {kind} pad {} ({caps}): {result}", src_pad.name()));
                }
            } else if let Ok(mut entries) = pad_diagnostics.lock() {
                entries.push(format!("MPEG-TS unhandled pad {} ({caps})", src_pad.name()));
            }
        });

        let video_target = deinterlace.static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("video deinterlacer has no sink pad".into()))?;
        video_decode.connect_pad_added(move |_decode, src_pad| {
            let caps = src_pad.current_caps().unwrap_or_else(|| src_pad.query_caps(None));
            if caps.structure(0).is_some_and(|structure| structure.name().starts_with("video/"))
                && !video_target.is_linked()
            {
                let _ = src_pad.link(&video_target);
            }
        });

        let audio_target = audio_convert.static_pad("sink")
            .ok_or_else(|| PlaybackError::Pipeline("audio converter has no sink pad".into()))?;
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
        configure_video_sink(&video_sink, self.latest_frame.clone(), Arc::new(AtomicU64::new(0)));
        configure_video_sink(&teletext_sink, self.latest_teletext_frame.clone(), Arc::new(AtomicU64::new(0)));
        pipeline.set_state(gst::State::Playing)?;
        let appsrc = appsrc.downcast::<gst_app::AppSrc>()
            .map_err(|_| PlaybackError::Pipeline("ts_source is not an appsrc".into()))?;
        self.ts_pipeline = Some(pipeline);
        self.ts_appsrc = Some(appsrc.clone());
        Ok(TsInput { appsrc, rtp_clock: Arc::new(Mutex::new(None)) })
    }

    pub fn stop(&mut self) -> Result<(), PlaybackError> {
        if let Some(pipeline) = self.ts_pipeline.take() { pipeline.set_state(gst::State::Null)?; }
        self.ts_appsrc = None;
        self.playbin.set_state(gst::State::Null)?;
        Ok(())
    }

    pub fn set_volume(&self, volume: f64) {
        let value = volume.clamp(0.0, 1.0);
        if let Some(pipeline) = &self.ts_pipeline {
            if let Some(element) = pipeline.by_name("radio_volume") { element.set_property("volume", value); }
        } else {
            self.playbin.set_property("volume", value);
        }
    }

    pub fn set_muted(&self, muted: bool) {
        if let Some(pipeline) = &self.ts_pipeline {
            if let Some(element) = pipeline.by_name("radio_volume") { element.set_property("mute", muted); }
        } else {
            self.playbin.set_property("mute", muted);
        }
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

    /// Read a pending GStreamer tag update (including ICY stream metadata).
    pub fn poll_metadata(&self) -> Option<(Option<String>, Option<String>)> {
        let bus = self.ts_pipeline.as_ref().and_then(|pipeline| pipeline.bus()).or_else(|| self.playbin.bus())?;
        let message = bus.timed_pop_filtered(
            gst::ClockTime::ZERO,
            &[gst::MessageType::Tag],
        )?;
        match message.view() {
            gst::MessageView::Tag(tag) => {
                let tags = tag.tags();
                let title = tags.get::<gst::tags::Title>().map(|value| value.get().to_owned());
                let artist = tags.get::<gst::tags::Artist>().map(|value| value.get().to_owned());
                if title.is_some() || artist.is_some() { Some((title, artist)) } else { None }
            }
            _ => None,
        }
    }

    pub fn poll_error(&self) -> Option<String> {
        let bus = self.ts_pipeline.as_ref().and_then(|pipeline| pipeline.bus()).or_else(|| self.playbin.bus())?;
        let message = bus.timed_pop_filtered(
            gst::ClockTime::ZERO,
            &[gst::MessageType::Error],
        )?;
        match message.view() {
            gst::MessageView::Error(error) => {
                let message = error.error().to_string();
                match error.debug() {
                    Some(debug) if !debug.is_empty() => Some(format!("{message} ({debug})")),
                    _ => Some(message),
                }
            },
            _ => None,
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.playbin.set_state(gst::State::Null);
        if let Some(pipeline) = self.ts_pipeline.take() { let _ = pipeline.set_state(gst::State::Null); }
    }
}


fn make_video_sink(
    latest_frame: Arc<Mutex<Option<VideoFrame>>>,
    sequence: Arc<AtomicU64>,
) -> gst_app::AppSink {
    let caps = gst::Caps::builder("video/x-raw").field("format", "RGBA").build();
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
                let stride = usize::try_from(info.stride()[0]).map_err(|_| gst::FlowError::Error)?;
                let offset = info.offset()[0];
                let width = info.width();
                let height = info.height();
                let row_bytes = width as usize * 4;
                if stride < row_bytes { return Err(gst::FlowError::Error); }
                let mapped = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                let plane = mapped.as_slice();
                let mut pixels = Vec::with_capacity(row_bytes * height as usize);
                for row in 0..height as usize {
                    let start = offset + row * stride;
                    let end = start + row_bytes;
                    if end > plane.len() { return Err(gst::FlowError::Error); }
                    pixels.extend_from_slice(&plane[start..end]);
                }
                let id = frame_sequence.fetch_add(1, Ordering::Relaxed) + 1;
                let pixel_aspect = info.par();
                if let Ok(mut latest) = frame_target.lock() {
                    *latest = Some(VideoFrame {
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


/// Convert a 32-bit RTP 90 kHz timestamp to elapsed ticks from stream start.
/// wrapping_sub handles the normal RTP timestamp rollover at roughly 13 hours.
fn rtp_ticks_from_origin(origin: u32, timestamp: u32) -> u64 {
    timestamp.wrapping_sub(origin) as u64
}

#[cfg(test)]
mod rtp_timing_tests {
    use super::rtp_ticks_from_origin;

    #[test]
    fn converts_rtp_timestamp_delta_without_using_arrival_time() {
        assert_eq!(rtp_ticks_from_origin(90_000, 180_000), 90_000);
    }

    #[test]
    fn handles_rtp_timestamp_wraparound() {
        assert_eq!(rtp_ticks_from_origin(u32::MAX - 89_999, 0), 90_000);
    }
}
