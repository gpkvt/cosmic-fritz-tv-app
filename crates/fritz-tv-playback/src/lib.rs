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

pub struct Player {
    playbin: gst::Element,
    ts_pipeline: Option<gst::Pipeline>,
    ts_appsrc: Option<gst_app::AppSrc>,
    latest_frame: Arc<Mutex<Option<VideoFrame>>>,
}

/// Cloneable input handle for feeding MPEG-TS packets from a SAT>IP RTP receiver.
#[derive(Clone)]
pub struct TsInput {
    appsrc: gst_app::AppSrc,
}

impl TsInput {
    pub fn push(&self, transport_stream: &[u8]) -> Result<(), PlaybackError> {
        if transport_stream.is_empty() || transport_stream.len() % 188 != 0
            || transport_stream.chunks_exact(188).any(|packet| packet[0] != 0x47)
        {
            return Err(PlaybackError::Stream("input must contain complete 188-byte MPEG-TS packets".into()));
        }
        let buffer = gst::Buffer::from_mut_slice(transport_stream.to_vec());
        self.appsrc.push_buffer(buffer)
            .map(|_| ())
            .map_err(|error| PlaybackError::Stream(error.to_string()))
    }
}

impl Player {
    pub fn new() -> Result<Self, PlaybackError> {
        gst::init()?;

        let latest_frame = Arc::new(Mutex::new(None));
        let sequence = Arc::new(AtomicU64::new(0));
        let appsink = make_video_sink(latest_frame.clone(), sequence.clone());

        let playbin = gst::ElementFactory::make("playbin").build()?;
        let audio_sink = gst::ElementFactory::make("autoaudiosink").build()?;
        playbin.set_property("video-sink", &appsink);
        playbin.set_property("audio-sink", &audio_sink);

        Ok(Self {
            playbin,
            ts_pipeline: None,
            ts_appsrc: None,
            latest_frame,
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
        self.playbin.set_state(gst::State::Null)?;
        if let Some(pipeline) = self.ts_pipeline.take() { pipeline.set_state(gst::State::Null)?; }
        self.ts_appsrc = None;
        if let Ok(mut frame) = self.latest_frame.lock() { *frame = None; }

        let sequence = Arc::new(AtomicU64::new(0));
        let description = concat!(
            "appsrc name=ts_source is-live=true format=time block=true ",
            "caps=\"video/mpegts,systemstream=(boolean)true,packetsize=(int)188\" ! ",
            "tsdemux name=demux ",
            "demux. ! queue ! decodebin ! videoconvert ! video/x-raw,format=RGBA ! ",
            "appsink name=video_sink sync=false max-buffers=1 drop=true ",
            "demux. ! queue ! decodebin ! audioconvert ! audioresample ! ",
            "volume name=radio_volume ! autoaudiosink"
        );
        let element = gst::parse::launch(description)
            .map_err(|error| PlaybackError::Pipeline(error.to_string()))?;
        let pipeline = element.downcast::<gst::Pipeline>()
            .map_err(|_| PlaybackError::Pipeline("transport-stream description did not create a pipeline".into()))?;
        let video_sink = pipeline.by_name("video_sink")
            .ok_or_else(|| PlaybackError::Pipeline("video_sink element is missing".into()))?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| PlaybackError::Pipeline("video_sink is not an appsink".into()))?;
        configure_video_sink(&video_sink, self.latest_frame.clone(), sequence);
        let appsrc = pipeline.by_name("ts_source")
            .ok_or_else(|| PlaybackError::Pipeline("appsrc element is missing".into()))?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| PlaybackError::Pipeline("ts_source is not an appsrc".into()))?;
        pipeline.set_state(gst::State::Playing)?;
        self.ts_pipeline = Some(pipeline);
        self.ts_appsrc = Some(appsrc.clone());
        Ok(TsInput { appsrc })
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
                if let Ok(mut latest) = frame_target.lock() {
                    *latest = Some(VideoFrame { width, height, sequence: id, pixels: Arc::new(pixels) });
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
}
