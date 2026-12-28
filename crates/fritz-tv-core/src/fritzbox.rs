use url::Url;
use thiserror::Error;

/// The three M3U catalogues exposed by FRITZ!Box Cable firmware.
#[derive(Debug, Clone)]
pub struct FritzBoxEndpoints {
    pub base: Url,
}

impl FritzBoxEndpoints {
    pub fn new(base: Url) -> Result<Self, FritzBoxError> {
        if !matches!(base.scheme(), "http" | "https") || base.host_str().is_none() {
            return Err(FritzBoxError::InvalidBase);
        }
        Ok(Self { base })
    }

    pub fn tv_hd(&self) -> Url { self.base.join("/dvb/m3u/tvhd.m3u").expect("fixed relative URL") }
    pub fn tv_sd(&self) -> Url { self.base.join("/dvb/m3u/tvsd.m3u").expect("fixed relative URL") }
    pub fn radio(&self) -> Url { self.base.join("/dvb/m3u/radio.m3u").expect("fixed relative URL") }

    pub fn all(&self) -> [Url; 3] { [self.tv_hd(), self.tv_sd(), self.radio()] }
}

#[derive(Debug, Clone, Default)]
pub struct FritzBoxCatalogue {
    pub device_name: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<Url>,
    pub tv_hd_url: Option<Url>,
    pub tv_sd_url: Option<Url>,
    pub radio_url: Option<Url>,
    pub channels_imported: usize,
}

#[derive(Debug, Error)]
pub enum FritzBoxError {
    #[error("invalid FRITZ!Box base URL")]
    InvalidBase,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_documented_cable_playlist_urls() {
        let endpoints = FritzBoxEndpoints::new(Url::parse("http://192.168.42.1/").unwrap()).unwrap();
        assert_eq!(endpoints.tv_hd().path(), "/dvb/m3u/tvhd.m3u");
        assert_eq!(endpoints.tv_sd().path(), "/dvb/m3u/tvsd.m3u");
        assert_eq!(endpoints.radio().path(), "/dvb/m3u/radio.m3u");
    }
}
