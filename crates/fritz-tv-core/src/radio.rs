use url::Url;

/// Origin of a radio service. DAB+ requires a compatible RF receiver; IP radio
/// and hybrid stations use network streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RadioSource {
    Internet,
    FritzBoxDvbC,
    DabPlus { ensemble_id: Option<String>, service_id: Option<String> },
}

/// A Dynamic Label Plus item tagged by the DAB+ PAD stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DabPlusDynamicLabel {
    pub content_type: String,
    pub text: String,
    pub start: Option<u8>,
    pub length: Option<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DabPlusMetadata {
    pub ensemble_label: Option<String>,
    pub service_label: Option<String>,
    pub service_id: Option<String>,
    pub ensemble_id: Option<String>,
    pub programme_type: Option<String>,
    pub dynamic_label: Option<String>,
    pub dynamic_label_plus: Vec<DabPlusDynamicLabel>,
    pub bitrate_kbps: Option<u16>,
    pub stereo: Option<bool>,
    pub signal_strength_percent: Option<u8>,
    pub slideshow: Option<Url>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RadioNowPlaying {
    pub station: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub artwork: Option<Url>,
    pub programme: Option<String>,
    pub source_label: Option<String>,
    pub dab: Option<DabPlusMetadata>,
}
