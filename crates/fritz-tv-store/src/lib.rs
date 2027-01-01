use fritz_tv_core::{Channel, Playlist, Programme};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use thiserror::Error;
use url::Url;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("could not encode channel metadata: {0}")]
    Metadata(#[from] serde_json::Error),
    #[error("invalid stored channel URL: {0}")]
    Url(#[from] url::ParseError),
    #[error("invalid saved layout: {0}")]
    InvalidLayout(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingRule {
    /// Stable original EPG title used as the rule's database identity.
    pub channel_id: String,
    pub title: String,
    /// User-editable title used for future EPG matching.
    pub search_title: String,
    /// Monday = 0 through Sunday = 6; None records every weekday.
    pub weekday: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledRecording {
    pub programme_id: String,
    pub channel_id: String,
    pub title: String,
    pub raw_url: String,
    pub starts_at: i64,
    pub ends_at: i64,
    pub pre_roll_seconds: i64,
    pub post_roll_seconds: i64,
    pub status: String,
    pub recording_path: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedLayout {
    pub id: i64,
    pub name: String,
    /// Versioned JSON owned by the application layer; the store preserves it verbatim.
    pub layout_json: String,
    pub updated_at: i64,
}

/// Version 1 of the persisted 1–4 channel multiview layout format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiViewLayout {
    pub channel_ids: Vec<String>,
}

impl MultiViewLayout {
    pub const VERSION: u64 = 1;
    pub const MAX_CHANNELS: usize = 4;

    pub fn new(channel_ids: Vec<String>) -> Result<Self, StoreError> {
        if channel_ids.is_empty()
            || channel_ids.len() > Self::MAX_CHANNELS
            || channel_ids.iter().any(|id| id.trim().is_empty())
        {
            return Err(StoreError::InvalidLayout(
                "a multiview layout must contain one to four non-empty channel IDs".into(),
            ));
        }
        let mut unique = std::collections::HashSet::with_capacity(channel_ids.len());
        if channel_ids.iter().any(|id| !unique.insert(id)) {
            return Err(StoreError::InvalidLayout(
                "a channel may appear only once in a multiview layout".into(),
            ));
        }
        Ok(Self { channel_ids })
    }

    fn to_json(&self) -> Result<String, StoreError> {
        Ok(serde_json::json!({
            "version": Self::VERSION,
            "channel_ids": &self.channel_ids,
        }).to_string())
    }

    fn from_json(json: &str) -> Result<Self, StoreError> {
        let value: serde_json::Value = serde_json::from_str(json)?;
        if value.get("version").and_then(serde_json::Value::as_u64) != Some(Self::VERSION) {
            return Err(StoreError::InvalidLayout("unsupported multiview layout version".into()));
        }
        let channel_ids = value
            .get("channel_ids")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| StoreError::InvalidLayout("missing channel_ids array".into()))?
            .iter()
            .map(|value| {
                value.as_str().map(str::to_owned).ok_or_else(|| {
                    StoreError::InvalidLayout("channel IDs must be strings".into())
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Self::new(channel_ids)
    }
}

pub struct Store {
    connection: Connection,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let store = Self {
            connection: Connection::open(path)?,
        };
        store.initialize()?;
        Ok(store)
    }

    pub fn in_memory() -> Result<Self, StoreError> {
        let store = Self {
            connection: Connection::open_in_memory()?,
        };
        store.initialize()?;
        Ok(store)
    }

    fn initialize(&self) -> Result<(), StoreError> {
        self.connection.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS playlists (
                 id INTEGER PRIMARY KEY,
                 source TEXT NOT NULL UNIQUE,
                 imported_at INTEGER NOT NULL DEFAULT (unixepoch())
             );
             CREATE TABLE IF NOT EXISTS channels (
                 id INTEGER PRIMARY KEY,
                 playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
                 position INTEGER NOT NULL,
                 name TEXT NOT NULL,
                 url TEXT NOT NULL,
                 kind TEXT NOT NULL CHECK(kind = 'tv'),
                 group_name TEXT,
                 logo TEXT,
                 tvg_id TEXT,
                 attributes_json TEXT NOT NULL DEFAULT '{}',
                 options_json TEXT NOT NULL DEFAULT '{}',
                 UNIQUE(playlist_id, position)
             );
             CREATE INDEX IF NOT EXISTS channels_tvg_id ON channels(tvg_id);
             CREATE TABLE IF NOT EXISTS programmes (
                 id TEXT PRIMARY KEY,
                 channel_id TEXT NOT NULL,
                 title TEXT NOT NULL,
                 subtitle TEXT,
                 description TEXT,
                 category TEXT,
                 starts_at INTEGER NOT NULL,
                 ends_at INTEGER NOT NULL,
                 CHECK(ends_at > starts_at)
             );
             CREATE INDEX IF NOT EXISTS programmes_channel_time
                 ON programmes(channel_id, starts_at, ends_at);
             CREATE INDEX IF NOT EXISTS programmes_title ON programmes(title);
             CREATE TABLE IF NOT EXISTS reminders (
                 id INTEGER PRIMARY KEY,
                 programme_id TEXT NOT NULL,
                 channel_id TEXT NOT NULL,
                 notify_at INTEGER NOT NULL,
                 enabled INTEGER NOT NULL DEFAULT 1,
                 notified_at INTEGER,
                 created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                 UNIQUE(programme_id)
             );
             CREATE TABLE IF NOT EXISTS recording_rules (
                 channel_id TEXT NOT NULL,
                 title TEXT NOT NULL,
                 created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                 PRIMARY KEY(channel_id, title)
             );
             CREATE TABLE IF NOT EXISTS scheduled_recordings (
                 programme_id TEXT PRIMARY KEY,
                 channel_id TEXT NOT NULL,
                 title TEXT NOT NULL,
                 raw_url TEXT NOT NULL,
                 starts_at INTEGER NOT NULL,
                 ends_at INTEGER NOT NULL,
                 pre_roll_seconds INTEGER NOT NULL CHECK(pre_roll_seconds = 300),
                 post_roll_seconds INTEGER NOT NULL DEFAULT 600 CHECK(post_roll_seconds = 600),
                 status TEXT NOT NULL DEFAULT 'pending',
                 recording_path TEXT,
                 error TEXT,
                 created_at INTEGER NOT NULL DEFAULT (unixepoch())
             );
             CREATE INDEX IF NOT EXISTS scheduled_recordings_due ON scheduled_recordings(status, starts_at);
             CREATE TABLE IF NOT EXISTS layouts (
                 id INTEGER PRIMARY KEY,
                 name TEXT NOT NULL UNIQUE,
                 layout_json TEXT NOT NULL,
                 updated_at INTEGER NOT NULL DEFAULT (unixepoch())
             );"
        )?;
        let has_options: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('channels') WHERE name='options_json'",
            [],
            |row| row.get(0),
        )?;
        if has_options == 0 {
            self.connection.execute(
                "ALTER TABLE channels ADD COLUMN options_json TEXT NOT NULL DEFAULT '{}'",
                [],
            )?;
        }
        let has_rule_search_title: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('recording_rules') WHERE name='search_title'",
            [],
            |row| row.get(0),
        )?;
        if has_rule_search_title == 0 {
            self.connection.execute(
                "ALTER TABLE recording_rules ADD COLUMN search_title TEXT NOT NULL DEFAULT ''",
                [],
            )?;
        }
        let has_rule_weekday: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('recording_rules') WHERE name='weekday'",
            [],
            |row| row.get(0),
        )?;
        if has_rule_weekday == 0 {
            self.connection.execute(
                "ALTER TABLE recording_rules ADD COLUMN weekday INTEGER CHECK(weekday BETWEEN 0 AND 6)", []
            )?;
        }
        // Existing rules retain their exact historical title and all-days behavior.
        self.connection.execute(
            "UPDATE recording_rules SET search_title=title WHERE search_title=''",
            [],
        )?;

        let has_notified: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('reminders') WHERE name='notified_at'",
            [],
            |row| row.get(0),
        )?;
        if has_notified == 0 {
            self.connection
                .execute("ALTER TABLE reminders ADD COLUMN notified_at INTEGER", [])?;
        }
        // Programme recordings use a five-minute pre-roll and ten-minute
        // post-roll. Rebuild older tables because SQLite cannot alter an
        // existing CHECK constraint; preserve schedule state and paths while
        // migrating every stored job to the current margins.
        let schedule_sql: String = self.connection.query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='scheduled_recordings'",
            [],
            |row| row.get(0),
        )?;
        if !schedule_sql.contains("pre_roll_seconds = 300") {
            self.connection.execute_batch(
                "BEGIN IMMEDIATE;
                 ALTER TABLE scheduled_recordings RENAME TO scheduled_recordings_old;
                 CREATE TABLE scheduled_recordings (
                     programme_id TEXT PRIMARY KEY,
                     channel_id TEXT NOT NULL,
                     title TEXT NOT NULL,
                     raw_url TEXT NOT NULL,
                     starts_at INTEGER NOT NULL,
                     ends_at INTEGER NOT NULL,
                     pre_roll_seconds INTEGER NOT NULL CHECK(pre_roll_seconds = 300),
                     post_roll_seconds INTEGER NOT NULL DEFAULT 600 CHECK(post_roll_seconds = 600),
                     status TEXT NOT NULL DEFAULT 'pending',
                     recording_path TEXT,
                     error TEXT,
                     created_at INTEGER NOT NULL DEFAULT (unixepoch())
                 );
                 INSERT INTO scheduled_recordings
                     (programme_id, channel_id, title, raw_url, starts_at, ends_at,
                      pre_roll_seconds, post_roll_seconds, status, recording_path, error, created_at)
                 SELECT programme_id, channel_id, title, raw_url, starts_at, ends_at,
                        300, 600, status, recording_path, error, created_at
                 FROM scheduled_recordings_old;
                 DROP TABLE scheduled_recordings_old;
                 CREATE INDEX scheduled_recordings_due ON scheduled_recordings(status, starts_at);
                 COMMIT;"
            )?;
        }
        // Existing pending jobs are safe to update; never alter a recording
        // that has already started.
        self.connection.execute(
            "UPDATE scheduled_recordings SET pre_roll_seconds=300, post_roll_seconds=600
             WHERE status='pending'",
            [],
        )?;
        self.connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS series_recording_occurrences (
                 programme_id TEXT PRIMARY KEY,
                 rule_channel_id TEXT NOT NULL,
                 rule_title TEXT NOT NULL
             );
             INSERT OR IGNORE INTO series_recording_occurrences(programme_id, rule_channel_id, rule_title)
             SELECT s.programme_id, r.channel_id, r.title
             FROM scheduled_recordings s
             JOIN recording_rules r ON r.channel_id=s.channel_id AND lower(r.title)=lower(s.title)
             WHERE s.status='pending';"
        )?;
        Ok(())
    }

    /// Replace all channels belonging to one playlist source atomically.
    pub fn import_playlist(&mut self, source: &str, playlist: &Playlist) -> Result<(), StoreError> {
        self.import_playlist_with_clear(source, playlist, false)
    }

    /// Import a playlist, optionally replacing every previously imported channel source.
    /// The deletion and insertion happen in one transaction so a failed import cannot
    /// leave the user's channel library empty.
    pub fn import_playlist_with_clear(
        &mut self,
        source: &str,
        playlist: &Playlist,
        clear_existing: bool,
    ) -> Result<(), StoreError> {
        let tx = self.connection.transaction()?;
        if clear_existing {
            tx.execute("DELETE FROM channels", [])?;
            tx.execute("DELETE FROM playlists", [])?;
        }
        tx.execute(
            "INSERT INTO playlists(source) VALUES (?1)
             ON CONFLICT(source) DO UPDATE SET imported_at = unixepoch()",
            [source],
        )?;
        let playlist_id: i64 = tx.query_row(
            "SELECT id FROM playlists WHERE source = ?1",
            [source],
            |row| row.get(0),
        )?;
        tx.execute("DELETE FROM channels WHERE playlist_id = ?1", [playlist_id])?;

        {
            let mut insert = tx.prepare(
                "INSERT INTO channels
                 (playlist_id, position, name, url, kind, group_name, logo, tvg_id, attributes_json, options_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"
            )?;
            for (position, channel) in playlist.channels.iter().enumerate() {
                insert.execute(params![
                    playlist_id,
                    position as i64,
                    channel.name,
                    channel.url.as_str(),
                    "tv",
                    channel.group,
                    channel.logo.as_ref().map(|u| u.as_str()),
                    channel.tvg_id,
                    serde_json::to_string(&channel.attributes)?,
                    serde_json::to_string(&channel.options)?
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Remove all imported channel sources and their channels.
    pub fn clear_channel_imports(&mut self) -> Result<(), StoreError> {
        let tx = self.connection.transaction()?;
        tx.execute("DELETE FROM channels", [])?;
        tx.execute("DELETE FROM playlists", [])?;
        tx.commit()?;
        Ok(())
    }

    /// Load the persisted channel library in playlist order.
    pub fn load_channels(&self) -> Result<Vec<Channel>, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT name, url, group_name, logo, tvg_id, attributes_json, options_json
             FROM channels WHERE kind = 'tv' ORDER BY playlist_id, position",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        rows.into_iter()
            .map(
                |(name, raw_url, group, logo, tvg_id, attributes, options)| {
                    Ok(Channel {
                        name,
                        url: Url::parse(&raw_url)?,
                        group,
                        logo: logo.map(|value| Url::parse(&value)).transpose()?,
                        tvg_id,
                        attributes: serde_json::from_str(&attributes)?,
                        options: serde_json::from_str(&options)?,
                    })
                },
            )
            .collect()
    }

    pub fn channel_count(&self) -> Result<u64, StoreError> {
        let count: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM channels WHERE kind = 'tv'",
            [],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as u64)
    }

    /// Store programmes within the rolling EPG window: 4 hours of history
    /// through 24 hours ahead. A programme already in progress is retained.
    pub fn upsert_programme(&self, programme: &Programme) -> Result<(), StoreError> {
        let now = now_unix();
        let past_cutoff = now.saturating_sub(4 * 60 * 60);
        let future_cutoff = now.saturating_add(24 * 60 * 60);
        if programme.end <= past_cutoff || programme.start > future_cutoff {
            return Ok(());
        }
        self.connection.execute(
            "INSERT INTO programmes
             (id, channel_id, title, subtitle, description, category, starts_at, ends_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET channel_id=excluded.channel_id,
               title=excluded.title, subtitle=excluded.subtitle, description=excluded.description,
               category=excluded.category, starts_at=excluded.starts_at, ends_at=excluded.ends_at
             WHERE programmes.channel_id IS NOT excluded.channel_id OR programmes.title IS NOT excluded.title
                OR programmes.subtitle IS NOT excluded.subtitle OR programmes.description IS NOT excluded.description
                OR programmes.category IS NOT excluded.category OR programmes.starts_at IS NOT excluded.starts_at
                OR programmes.ends_at IS NOT excluded.ends_at",
            params![programme.id, programme.channel_id, programme.title, programme.subtitle,
                programme.description, programme.category, programme.start, programme.end],
        )?;
        Ok(())
    }

    /// Replace an XMLTV entry for the same channel and time slot.
    /// This also removes stale mojibake rows left by earlier imports where the
    /// old title was part of the generated programme ID.
    pub fn replace_xmltv_programme(&self, programme: &Programme) -> Result<(), StoreError> {
        let now = now_unix();
        let past_cutoff = now.saturating_sub(4 * 60 * 60);
        let future_cutoff = now.saturating_add(24 * 60 * 60);
        if programme.end <= past_cutoff || programme.start > future_cutoff {
            return Ok(());
        }
        self.connection.execute(
            "UPDATE OR IGNORE reminders SET programme_id=?1
             WHERE programme_id IN (
                 SELECT id FROM programmes
                 WHERE channel_id=?2 AND starts_at=?3 AND ends_at=?4 AND id<>?1
             )",
            params![
                programme.id,
                programme.channel_id,
                programme.start,
                programme.end
            ],
        )?;
        self.connection.execute(
            "DELETE FROM reminders WHERE programme_id IN (
                 SELECT id FROM programmes
                 WHERE channel_id=?1 AND starts_at=?2 AND ends_at=?3 AND id<>?4
             )",
            params![
                programme.channel_id,
                programme.start,
                programme.end,
                programme.id
            ],
        )?;
        self.connection.execute(
            "DELETE FROM programmes
             WHERE channel_id=?1 AND starts_at=?2 AND ends_at=?3 AND id<>?4",
            params![
                programme.channel_id,
                programme.start,
                programme.end,
                programme.id
            ],
        )?;
        self.upsert_programme(programme)
    }

    pub fn programme_now(
        &self,
        channel_id: &str,
        timestamp: i64,
    ) -> Result<Option<Programme>, StoreError> {
        self.connection
            .query_row(
                "SELECT id, channel_id, title, subtitle, description, category, starts_at, ends_at
             FROM programmes WHERE channel_id=?1 AND starts_at<=?2 AND ends_at>?2
             ORDER BY starts_at LIMIT 1",
                params![channel_id, timestamp],
                programme_from_row,
            )
            .optional()
            .map_err(StoreError::from)
    }

    pub fn set_reminder(
        &self,
        programme_id: &str,
        channel_id: &str,
        notify_at: i64,
    ) -> Result<(), StoreError> {
        self.connection.execute(
            "INSERT INTO reminders(programme_id, channel_id, notify_at, enabled)
             VALUES (?1, ?2, ?3, 1)
             ON CONFLICT(programme_id) DO UPDATE SET
               channel_id=excluded.channel_id, notify_at=excluded.notify_at, enabled=1, notified_at=NULL",
            params![programme_id, channel_id, notify_at],
        )?;
        Ok(())
    }

    /// Keep programmes from the previous 4 hours through the next 24 hours,
    /// with a hard cap of 2,500 entries. Running programmes remain available.
    pub fn prune_programmes(&self, now: i64) -> Result<(), StoreError> {
        let past_cutoff = now.saturating_sub(4 * 60 * 60);
        let future_cutoff = now.saturating_add(24 * 60 * 60);
        self.connection.execute(
            "DELETE FROM programmes WHERE ends_at <= ?1 OR starts_at > ?2",
            params![past_cutoff, future_cutoff],
        )?;
        self.connection.execute(
            "DELETE FROM programmes
             WHERE id NOT IN (
                 SELECT id FROM programmes
                 ORDER BY starts_at ASC, id
                 LIMIT 5000
             )",
            [],
        )?;
        self.connection.execute(
            "DELETE FROM reminders
             WHERE programme_id NOT IN (SELECT id FROM programmes)",
            [],
        )?;
        Ok(())
    }

    pub fn load_programmes(&self) -> Result<Vec<Programme>, StoreError> {
        self.prune_programmes(now_unix())?;
        let mut statement = self.connection.prepare(
            "SELECT id, channel_id, title, subtitle, description, category, starts_at, ends_at FROM programmes ORDER BY starts_at"
        )?;
        let rows = statement.query_map([], programme_from_row)?;
        let programmes = rows.collect::<Result<Vec<_>, _>>()?;
        drop(statement);

        let unique = fritz_tv_core::deduplicate_programmes(programmes.clone());
        let retained_ids: std::collections::HashSet<&str> = unique
            .iter()
            .map(|programme| programme.id.as_str())
            .collect();
        for duplicate in programmes
            .iter()
            .filter(|programme| !retained_ids.contains(programme.id.as_str()))
        {
            if let Some(replacement) = unique
                .iter()
                .find(|candidate| fritz_tv_core::programmes_are_duplicates(candidate, duplicate))
            {
                // Preserve an existing reminder when duplicate provider rows
                // collapse to the same broadcast.
                self.connection.execute(
                    "UPDATE OR IGNORE reminders SET programme_id=?1 WHERE programme_id=?2",
                    params![replacement.id, duplicate.id],
                )?;
            }
            self.connection.execute(
                "DELETE FROM reminders WHERE programme_id=?1",
                [&duplicate.id],
            )?;
            self.connection
                .execute("DELETE FROM programmes WHERE id=?1", [&duplicate.id])?;
        }
        Ok(unique)
    }

    pub fn schedule_recording(&self, job: &ScheduledRecording) -> Result<(), StoreError> {
        self.connection.execute(
            "INSERT INTO scheduled_recordings (programme_id, channel_id, title, raw_url, starts_at, ends_at, pre_roll_seconds, post_roll_seconds, status, recording_path, error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', NULL, NULL)
             ON CONFLICT(programme_id) DO UPDATE SET channel_id=excluded.channel_id, title=excluded.title,
               raw_url=excluded.raw_url, starts_at=excluded.starts_at, ends_at=excluded.ends_at,
               pre_roll_seconds=excluded.pre_roll_seconds, post_roll_seconds=excluded.post_roll_seconds,
               status='pending', recording_path=NULL, error=NULL",
            params![job.programme_id, job.channel_id, job.title, job.raw_url, job.starts_at, job.ends_at,
                job.pre_roll_seconds, job.post_roll_seconds],
        )?;
        Ok(())
    }

    /// Insert a series-rule occurrence only when it has not already been
    /// scheduled. Repeated EPG refreshes must never reset a recording that is
    /// already starting, recording, completed, failed, or missed.
    pub fn schedule_recording_if_absent(
        &self,
        job: &ScheduledRecording,
    ) -> Result<bool, StoreError> {
        Ok(self.connection.execute(
            "INSERT OR IGNORE INTO scheduled_recordings
             (programme_id, channel_id, title, raw_url, starts_at, ends_at,
              pre_roll_seconds, post_roll_seconds, status, recording_path, error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', NULL, NULL)",
            params![
                job.programme_id,
                job.channel_id,
                job.title,
                job.raw_url,
                job.starts_at,
                job.ends_at,
                job.pre_roll_seconds,
                job.post_roll_seconds
            ],
        )? > 0)
    }

    /// Insert a series occurrence and retain its rule identity so rule edits can
    /// safely remove only pending jobs created by that rule (never one-off jobs).
    pub fn schedule_series_recording_if_absent(
        &self,
        job: &ScheduledRecording,
        rule_channel_id: &str,
        rule_title: &str,
    ) -> Result<bool, StoreError> {
        let tx = self.connection.unchecked_transaction()?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO scheduled_recordings
             (programme_id, channel_id, title, raw_url, starts_at, ends_at,
              pre_roll_seconds, post_roll_seconds, status, recording_path, error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', NULL, NULL)",
            params![
                job.programme_id,
                job.channel_id,
                job.title,
                job.raw_url,
                job.starts_at,
                job.ends_at,
                job.pre_roll_seconds,
                job.post_roll_seconds
            ],
        )? > 0;
        if inserted {
            tx.execute(
                "INSERT OR IGNORE INTO series_recording_occurrences(programme_id, rule_channel_id, rule_title)
                 VALUES (?1, ?2, ?3)",
                params![job.programme_id, rule_channel_id, rule_title],
            )?;
        }
        tx.commit()?;
        Ok(inserted)
    }

    /// Remove future pending occurrences owned by one rule. Active and terminal
    /// recordings, as well as unrelated one-off schedules, remain untouched.
    pub fn clear_pending_series_occurrences(
        &self,
        rule_channel_id: &str,
        rule_title: &str,
    ) -> Result<usize, StoreError> {
        let tx = self.connection.unchecked_transaction()?;
        let removed = tx.execute(
            "DELETE FROM scheduled_recordings
             WHERE status='pending' AND programme_id IN (
                 SELECT programme_id FROM series_recording_occurrences
                 WHERE rule_channel_id=?1 AND rule_title=?2
             )",
            params![rule_channel_id, rule_title],
        )?;
        tx.execute(
            "DELETE FROM series_recording_occurrences
             WHERE programme_id NOT IN (SELECT programme_id FROM scheduled_recordings)",
            [],
        )?;
        tx.commit()?;
        Ok(removed)
    }

    /// Atomically claim due jobs so one scheduler tick cannot launch them twice.
    pub fn claim_due_recordings(&self, now: i64) -> Result<Vec<ScheduledRecording>, StoreError> {
        let tx = self.connection.unchecked_transaction()?;
        let mut statement = tx.prepare(
            "SELECT programme_id, channel_id, title, raw_url, starts_at, ends_at, pre_roll_seconds, post_roll_seconds, status, recording_path, error
             FROM scheduled_recordings WHERE status='pending' AND starts_at-pre_roll_seconds<=?1 ORDER BY starts_at"
        )?;
        let rows = statement.query_map([now], scheduled_recording_from_row)?;
        let jobs = rows.collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        for job in &jobs {
            tx.execute("UPDATE scheduled_recordings SET status='starting' WHERE programme_id=?1 AND status='pending'", [&job.programme_id])?;
        }
        tx.commit()?;
        Ok(jobs)
    }

    pub fn cancel_scheduled_recording(&self, programme_id: &str) -> Result<bool, StoreError> {
        Ok(self.connection.execute(
            "DELETE FROM scheduled_recordings WHERE programme_id=?1 AND status='pending'",
            [programme_id],
        )? > 0)
    }

    pub fn update_scheduled_recording(
        &self,
        programme_id: &str,
        status: &str,
        path: Option<&str>,
        error: Option<&str>,
    ) -> Result<(), StoreError> {
        self.connection.execute(
            "UPDATE scheduled_recordings SET status=?2, recording_path=?3, error=?4 WHERE programme_id=?1",
            params![programme_id, status, path, error],
        )?;
        Ok(())
    }

    pub fn recover_interrupted_recordings(&self) -> Result<usize, StoreError> {
        let interrupted = self.connection.execute(
            "UPDATE scheduled_recordings SET status='interrupted', error='The app closed before this recording finished.' WHERE status IN ('starting','recording')", [],
        )?;
        let missed = self.connection.execute(
            "UPDATE scheduled_recordings SET status='missed', error='The app was not running when recording should have started.' WHERE status='pending' AND starts_at-pre_roll_seconds<=unixepoch()", [],
        )?;
        Ok(interrupted + missed)
    }

    pub fn load_scheduled_recordings(&self) -> Result<Vec<ScheduledRecording>, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT programme_id, channel_id, title, raw_url, starts_at, ends_at, pre_roll_seconds, post_roll_seconds, status, recording_path, error
             FROM scheduled_recordings ORDER BY starts_at DESC LIMIT 500"
        )?;
        let rows = statement.query_map([], scheduled_recording_from_row)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Compatibility helper for older callers: new rules record every weekday.
    pub fn add_recording_rule(&self, channel_id: &str, title: &str) -> Result<(), StoreError> {
        self.add_recording_rule_with_options(channel_id, title, title, None)
    }

    /// Save a series rule while preserving its stable original-title identity.
    pub fn add_recording_rule_with_options(
        &self,
        channel_id: &str,
        identity_title: &str,
        search_title: &str,
        weekday: Option<u8>,
    ) -> Result<(), StoreError> {
        if search_title.trim().is_empty() || weekday.is_some_and(|day| day > 6) {
            return Ok(());
        }
        self.connection.execute(
            "INSERT INTO recording_rules(channel_id, title, search_title, weekday)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(channel_id, title) DO UPDATE SET
               search_title=excluded.search_title, weekday=excluded.weekday",
            params![
                channel_id,
                identity_title.trim(),
                search_title.trim(),
                weekday
            ],
        )?;
        Ok(())
    }

    /// Change the search title and weekday without recreating the rule.
    pub fn update_recording_rule(
        &self,
        channel_id: &str,
        identity_title: &str,
        search_title: &str,
        weekday: Option<u8>,
    ) -> Result<(), StoreError> {
        if search_title.trim().is_empty() || weekday.is_some_and(|day| day > 6) {
            return Ok(());
        }
        self.connection.execute(
            "UPDATE recording_rules SET search_title=?3, weekday=?4
             WHERE channel_id=?1 AND title=?2",
            params![channel_id, identity_title, search_title.trim(), weekday],
        )?;
        Ok(())
    }

    pub fn load_recording_rules(&self) -> Result<Vec<RecordingRule>, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT channel_id, title, search_title, weekday FROM recording_rules
             ORDER BY search_title COLLATE NOCASE, channel_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(RecordingRule {
                channel_id: row.get(0)?,
                title: row.get(1)?,
                search_title: row.get(2)?,
                weekday: row.get::<_, Option<i64>>(3)?.map(|day| day as u8),
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    pub fn remove_recording_rule(&self, channel_id: &str, title: &str) -> Result<(), StoreError> {
        self.connection.execute(
            "DELETE FROM recording_rules WHERE channel_id=?1 AND title=?2",
            params![channel_id, title],
        )?;
        Ok(())
    }

    /// Return enabled reminders whose notification time has arrived.
    pub fn due_reminders(&self, now: i64) -> Result<Vec<Programme>, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT p.id, p.channel_id, p.title, p.subtitle, p.description, p.category, p.starts_at, p.ends_at FROM reminders r JOIN programmes p ON p.id=r.programme_id WHERE r.enabled=1 AND r.notified_at IS NULL AND r.notify_at<=?1 ORDER BY r.notify_at"
        )?;
        let rows = statement.query_map([now], programme_from_row)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Mark a one-shot reminder as delivered.
    pub fn mark_reminder_notified(&self, programme_id: &str, now: i64) -> Result<(), StoreError> {
        self.connection.execute(
            "UPDATE reminders SET notified_at=?2, enabled=0 WHERE programme_id=?1",
            params![programme_id, now],
        )?;
        Ok(())
    }

    pub fn has_reminder(&self, programme_id: &str) -> Result<bool, StoreError> {
        self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM reminders WHERE programme_id=?1 AND enabled=1 AND notified_at IS NULL)",
            [programme_id], |row| row.get(0)
        ).map_err(StoreError::from)
    }
    pub fn remove_reminder(&self, programme_id: &str) -> Result<(), StoreError> {
        self.connection.execute(
            "DELETE FROM reminders WHERE programme_id=?1",
            [programme_id],
        )?;
        Ok(())
    }

    /// Save a named layout, replacing its contents when the name already exists.
    /// The application layer owns the versioned layout schema; validate JSON here
    /// so corrupt state can never be written to the persistent layout table.
    pub fn save_layout(&self, name: &str, layout_json: &str) -> Result<(), StoreError> {
        let _: serde_json::Value = serde_json::from_str(layout_json)?;
        self.connection.execute(
            "INSERT INTO layouts(name, layout_json, updated_at)
             VALUES (?1, ?2, unixepoch())
             ON CONFLICT(name) DO UPDATE SET
                 layout_json=excluded.layout_json,
                 updated_at=unixepoch()",
            params![name, layout_json],
        )?;
        Ok(())
    }

    /// Load saved layouts in stable alphabetical order.
    pub fn load_layouts(&self) -> Result<Vec<SavedLayout>, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT id, name, layout_json, updated_at FROM layouts ORDER BY name COLLATE NOCASE, id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(SavedLayout {
                id: row.get(0)?,
                name: row.get(1)?,
                layout_json: row.get(2)?,
                updated_at: row.get(3)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(StoreError::from)
    }

    /// Load one saved layout by its unique name.
    pub fn load_layout(&self, name: &str) -> Result<Option<SavedLayout>, StoreError> {
        self.connection
            .query_row(
                "SELECT id, name, layout_json, updated_at FROM layouts WHERE name=?1",
                [name],
                |row| {
                    Ok(SavedLayout {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        layout_json: row.get(2)?,
                        updated_at: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Rename a saved layout without changing its stable database ID or contents.
    pub fn rename_layout(&self, old_name: &str, new_name: &str) -> Result<bool, StoreError> {
        let changed = self.connection.execute(
            "UPDATE layouts SET name=?2, updated_at=unixepoch() WHERE name=?1",
            params![old_name, new_name],
        )?;
        Ok(changed != 0)
    }

    /// Delete a saved layout by name.
    pub fn delete_layout(&self, name: &str) -> Result<bool, StoreError> {
        let deleted = self
            .connection
            .execute("DELETE FROM layouts WHERE name=?1", [name])?;
        Ok(deleted != 0)
    }

    /// Persist a validated 1–4 channel multiview layout using the current schema.
    pub fn save_multiview_layout(
        &self,
        name: &str,
        layout: &MultiViewLayout,
    ) -> Result<(), StoreError> {
        self.save_layout(name, &layout.to_json()?)
    }

    /// Load and validate a saved multiview layout before it can be restored.
    pub fn load_multiview_layout(
        &self,
        name: &str,
    ) -> Result<Option<MultiViewLayout>, StoreError> {
        self.load_layout(name)?
            .map(|saved| MultiViewLayout::from_json(&saved.layout_json))
            .transpose()
    }
}

fn scheduled_recording_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduledRecording> {
    Ok(ScheduledRecording {
        programme_id: row.get(0)?,
        channel_id: row.get(1)?,
        title: row.get(2)?,
        raw_url: row.get(3)?,
        starts_at: row.get(4)?,
        ends_at: row.get(5)?,
        pre_roll_seconds: row.get(6)?,
        post_roll_seconds: row.get(7)?,
        status: row.get(8)?,
        recording_path: row.get(9)?,
        error: row.get(10)?,
    })
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

fn programme_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Programme> {
    Ok(Programme {
        id: row.get(0)?,
        channel_id: row.get(1)?,
        title: row.get(2)?,
        subtitle: row.get(3)?,
        description: row.get(4)?,
        category: row.get(5)?,
        start: row.get(6)?,
        end: row.get(7)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recent_programme(
        id: &str,
        channel: &str,
        title: &str,
        start_offset: i64,
        duration: i64,
    ) -> Programme {
        let start = now_unix() + start_offset;
        Programme {
            id: id.into(),
            channel_id: channel.into(),
            title: title.into(),
            subtitle: None,
            description: None,
            category: None,
            start,
            end: start + duration,
        }
    }

    #[test]
    fn initializes_empty_database() {
        let store = Store::in_memory().unwrap();
        assert_eq!(store.channel_count().unwrap(), 0);
    }

    #[test]
    fn saved_layouts_can_be_created_loaded_renamed_and_deleted() {
        let store = Store::in_memory().unwrap();
        let first = r#"{"version":1,"channels":["news","sports"]}"#;

        store.save_layout("Evening", first).unwrap();
        let saved = store.load_layout("Evening").unwrap().unwrap();
        assert_eq!(saved.name, "Evening");
        assert_eq!(saved.layout_json, first);
        let stable_id = saved.id;

        let replacement = r#"{"version":1,"channels":["news","weather"]}"#;
        store.save_layout("Evening", replacement).unwrap();
        let updated = store.load_layout("Evening").unwrap().unwrap();
        assert_eq!(updated.id, stable_id);
        assert_eq!(updated.layout_json, replacement);
        assert_eq!(store.load_layouts().unwrap().len(), 1);

        assert!(store.rename_layout("Evening", "News").unwrap());
        let renamed = store.load_layout("News").unwrap().unwrap();
        assert_eq!(renamed.id, stable_id);
        assert_eq!(renamed.layout_json, replacement);
        assert!(store.delete_layout("News").unwrap());
        assert!(store.load_layout("News").unwrap().is_none());
        assert!(!store.delete_layout("News").unwrap());
    }

    #[test]
    fn saved_layouts_reject_invalid_json() {
        let store = Store::in_memory().unwrap();
        assert!(store.save_layout("Broken", "{").is_err());
        assert!(store.load_layouts().unwrap().is_empty());
    }

    #[test]
    fn multiview_layouts_round_trip_one_through_four_channels() {
        let store = Store::in_memory().unwrap();
        for count in 1..=MultiViewLayout::MAX_CHANNELS {
            let ids = (0..count).map(|index| format!("channel-{index}")).collect();
            let layout = MultiViewLayout::new(ids).unwrap();
            let name = format!("{count} channels");
            store.save_multiview_layout(&name, &layout).unwrap();
            assert_eq!(store.load_multiview_layout(&name).unwrap(), Some(layout));
        }
    }

    #[test]
    fn multiview_layouts_reject_invalid_channel_sets_and_versions() {
        assert!(MultiViewLayout::new(vec![]).is_err());
        assert!(MultiViewLayout::new(vec!["one".into(); 5]).is_err());
        assert!(MultiViewLayout::new(vec!["one".into(), "one".into()]).is_err());
        assert!(MultiViewLayout::new(vec!["  ".into()]).is_err());

        let store = Store::in_memory().unwrap();
        store.save_layout("Future", r#"{"version":2,"channel_ids":["one"]}"#).unwrap();
        assert!(store.load_multiview_layout("Future").is_err());
        store.save_layout("Malformed", r#"{"version":1,"channel_ids":[1]}"#).unwrap();
        assert!(store.load_multiview_layout("Malformed").is_err());
    }

    #[test]
    fn imports_and_reloads_playlist_channels() {
        let mut store = Store::in_memory().unwrap();
        let playlist = Playlist::parse(
            "#EXTM3U\n#EXTINF:-1 tvg-id=\"news\" group-title=\"News\",News HD\n#EXTVLCOPT:http-user-agent=TVApp\nhttps://example.com/news.ts\n"
        ).unwrap();
        store.import_playlist("fixture.m3u", &playlist).unwrap();
        let channels = store.load_channels().unwrap();
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].name, "News HD");
        assert_eq!(channels[0].tvg_id.as_deref(), Some("news"));
        assert_eq!(
            channels[0]
                .options
                .get("http-user-agent")
                .map(String::as_str),
            Some("TVApp")
        );
    }

    #[test]
    fn clear_channel_imports_removes_every_source_and_channel() {
        let mut store = Store::in_memory().unwrap();
        let playlist =
            Playlist::parse("#EXTM3U\n#EXTINF:-1,One\nhttps://example.com/one.ts\n").unwrap();
        store.import_playlist("one.m3u", &playlist).unwrap();
        store.import_playlist("two.m3u", &playlist).unwrap();
        assert_eq!(store.channel_count().unwrap(), 2);

        store.clear_channel_imports().unwrap();
        assert_eq!(store.channel_count().unwrap(), 0);
        assert!(store.load_channels().unwrap().is_empty());
    }

    #[test]
    fn replace_import_removes_other_sources_atomically() {
        let mut store = Store::in_memory().unwrap();
        let first =
            Playlist::parse("#EXTM3U\n#EXTINF:-1,Old\nhttps://example.com/old.ts\n").unwrap();
        let replacement =
            Playlist::parse("#EXTM3U\n#EXTINF:-1,New\nhttps://example.com/new.ts\n").unwrap();
        store.import_playlist("old.m3u", &first).unwrap();
        store
            .import_playlist_with_clear("new.m3u", &replacement, true)
            .unwrap();

        let channels = store.load_channels().unwrap();
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].name, "New");
    }

    #[test]
    fn series_recording_rules_persist_deduplicate_and_can_be_removed() {
        let store = Store::in_memory().unwrap();
        store.add_recording_rule("NPO 1", "Evening News").unwrap();
        store.add_recording_rule("NPO 1", "Evening News").unwrap();
        let rules = store.load_recording_rules().unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].channel_id, "NPO 1");
        assert_eq!(rules[0].title, "Evening News");
        store
            .remove_recording_rule("NPO 1", "Evening News")
            .unwrap();
        assert!(store.load_recording_rules().unwrap().is_empty());
    }

    #[test]
    fn series_rules_can_change_search_title_and_weekday_without_recreation() {
        let store = Store::in_memory().unwrap();
        store
            .add_recording_rule_with_options("NPO 1", "Original EPG title", "Series name", Some(2))
            .unwrap();
        let rule = store.load_recording_rules().unwrap().remove(0);
        assert_eq!(rule.title, "Original EPG title");
        assert_eq!(rule.search_title, "Series name");
        assert_eq!(rule.weekday, Some(2));

        store
            .update_recording_rule("NPO 1", "Original EPG title", "Series (edited)", Some(5))
            .unwrap();
        let rules = store.load_recording_rules().unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].search_title, "Series (edited)");
        assert_eq!(rules[0].weekday, Some(5));
    }

    #[test]
    fn editing_or_removing_a_rule_only_clears_its_pending_series_jobs() {
        let store = Store::in_memory().unwrap();
        let now = now_unix();
        let make_job = |id: &str, title: &str| ScheduledRecording {
            programme_id: id.into(),
            channel_id: "news".into(),
            title: title.into(),
            raw_url: "rtsp://example.com/?freq=482".into(),
            starts_at: now + 900,
            ends_at: now + 1800,
            pre_roll_seconds: 300,
            post_roll_seconds: 600,
            status: "pending".into(),
            recording_path: None,
            error: None,
        };
        let series = make_job("series-pending", "Evening News");
        let one_off = make_job("one-off", "Other programme");
        let completed = make_job("series-completed", "Evening News");
        store
            .schedule_series_recording_if_absent(&series, "news", "Evening News")
            .unwrap();
        store
            .schedule_series_recording_if_absent(&completed, "news", "Evening News")
            .unwrap();
        store
            .update_scheduled_recording(
                "series-completed",
                "completed",
                Some("/completed.ts"),
                None,
            )
            .unwrap();
        store.schedule_recording_if_absent(&one_off).unwrap();

        assert_eq!(
            store
                .clear_pending_series_occurrences("news", "Evening News")
                .unwrap(),
            1
        );
        let remaining = store.load_scheduled_recordings().unwrap();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.iter().any(|job| job.programme_id == "one-off"));
        assert!(
            remaining
                .iter()
                .any(|job| job.programme_id == "series-completed" && job.status == "completed")
        );
    }

    #[test]
    fn existing_series_rules_migrate_to_original_search_title_and_all_days() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE recording_rules (
                channel_id TEXT NOT NULL, title TEXT NOT NULL,
                created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                PRIMARY KEY(channel_id, title)
             );
             INSERT INTO recording_rules(channel_id, title) VALUES ('NPO 1', 'Evening News');",
            )
            .unwrap();
        let store = Store { connection };
        store.initialize().unwrap();
        let rules = store.load_recording_rules().unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].search_title, "Evening News");
        assert_eq!(rules[0].weekday, None);
    }

    #[test]
    fn series_occurrence_insert_is_idempotent_and_preserves_terminal_state() {
        let store = Store::in_memory().unwrap();
        let now = now_unix();
        let job = ScheduledRecording {
            programme_id: "series-1".into(),
            channel_id: "news".into(),
            title: "News".into(),
            raw_url: "rtsp://example.com/?freq=482".into(),
            starts_at: now + 600,
            ends_at: now + 2400,
            pre_roll_seconds: 300,
            post_roll_seconds: 600,
            status: "pending".into(),
            recording_path: None,
            error: None,
        };
        assert!(store.schedule_recording_if_absent(&job).unwrap());
        store
            .update_scheduled_recording("series-1", "completed", Some("/news.ts"), None)
            .unwrap();
        assert!(!store.schedule_recording_if_absent(&job).unwrap());
        let loaded = store.load_scheduled_recordings().unwrap();
        assert_eq!(loaded[0].status, "completed");
        assert_eq!(loaded[0].recording_path.as_deref(), Some("/news.ts"));
    }

    #[test]
    fn scheduled_recording_margins_migrate_to_five_and_ten_minutes() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(
            "CREATE TABLE scheduled_recordings (
                programme_id TEXT PRIMARY KEY,
                channel_id TEXT NOT NULL,
                title TEXT NOT NULL,
                raw_url TEXT NOT NULL,
                starts_at INTEGER NOT NULL,
                ends_at INTEGER NOT NULL,
                pre_roll_seconds INTEGER NOT NULL CHECK(pre_roll_seconds = 900),
                post_roll_seconds INTEGER NOT NULL DEFAULT 1800,
                status TEXT NOT NULL DEFAULT 'pending',
                recording_path TEXT,
                error TEXT,
                created_at INTEGER NOT NULL DEFAULT (unixepoch())
            );
            INSERT INTO scheduled_recordings
                (programme_id, channel_id, title, raw_url, starts_at, ends_at,
                 pre_roll_seconds, post_roll_seconds, status)
            VALUES
                ('pending', 'news', 'News', 'rtsp://example.com/?freq=482',
                 2000, 3000, 900, 1800, 'pending'),
                ('completed', 'news', 'Old News', 'rtsp://example.com/?freq=482',
                 1000, 1800, 900, 1800, 'completed');"
        ).unwrap();
        let store = Store { connection };
        store.initialize().unwrap();

        let jobs = store.load_scheduled_recordings().unwrap();
        let pending = jobs.iter().find(|job| job.programme_id == "pending").unwrap();
        assert_eq!(pending.pre_roll_seconds, 300);
        assert_eq!(pending.post_roll_seconds, 600);
        let completed = jobs.iter().find(|job| job.programme_id == "completed").unwrap();
        assert_eq!(completed.pre_roll_seconds, 300);
        assert_eq!(completed.post_roll_seconds, 600);
    }

    #[test]
    fn scheduled_recordings_are_persisted_and_claimed_only_once() {
        let store = Store::in_memory().unwrap();
        let now = now_unix();
        let job = ScheduledRecording {
            programme_id: "scheduled-1".into(),
            channel_id: "news".into(),
            title: "Evening News".into(),
            raw_url: "rtsp://example.com/?freq=482".into(),
            starts_at: now + 600,
            ends_at: now + 3000,
            pre_roll_seconds: 300,
            post_roll_seconds: 600,
            status: "pending".into(),
            recording_path: None,
            error: None,
        };
        store.schedule_recording(&job).unwrap();
        assert_eq!(store.claim_due_recordings(now + 299).unwrap().len(), 0);
        let claimed = store.claim_due_recordings(now + 300).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].programme_id, "scheduled-1");
        assert_eq!(store.claim_due_recordings(now + 301).unwrap().len(), 0);
        assert!(!store.cancel_scheduled_recording("scheduled-1").unwrap());
        store
            .update_scheduled_recording("scheduled-1", "completed", Some("/recording.ts"), None)
            .unwrap();
        let loaded = store.load_scheduled_recordings().unwrap();
        assert_eq!(loaded[0].status, "completed");
        assert_eq!(loaded[0].recording_path.as_deref(), Some("/recording.ts"));
    }

    #[test]
    fn startup_marks_overdue_pending_recordings_as_missed() {
        let store = Store::in_memory().unwrap();
        let now = now_unix();
        let job = ScheduledRecording {
            programme_id: "scheduled-missed".into(),
            channel_id: "news".into(),
            title: "News".into(),
            raw_url: "rtsp://example.com/?freq=482".into(),
            starts_at: now - 60,
            ends_at: now + 1800,
            pre_roll_seconds: 300,
            post_roll_seconds: 600,
            status: "pending".into(),
            recording_path: None,
            error: None,
        };
        store.schedule_recording(&job).unwrap();
        assert_eq!(store.recover_interrupted_recordings().unwrap(), 1);
        let loaded = store.load_scheduled_recordings().unwrap();
        assert_eq!(loaded[0].status, "missed");
    }

    #[test]
    fn pending_scheduled_recordings_can_be_cancelled() {
        let store = Store::in_memory().unwrap();
        let now = now_unix();
        let job = ScheduledRecording {
            programme_id: "scheduled-cancel".into(),
            channel_id: "news".into(),
            title: "News".into(),
            raw_url: "rtsp://example.com/?freq=482".into(),
            starts_at: now + 600,
            ends_at: now + 1200,
            pre_roll_seconds: 300,
            post_roll_seconds: 600,
            status: "pending".into(),
            recording_path: None,
            error: None,
        };
        store.schedule_recording(&job).unwrap();
        assert!(
            store
                .cancel_scheduled_recording("scheduled-cancel")
                .unwrap()
        );
        assert!(store.load_scheduled_recordings().unwrap().is_empty());
    }

    #[test]
    fn reminders_are_due_once_and_persisted() {
        let store = Store::in_memory().unwrap();
        let programme = recent_programme("reminder-1", "news", "Evening News", 600, 60);
        store.upsert_programme(&programme).unwrap();
        store.set_reminder("reminder-1", "news", 300).unwrap();
        assert_eq!(store.due_reminders(299).unwrap().len(), 0);
        assert_eq!(store.due_reminders(300).unwrap().len(), 1);
        store.mark_reminder_notified("reminder-1", 300).unwrap();
        assert_eq!(store.due_reminders(900).unwrap().len(), 0);
        store.set_reminder("reminder-1", "news", 600).unwrap();
        assert_eq!(store.due_reminders(600).unwrap().len(), 1);
    }

    #[test]
    fn xmltv_reimport_replaces_old_mojibake_entry_for_same_slot() {
        let store = Store::in_memory().unwrap();
        let start = now_unix() + 100;
        let old = Programme {
            id: "news:1000:CafÃ©".into(),
            channel_id: "news".into(),
            title: "CafÃ©".into(),
            subtitle: None,
            description: None,
            category: None,
            start,
            end: start + 900,
        };
        let corrected = Programme {
            id: "news:1000:Café".into(),
            channel_id: "news".into(),
            title: "Café".into(),
            subtitle: None,
            description: None,
            category: None,
            start,
            end: start + 900,
        };
        store.upsert_programme(&old).unwrap();
        store.replace_xmltv_programme(&corrected).unwrap();
        let programmes = store.load_programmes().unwrap();
        assert_eq!(programmes.len(), 1);
        assert_eq!(programmes[0].title, "Café");
    }

    #[test]
    fn loading_epg_collapses_near_duplicate_rows_and_keeps_reminders() {
        let store = Store::in_memory().unwrap();
        let first = recent_programme("epg-a", "news", "Evening News", 600, 1800);
        let second = recent_programme("epg-b", "news", "evening-news", 720, 1800);
        store.upsert_programme(&first).unwrap();
        store.upsert_programme(&second).unwrap();
        store.set_reminder("epg-a", "news", now_unix() - 1).unwrap();

        let programmes = store.load_programmes().unwrap();
        assert_eq!(programmes.len(), 1);
        assert!(store.has_reminder("epg-a").unwrap());
        assert!(!store.has_reminder("epg-b").unwrap());
        assert_eq!(store.due_reminders(now_unix()).unwrap().len(), 1);
    }

    #[test]
    fn rejects_programmes_ending_more_than_four_hours_ago() {
        let store = Store::in_memory().unwrap();
        let now = now_unix();
        let old = Programme {
            id: "old".into(),
            channel_id: "news".into(),
            title: "Old".into(),
            subtitle: None,
            description: None,
            category: None,
            start: now - 18_001,
            end: now - 14_401,
        };
        store.upsert_programme(&old).unwrap();
        assert!(store.load_programmes().unwrap().is_empty());
    }

    #[test]
    fn rejects_programmes_starting_more_than_one_day_in_the_future() {
        let store = Store::in_memory().unwrap();
        let now = now_unix();
        let future = Programme {
            id: "too-far-ahead".into(),
            channel_id: "news".into(),
            title: "Too far ahead".into(),
            subtitle: None,
            description: None,
            category: None,
            start: now + 86_401,
            end: now + 90_001,
        };
        store.upsert_programme(&future).unwrap();
        store.replace_xmltv_programme(&future).unwrap();
        assert!(store.load_programmes().unwrap().is_empty());
    }

    #[test]
    fn prune_removes_previously_stored_programmes_more_than_one_day_ahead() {
        let store = Store::in_memory().unwrap();
        let now = now_unix();
        let start = now + 86_401;
        store
            .connection
            .execute(
                "INSERT INTO programmes (id, channel_id, title, starts_at, ends_at)
             VALUES ('too-far-ahead', 'news', 'Too far ahead', ?1, ?2)",
                params![start, start + 3_600],
            )
            .unwrap();
        store.prune_programmes(now).unwrap();
        assert!(store.load_programmes().unwrap().is_empty());
    }

    #[test]
    fn keeps_running_programmes_even_if_they_started_over_one_day_ago() {
        let store = Store::in_memory().unwrap();
        let now = now_unix();
        let running = Programme {
            id: "running".into(),
            channel_id: "news".into(),
            title: "Still running".into(),
            subtitle: None,
            description: None,
            category: None,
            start: now - 90_000,
            end: now + 60,
        };
        store.upsert_programme(&running).unwrap();
        assert_eq!(store.load_programmes().unwrap().len(), 1);
    }

    #[test]
    fn programme_store_is_capped_at_5000_entries() {
        let store = Store::in_memory().unwrap();
        let now = now_unix();
        for index in 0..5_001 {
            let start = now + index;
            let programme = Programme {
                id: format!("p{index}"),
                channel_id: "news".into(),
                title: format!("Programme {index}"),
                subtitle: None,
                description: None,
                category: None,
                start,
                end: start + 3_600,
            };
            store.upsert_programme(&programme).unwrap();
        }
        store.prune_programmes(now).unwrap();
        assert_eq!(store.load_programmes().unwrap().len(), 5_000);
    }

    #[test]
    fn stores_and_reads_current_programme() {
        let store = Store::in_memory().unwrap();
        let programme = recent_programme("p1", "c1", "News", 10, 10);
        store.upsert_programme(&programme).unwrap();
        assert_eq!(
            store
                .programme_now("c1", programme.start + 5)
                .unwrap()
                .unwrap()
                .title,
            "News"
        );
        assert!(store.programme_now("c1", programme.end).unwrap().is_none());
    }
}
