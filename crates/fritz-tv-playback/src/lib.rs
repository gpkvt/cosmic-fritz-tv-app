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
                    if stride < row_bytes {
                        return Err(gst::FlowError::Error);
                    }
                    let mapped = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                    let plane = mapped.as_slice();
                    let mut pixels = Vec::with_capacity(row_bytes * height as usize);
                    for row in 0..height as usize {
                        let start = offset + row * stride;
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

    /// Read a pending GStreamer tag update (including ICY stream metadata).
    pub fn poll_metadata(&self) -> Option<(Option<String>, Option<String>)> {
        let bus = self.playbin.bus()?;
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
