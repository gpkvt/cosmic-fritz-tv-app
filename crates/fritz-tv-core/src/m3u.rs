use std::collections::BTreeMap;
use thiserror::Error;
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelKind {
    Tv,
    Radio,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Channel {
    pub name: String,
    pub url: Url,
    pub kind: ChannelKind,
    pub group: Option<String>,
    pub logo: Option<Url>,
    pub tvg_id: Option<String>,
    pub attributes: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Playlist {
    pub channels: Vec<Channel>,
}

#[derive(Debug, Error)]
pub enum PlaylistError {
    #[error("playlist is empty")]
    Empty,
    #[error("invalid stream URL on line {line}: {value}")]
    InvalidUrl { line: usize, value: String },
}

impl Playlist {
    pub fn parse(input: &str) -> Result<Self, PlaylistError> {
        let mut channels = Vec::new();
        let mut pending: Option<(String, BTreeMap<String, String>)> = None;

        for (index, raw) in input.lines().enumerate() {
            let line_no = index + 1;
            let line = raw.trim().trim_start_matches('\u{feff}');
            if line.is_empty() || line.eq_ignore_ascii_case("#EXTM3U") {
                continue;
            }

            if let Some(rest) = line.strip_prefix("#EXTINF:") {
                let (meta, name) = rest.split_once(',').unwrap_or((rest, ""));
                pending = Some((name.trim().to_owned(), parse_attributes(meta)));
                continue;
            }

            if line.starts_with('#') {
                // Other standard M3U directives are metadata, not stream URLs.
                continue;
            }

            let url = Url::parse(line).map_err(|_| PlaylistError::InvalidUrl {
                line: line_no,
                value: line.to_owned(),
            })?;

            let (name, attrs) = pending.take().unwrap_or_else(|| {
                (url.host_str().unwrap_or("Unnamed channel").to_owned(), BTreeMap::new())
            });

            let group = attrs.get("group-title").cloned();
            let kind = classify(&attrs, group.as_deref(), &url);
            let logo = attrs.get("tvg-logo").and_then(|v| Url::parse(v).ok());
            let tvg_id = attrs.get("tvg-id").cloned();

            channels.push(Channel {
                name: if name.is_empty() { "Unnamed channel".into() } else { name },
                url,
                kind,
                group,
                logo,
                tvg_id,
                attributes: attrs,
            });
        }

        if channels.is_empty() {
            return Err(PlaylistError::Empty);
        }
        Ok(Self { channels })
    }

    pub fn tv(&self) -> impl Iterator<Item = &Channel> {
        self.channels.iter().filter(|c| c.kind == ChannelKind::Tv)
    }

    pub fn radio(&self) -> impl Iterator<Item = &Channel> {
        self.channels.iter().filter(|c| c.kind == ChannelKind::Radio)
    }
}

fn classify(attrs: &BTreeMap<String, String>, group: Option<&str>, url: &Url) -> ChannelKind {
    let haystack = format!(
        "{} {} {}",
        attrs.get("radio").map(String::as_str).unwrap_or(""),
        group.unwrap_or(""),
        attrs.get("tvg-type").map(String::as_str).unwrap_or("")
    ).to_ascii_lowercase();

    if haystack.contains("radio")
        || url.path().to_ascii_lowercase().contains("radio")
        || url.path().to_ascii_lowercase().ends_with(".mp3")
        || url.path().to_ascii_lowercase().ends_with(".aac")
    {
        ChannelKind::Radio
    } else {
        ChannelKind::Tv
    }
}

fn parse_attributes(meta: &str) -> BTreeMap<String, String> {
    let mut result = BTreeMap::new();
    let mut chars = meta.chars().peekable();

    // Skip EXTINF duration; parse key="value" pairs without splitting quoted spaces.
    while let Some(ch) = chars.next() {
        if ch.is_whitespace() || ch == '-' || ch.is_ascii_digit() || ch == '.' {
            continue;
        }

        let mut key = String::new();
        key.push(ch);
        while let Some(&next) = chars.peek() {
            if next == '=' || next.is_whitespace() {
                break;
            }
            key.push(chars.next().unwrap());
        }
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        if chars.next() != Some('=') {
            continue;
        }
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }

        let value = if chars.peek() == Some(&'"') {
            chars.next();
            let mut value = String::new();
            while let Some(next) = chars.next() {
                if next == '"' { break; }
                value.push(next);
            }
            value
        } else {
            let mut value = String::new();
            while let Some(&next) = chars.peek() {
                if next.is_whitespace() { break; }
                value.push(chars.next().unwrap());
            }
            value
        };
        result.insert(key, value);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_extended_m3u_metadata_and_satip_url() {
        let input = r#"#EXTM3U
#EXTINF:-1 tvg-id="news.nl" tvg-logo="https://example.com/logo.png" group-title="News",Example News HD
rtsp://192.168.42.1:554/?src=1&freq=240&msys= dvbc
#EXTINF:-1 group-title="Radio",Example Radio
https://example.com/live.mp3
"#;
        let list = Playlist::parse(input).unwrap();
        assert_eq!(list.channels.len(), 2);
        assert_eq!(list.channels[0].name, "Example News HD");
        assert_eq!(list.channels[0].tvg_id.as_deref(), Some("news.nl"));
        assert_eq!(list.channels[0].kind, ChannelKind::Tv);
        assert_eq!(list.channels[1].kind, ChannelKind::Radio);
    }

    #[test]
    fn parses_attributes_with_spaces() {
        let attrs = parse_attributes(r#"-1 tvg-name="News One" group-title="Local News""#);
        assert_eq!(attrs.get("tvg-name").map(String::as_str), Some("News One"));
        assert_eq!(attrs.get("group-title").map(String::as_str), Some("Local News"));
    }
}
