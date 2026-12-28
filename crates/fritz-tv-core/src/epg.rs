use std::collections::HashMap;

/// One programme entry from DVB EIT or an XMLTV feed.
/// Timestamps are Unix seconds in UTC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Programme {
    pub id: String,
    pub channel_id: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub description: Option<String>,
    pub category: Option<String>,
    pub start: i64,
    pub end: i64,
}

impl Programme {
    pub fn contains(&self, timestamp: i64) -> bool {
        self.start <= timestamp && timestamp < self.end
    }

    pub fn duration_seconds(&self) -> i64 {
        self.end.saturating_sub(self.start).max(0)
    }
}

/// In-memory EPG index. Persistence and XMLTV/DVB ingestion live in separate layers.
#[derive(Debug, Default, Clone)]
pub struct EpgGuide {
    by_channel: HashMap<String, Vec<Programme>>,
}

impl EpgGuide {
    pub fn insert(&mut self, programme: Programme) {
        let entries = self.by_channel.entry(programme.channel_id.clone()).or_default();
        if let Some(existing) = entries.iter_mut().find(|p| p.id == programme.id) {
            *existing = programme;
        } else {
            entries.push(programme);
        }
        entries.sort_by_key(|p| p.start);
    }

    pub fn now(&self, channel_id: &str, timestamp: i64) -> Option<&Programme> {
        self.by_channel.get(channel_id)?.iter().find(|p| p.contains(timestamp))
    }

    pub fn next(&self, channel_id: &str, timestamp: i64) -> Option<&Programme> {
        self.by_channel.get(channel_id)?.iter().find(|p| p.start >= timestamp)
    }

    pub fn search(&self, query: &str) -> Vec<&Programme> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        self.by_channel.values().flatten()
            .filter(|p| p.title.to_lowercase().contains(&query)
                || p.subtitle.as_deref().is_some_and(|s| s.to_lowercase().contains(&query))
                || p.description.as_deref().is_some_and(|s| s.to_lowercase().contains(&query)))
            .collect()
    }

    pub fn channel_programmes(&self, channel_id: &str) -> &[Programme] {
        self.by_channel.get(channel_id).map(Vec::as_slice).unwrap_or(&[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn programme(id: &str, start: i64, end: i64, title: &str) -> Programme {
        Programme {
            id: id.into(), channel_id: "news".into(), title: title.into(),
            subtitle: None, description: None, category: None, start, end,
        }
    }

    #[test]
    fn resolves_now_next_and_search() {
        let mut guide = EpgGuide::default();
        guide.insert(programme("2", 200, 300, "Evening News"));
        guide.insert(programme("1", 100, 200, "Morning News"));
        assert_eq!(guide.now("news", 250).unwrap().id, "2");
        assert_eq!(guide.next("news", 150).unwrap().id, "1");
        assert_eq!(guide.search("evening").len(), 1);
    }

    #[test]
    fn programme_end_is_exclusive() {
        assert!(!programme("1", 100, 200, "Test").contains(200));
    }
}
