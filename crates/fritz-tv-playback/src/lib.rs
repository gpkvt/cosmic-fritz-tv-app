use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use gstreamer as gst;
use gst::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gst_video::prelude::*;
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
}

pub struct Player {
    playbin: gst::Element,
    latest_frame: Arc<Mutex<Option<VideoFrame>>>,
}

impl Player {
    pub fn new() -> Result<Self, PlaybackError> {
        gst::init()?;

        let latest_frame = Arc::new(Mutex::new(None));
        let sequence = Arc::new(AtomicU64::new(0));
        let frame_target = latest_frame.clone();
        let frame_sequence = sequence.clone();

        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "RGBA")
            .build();
        let appsink = gst_app::AppSink::builder().caps(&caps).build();
        appsink.set_property("max-buffers", 1u32);
        appsink.set_property("drop", true);
        appsink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let caps = sample.caps().ok_or(gst::FlowError::NotNegotiated)?;
                    let info = gst_video::VideoInfo::from_caps(caps)
                        .map_err(|_| gst::FlowError::NotNegotiated)?;
                    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
                        .map_err(|_| gst::FlowError::Error)?;

                    let width = frame.width();
                    let height = frame.height();
                    let stride = frame.plane_stride()[0] as usize;
                    let row_bytes = width as usize * 4;
                    if stride < row_bytes {
                        return Err(gst::FlowError::Error);
                    }
                    let plane = frame.plane_data(0).map_err(|_| gst::FlowError::Error)?;
                    let mut pixels = Vec::with_capacity(row_bytes * height as usize);
                    for row in 0..height as usize {
                        let start = row * stride;
                        let end = start + row_bytes;
                        if end > plane.len() {
                            return Err(gst::FlowError::Error);
                        }
                        pixels.extend_from_slice(&plane[start..end]);
                    }

                    let id = frame_sequence.fetch_add(1, Ordering::Relaxed) + 1;
                    if let Ok(mut latest) = frame_target.lock() {
                        *latest = Some(VideoFrame {
                            width,
                            height,
                            sequence: id,
                            pixels: Arc::new(pixels),
                        });
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );

        let playbin = gst::ElementFactory::make("playbin").build()?;
        let audio_sink = gst::ElementFactory::make("autoaudiosink").build()?;
        playbin.set_property("video-sink", &appsink);
        playbin.set_property("audio-sink", &audio_sink);

        Ok(Self {
            playbin,
            latest_frame,
        })
    }

    pub fn play_uri(&self, uri: &str) -> Result<(), PlaybackError> {
        url::Url::parse(uri).map_err(|error| PlaybackError::InvalidUri(error.to_string()))?;
        self.playbin.set_state(gst::State::Null)?;
        if let Ok(mut frame) = self.latest_frame.lock() { *frame = None; }
        self.playbin.set_property("uri", uri);
        self.playbin.set_state(gst::State::Playing)?;
        Ok(())
    }

    pub fn stop(&self) -> Result<(), PlaybackError> {
        self.playbin.set_state(gst::State::Null)?;
        Ok(())
    }

    pub fn set_volume(&self, volume: f64) {
        self.playbin.set_property("volume", volume.clamp(0.0, 1.0));
    }

    pub fn set_muted(&self, muted: bool) {
        self.playbin.set_property("mute", muted);
    }

    pub fn latest_frame(&self) -> Option<VideoFrame> {
        self.latest_frame.lock().ok()?.clone()
    }

    pub fn poll_error(&self) -> Option<String> {
        let bus = self.playbin.bus()?;
        let message = bus.timed_pop_filtered(
            gst::ClockTime::ZERO,
            &[gst::MessageType::Error],
        )?;
        match message.view() {
            gst::MessageView::Error(error) => Some(error.error().to_string()),
            _ => None,
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.playbin.set_state(gst::State::Null);
    }
}
