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

/// Maximum start-time drift tolerated when identifying the same programme
/// across XMLTV providers and DVB EIT.
pub const EPG_DUPLICATE_START_TOLERANCE_SECONDS: i64 = 5 * 60;

fn normalized_programme_text(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Return true when two entries describe the same broadcast on the same
/// channel, allowing small schedule differences between EPG sources.
pub fn programmes_are_duplicates(left: &Programme, right: &Programme) -> bool {
    if left.channel_id != right.channel_id
        || normalized_programme_text(&left.title) != normalized_programme_text(&right.title)
        || left.start.abs_diff(right.start) > EPG_DUPLICATE_START_TOLERANCE_SECONDS as u64
    {
        return false;
    }

    let left_subtitle = left
        .subtitle
        .as_deref()
        .map(normalized_programme_text)
        .unwrap_or_default();
    let right_subtitle = right
        .subtitle
        .as_deref()
        .map(normalized_programme_text)
        .unwrap_or_default();
    if !left_subtitle.is_empty() && !right_subtitle.is_empty() && left_subtitle != right_subtitle {
        return false;
    }

    let overlap = left
        .end
        .min(right.end)
        .saturating_sub(left.start.max(right.start));
    let shorter_duration = left.duration_seconds().min(right.duration_seconds());
    shorter_duration > 0 && overlap.saturating_mul(2) >= shorter_duration
}

/// Collapse cross-source duplicates while retaining the entry with the most
/// useful programme metadata. The earliest reported start is kept on ties.
pub fn deduplicate_programmes(mut programmes: Vec<Programme>) -> Vec<Programme> {
    programmes.sort_by(|left, right| {
        left.channel_id
            .cmp(&right.channel_id)
            .then(left.start.cmp(&right.start))
    });

    let mut unique: Vec<Programme> = Vec::with_capacity(programmes.len());
    for programme in programmes {
        if let Some(existing) = unique
            .iter_mut()
            .find(|existing| programmes_are_duplicates(existing, &programme))
        {
            let metadata_score = |entry: &Programme| {
                (entry
                    .subtitle
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty()) as usize)
                    + (entry
                        .description
                        .as_deref()
                        .is_some_and(|value| !value.trim().is_empty())
                        as usize)
                        * 2
                    + (entry
                        .category
                        .as_deref()
                        .is_some_and(|value| !value.trim().is_empty())
                        as usize)
            };
            if metadata_score(&programme) > metadata_score(existing) {
                *existing = programme;
            }
        } else {
            unique.push(programme);
        }
    }
    unique.sort_by_key(|programme| programme.start);
    unique
}

/// In-memory EPG index. Persistence and XMLTV/DVB ingestion live in separate layers.
#[derive(Debug, Default, Clone)]
pub struct EpgGuide {
    by_channel: HashMap<String, Vec<Programme>>,
}

impl EpgGuide {
    pub fn insert(&mut self, programme: Programme) {
        let entries = self
            .by_channel
            .entry(programme.channel_id.clone())
            .or_default();
        if let Some(existing) = entries.iter_mut().find(|p| p.id == programme.id) {
            *existing = programme;
        } else {
            entries.push(programme);
        }
        let deduplicated = deduplicate_programmes(std::mem::take(entries));
        *entries = deduplicated;
    }

    pub fn now(&self, channel_id: &str, timestamp: i64) -> Option<&Programme> {
        self.by_channel
            .get(channel_id)?
            .iter()
            .find(|p| p.contains(timestamp))
    }

    pub fn next(&self, channel_id: &str, timestamp: i64) -> Option<&Programme> {
        self.by_channel
            .get(channel_id)?
            .iter()
            .find(|p| p.start >= timestamp)
    }

    pub fn search(&self, query: &str) -> Vec<&Programme> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        self.by_channel
            .values()
            .flatten()
            .filter(|p| {
                p.title.to_lowercase().contains(&query)
                    || p.subtitle
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(&query))
                    || p.description
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(&query))
            })
            .collect()
    }

    pub fn channel_programmes(&self, channel_id: &str) -> &[Programme] {
        self.by_channel
            .get(channel_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn programme(id: &str, start: i64, end: i64, title: &str) -> Programme {
        Programme {
            id: id.into(),
            channel_id: "news".into(),
            title: title.into(),
            subtitle: None,
            description: None,
            category: None,
            start,
            end,
        }
    }

    #[test]
    fn resolves_now_next_and_search() {
        let mut guide = EpgGuide::default();
        guide.insert(programme("2", 200, 300, "Evening News"));
        guide.insert(programme("1", 100, 200, "Morning News"));
        assert_eq!(guide.now("news", 250).unwrap().id, "2");
        assert_eq!(guide.next("news", 150).unwrap().id, "2");
        assert_eq!(guide.search("evening").len(), 1);
    }

    #[test]
    fn filters_same_programme_with_small_start_time_drift() {
        let first = programme("xmltv", 10_000, 13_600, "Evening News");
        let mut second = programme("eit", 10_240, 13_840, " evening-news ");
        second.description = Some("Full programme description".into());

        let filtered = deduplicate_programmes(vec![first, second]);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "eit");
        assert_eq!(
            filtered[0].description.as_deref(),
            Some("Full programme description")
        );
    }

    #[test]
    fn does_not_merge_different_channels_or_distinct_episode_subtitles() {
        let first = programme("one", 10_000, 13_600, "Drama");
        let mut other_channel = programme("two", 10_120, 13_720, "Drama");
        other_channel.channel_id = "another-channel".into();
        let mut other_episode = programme("three", 10_120, 13_720, "Drama");
        other_episode.subtitle = Some("Episode 2".into());
        let mut first_episode = first.clone();
        first_episode.subtitle = Some("Episode 1".into());

        assert!(!programmes_are_duplicates(&first, &other_channel));
        assert!(!programmes_are_duplicates(&first_episode, &other_episode));
        assert_eq!(
            deduplicate_programmes(vec![first_episode, other_episode, other_channel]).len(),
            3
        );
    }

    #[test]
    fn does_not_merge_same_title_when_start_times_are_too_far_apart() {
        let first = programme("one", 10_000, 13_600, "News");
        let second = programme("two", 10_301, 13_901, "News");
        assert!(!programmes_are_duplicates(&first, &second));
        assert_eq!(deduplicate_programmes(vec![first, second]).len(), 2);
    }

    #[test]
    fn programme_end_is_exclusive() {
        assert!(!programme("1", 100, 200, "Test").contains(200));
    }
}
