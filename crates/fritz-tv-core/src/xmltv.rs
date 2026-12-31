use crate::Programme;
use chrono::{DateTime, NaiveDateTime, Utc};
use roxmltree::Document;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmltvChannel {
    pub id: String,
    pub display_name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct XmltvGuide {
    pub channels: Vec<XmltvChannel>,
    pub programmes: Vec<Programme>,
}

#[derive(Debug, Error)]
pub enum XmltvError {
    #[error("invalid XMLTV document: {0}")]
    Xml(#[from] roxmltree::Error),
    #[error("XMLTV contains no valid programme entries")]
    NoProgrammes,
}

impl XmltvGuide {
    pub fn parse(input: &str) -> Result<Self, XmltvError> {
        let doc = Document::parse(input)?;
        let channels = doc
            .descendants()
            .filter(|n| n.has_tag_name("channel"))
            .filter_map(|n| {
                let id = n.attribute("id")?.trim();
                if id.is_empty() {
                    return None;
                }
                let display_name = n
                    .children()
                    .find(|c| c.has_tag_name("display-name"))
                    .and_then(|c| c.text())
                    .unwrap_or(id)
                    .trim()
                    .to_owned();
                Some(XmltvChannel {
                    id: id.to_owned(),
                    display_name,
                })
            })
            .collect::<Vec<_>>();
        let mut programmes = Vec::new();
        for n in doc.descendants().filter(|n| n.has_tag_name("programme")) {
            let channel_id = n.attribute("channel").unwrap_or("").trim();
            let start = n.attribute("start").and_then(parse_time);
            let end = n.attribute("stop").and_then(parse_time);
            let title = text_child(n, "title").unwrap_or_default();
            let (Some(start), Some(end)) = (start, end) else {
                continue;
            };
            if channel_id.is_empty() || title.is_empty() || end <= start {
                continue;
            }
            programmes.push(Programme {
                id: format!("{channel_id}:{start}:{title}"),
                channel_id: channel_id.to_owned(),
                title,
                subtitle: text_child(n, "sub-title"),
                description: text_child(n, "desc"),
                category: text_child(n, "category"),
                start,
                end,
            });
        }
        if programmes.is_empty() {
            return Err(XmltvError::NoProgrammes);
        }
        Ok(Self {
            channels,
            programmes,
        })
    }
}

fn text_child(node: roxmltree::Node<'_, '_>, name: &str) -> Option<String> {
    node.children()
        .find(|c| c.has_tag_name(name))
        .and_then(|c| c.text())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_time(value: &str) -> Option<i64> {
    let value = value.trim();
    for format in ["%Y%m%d%H%M%S %z", "%Y%m%d%H%M %z"] {
        if let Ok(dt) = DateTime::parse_from_str(value, format) {
            return Some(dt.with_timezone(&Utc).timestamp());
        }
    }
    NaiveDateTime::parse_from_str(value, "%Y%m%d%H%M%S")
        .ok()
        .or_else(|| NaiveDateTime::parse_from_str(value, "%Y%m%d%H%M").ok())
        .map(|dt| dt.and_utc().timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_xmltv_and_converts_timezone_to_utc() {
        let xml = r#"<tv><channel id="news"><display-name>News HD</display-name></channel>
          <programme channel="news" start="20261228180000 +0100" stop="20261228190000 +0100">
            <title>Evening News</title><sub-title>Headlines</sub-title><desc>Daily news</desc><category>News</category>
          </programme></tv>"#;
        let guide = XmltvGuide::parse(xml).unwrap();
        assert_eq!(guide.channels[0].display_name, "News HD");
        assert_eq!(guide.programmes[0].title, "Evening News");
        assert_eq!(guide.programmes[0].subtitle.as_deref(), Some("Headlines"));
        assert_eq!(guide.programmes[0].end - guide.programmes[0].start, 3600);
    }
    #[test]
    fn rejects_empty_guide() {
        assert!(XmltvGuide::parse("<tv/>").is_err());
    }
}
