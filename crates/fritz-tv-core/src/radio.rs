use url::Url;

/// Network-radio source type. This is descriptive metadata only; no RF receiver is involved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RadioSource {
    Internet,
    FritzBoxDvbC,
}

/// Station and stream metadata presented in a modern digital-radio display.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RadioServiceMetadata {
    pub station: Option<String>,
    pub service_name: Option<String>,
    pub description: Option<String>,
    pub genre: Option<String>,
    pub bitrate_kbps: Option<u16>,
    pub audio_format: Option<String>,
    pub stereo: Option<bool>,
    pub slideshow: Option<Url>,
}

/// Live metadata for the selected radio station. Track metadata comes from the
/// stream; programme information comes from EPG/XMLTV when available.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RadioNowPlaying {
    pub station: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub artwork: Option<Url>,
    pub programme: Option<String>,
    pub programme_description: Option<String>,
    pub next_programme: Option<String>,
    pub next_programme_start: Option<i64>,
    pub source_label: Option<String>,
    pub service: Option<RadioServiceMetadata>,
}
