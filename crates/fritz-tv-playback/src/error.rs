use thiserror::Error;

#[derive(Debug, Error)]
pub enum PlaybackError {
    #[cfg(feature = "gstreamer")]
    #[error("GStreamer initialization failed: {0}")]
    Init(#[from] gstreamer::glib::Error),
    #[cfg(feature = "gstreamer")]
    #[error("GStreamer element creation failed: {0}")]
    Element(#[from] gstreamer::glib::BoolError),
    #[cfg(feature = "gstreamer")]
    #[error("GStreamer state change failed: {0}")]
    State(#[from] gstreamer::StateChangeError),
    #[error("invalid stream URL: {0}")]
    InvalidUri(String),
    #[error("GStreamer transport-stream pipeline failed: {0}")]
    Pipeline(String),
    #[error("MPEG transport-stream input failed: {0}")]
    Stream(String),
    #[error("libVLC playback failed: {0}")]
    Vlc(String),
    #[error("playback backend is not available in this build: {0}")]
    BackendUnavailable(&'static str),
}
