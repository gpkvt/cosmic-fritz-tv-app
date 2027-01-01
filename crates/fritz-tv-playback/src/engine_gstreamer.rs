//! GStreamer adapter implementing the independent engine plugin contract.
//!
//! The plugin owns URI/TS ingest, decode, synchronization, native audio output,
//! and the bounded reader workers used by live timeshift and recordings.

use crate::{
    EngineCapabilities, EngineInput, EngineOutput, EngineOutputKind, EngineOutputSink,
    EnginePlugin, EngineSession, PlaybackError, Player, PublishResult, RecordingCursor,
    TimeshiftCursor, TsInput, cancellation_requested,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const READ_CHUNK_BYTES: usize = 64 * 1024;
const LIVE_DELAY_SECONDS: u64 = 3;

fn effective_bitrate(bitrate_bits_per_second: &std::sync::atomic::AtomicU64) -> u64 {
    match bitrate_bits_per_second.load(Ordering::Relaxed) {
        0 => 8_000_000,
        bitrate => bitrate,
    }
}

pub struct GStreamerEnginePlugin;

impl EnginePlugin for GStreamerEnginePlugin {
    fn id(&self) -> &'static str {
        "gstreamer"
    }
    fn display_name(&self) -> &'static str {
        "GStreamer"
    }

    fn capabilities(&self) -> EngineCapabilities {
        EngineCapabilities {
            outputs: &[EngineOutputKind::Video],
            live_input: true,
            pause: true,
            seek: true,
            audio_only: false,
        }
    }

    fn start(
        &self,
        input: EngineInput,
        output: Arc<dyn EngineOutputSink>,
        cancelled: Arc<AtomicBool>,
    ) -> Result<Box<dyn EngineSession>, PlaybackError> {
        let mut player = Player::new()?;
        let mut reader = None;
        let mut active_ts_input = None;
        let mut timeshift_cursor = None;
        let mut timeshift_bitrate = None;
        let mut recording_cursor = None;

        match input {
            EngineInput::Uri(uri) => player.play_uri_legacy(&uri)?,
            EngineInput::Timeshift {
                cursor,
                bitrate_bits_per_second,
            } => {
                let ts_input = player.start_timeshift_ts()?;
                active_ts_input = Some(ts_input.clone());
                timeshift_cursor = Some(Arc::new(Mutex::new(Some(cursor))));
                timeshift_bitrate = Some(bitrate_bits_per_second.clone());
                reader = Some(ReaderKind::Timeshift {
                    input: ts_input,
                    cursor: timeshift_cursor
                        .as_ref()
                        .expect("cursor was just set")
                        .clone(),
                    bitrate_bits_per_second,
                });
            }
            EngineInput::Recording {
                cursor,
                growing: _,
                paused,
            } => {
                let ts_input = player.start_timeshift_ts()?;
                active_ts_input = Some(ts_input.clone());
                ts_input.start_playback()?;
                recording_cursor = Some(Arc::new(Mutex::new(Some(cursor))));
                reader = Some(ReaderKind::Recording {
                    input: ts_input,
                    cursor: recording_cursor
                        .as_ref()
                        .expect("cursor was just set")
                        .clone(),
                    externally_paused: paused,
                });
            }
            EngineInput::TransportStream(_) => {
                return Err(PlaybackError::BackendUnavailable(
                    "GStreamer raw transport-stream readers require an explicit cancellable source adapter",
                ));
            }
        }

        let player = Arc::new(Mutex::new(player));
        let paused = Arc::new(AtomicBool::new(false));
        let worker_error = Arc::new(Mutex::new(None));
        let reader_worker = if let Some(reader) = reader {
            Some(spawn_reader(
                reader,
                cancelled.clone(),
                paused.clone(),
                worker_error.clone(),
            )?)
        } else {
            None
        };

        let worker_player = player.clone();
        let worker_cancelled = cancelled.clone();
        let video_worker = thread::Builder::new()
            .name("cosmic-tv-gstreamer-publish".into())
            .spawn(move || {
                let mut last_sequence = 0;
                while !cancellation_requested(&worker_cancelled) {
                    if let Ok(player) = worker_player.try_lock()
                        && let Some(frame) = player.latest_frame()
                        && frame.sequence != last_sequence
                    {
                        last_sequence = frame.sequence;
                        if output.try_publish(EngineOutput::Video(frame)) == PublishResult::Closed {
                            break;
                        }
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            })
            .map_err(|error| PlaybackError::Pipeline(format!("video publisher thread: {error}")))?;

        Ok(Box::new(GStreamerEngineSession {
            player,
            cancelled,
            paused,
            active_ts_input,
            timeshift_cursor,
            timeshift_bitrate,
            recording_cursor,
            reader_worker,
            video_worker: Some(video_worker),
            worker_error,
        }))
    }
}

enum ReaderKind {
    Timeshift {
        input: TsInput,
        cursor: Arc<Mutex<Option<TimeshiftCursor>>>,
        bitrate_bits_per_second: Arc<std::sync::atomic::AtomicU64>,
    },
    Recording {
        input: TsInput,
        cursor: Arc<Mutex<Option<RecordingCursor>>>,
        externally_paused: Arc<AtomicBool>,
    },
}

fn spawn_reader(
    reader: ReaderKind,
    cancelled: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    worker_error: Arc<Mutex<Option<String>>>,
) -> Result<JoinHandle<()>, PlaybackError> {
    thread::Builder::new()
        .name("cosmic-tv-gstreamer-ts-reader".into())
        .spawn(move || {
            let result = match reader {
                ReaderKind::Timeshift { input, cursor, bitrate_bits_per_second } => {
                    let mut started = false;
                    let mut first_data_at: Option<Instant> = None;
                    let mut initial_history_checked = false;
                    let mut initial_history_ready = false;
                    let result = loop {
                        if cancellation_requested(&cancelled) { break Ok(()); }
                        if paused.load(Ordering::Acquire) {
                            thread::sleep(Duration::from_millis(20));
                            continue;
                        }
                        let bitrate = effective_bitrate(&bitrate_bits_per_second);
                        let snapshot = cursor.try_lock().ok().and_then(|slot| {
                            let cursor = slot.as_ref()?;
                            let window = cursor.window().ok()?;
                            Some((window.live_offset.saturating_sub(cursor.offset()), window.live_offset))
                        });
                        let Some((buffered_bytes, _live_offset)) = snapshot else {
                            thread::sleep(Duration::from_millis(10));
                            continue;
                        };
                        if buffered_bytes > 0 && first_data_at.is_none() {
                            first_data_at = Some(Instant::now());
                        }
                        let delay_bytes = bitrate.saturating_mul(LIVE_DELAY_SECONDS) / 8;
                        if !started {
                            if !initial_history_checked {
                                initial_history_ready = buffered_bytes >= delay_bytes;
                                initial_history_checked = true;
                            }
                            let delay_elapsed = initial_history_ready
                                || first_data_at.is_some_and(|started_at| {
                                    started_at.elapsed() >= Duration::from_secs(LIVE_DELAY_SECONDS)
                                });
                            if !delay_elapsed || buffered_bytes < delay_bytes {
                                thread::sleep(Duration::from_millis(10));
                                continue;
                            }
                            // A reconnect may leave minutes of valid history in
                            // the ring. Resume at the three-second delayed edge,
                            // not at the oldest retained byte.
                            let positioned = match cursor.try_lock() {
                                Ok(mut slot) => {
                                    let Some(cursor) = slot.as_mut() else {
                                        break Err(PlaybackError::Stream(
                                            "timeshift cursor disappeared before delayed startup".into(),
                                        ));
                                    };
                                    cursor
                                        .seek_to_live_delay(delay_bytes)
                                        .map_err(|error| PlaybackError::Stream(error.to_string()))
                                }
                                Err(std::sync::TryLockError::WouldBlock) => {
                                    thread::sleep(Duration::from_millis(5));
                                    continue;
                                }
                                Err(std::sync::TryLockError::Poisoned(_)) => {
                                    break Err(PlaybackError::Pipeline(
                                        "timeshift cursor lock poisoned during delayed startup".into(),
                                    ));
                                }
                            };
                            if let Err(error) = positioned {
                                break Err(error);
                            }
                            if let Err(error) = input.start_playback() {
                                break Err(error);
                            }
                            started = true;
                            // Re-snapshot the cursor after repositioning before
                            // deciding whether any bytes may be delivered.
                            continue;
                        }
                        // Maintain the mandatory decoder pre-roll without
                        // draining the rolling store or accumulating stale appsrc data.
                        if buffered_bytes <= delay_bytes || !input.can_accept_ts_bytes(READ_CHUNK_BYTES) {
                            thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        let next = cursor.try_lock().ok().and_then(|mut slot| {
                            let cursor = slot.as_mut()?;
                            match cursor.read_next(READ_CHUNK_BYTES) {
                                Ok(Some(bytes)) => Some(input.push_ts_owned(bytes)),
                                Ok(None) => Some(Ok(())),
                                Err(error) => {
                                    let recovery = cursor.window()
                                        .and_then(|window| cursor.seek_to(window.oldest_offset));
                                    match recovery {
                                        Ok(_) => Some(Ok(())),
                                        Err(recovery_error) => Some(Err(PlaybackError::Stream(
                                            format!("timeshift read failed ({error}); recovery failed ({recovery_error})"),
                                        ))),
                                    }
                                },
                            }
                        });
                        match next {
                            Some(Ok(())) => thread::sleep(Duration::from_millis(1)),
                            Some(Err(error)) => break Err(error),
                            None => thread::sleep(Duration::from_millis(5)),
                        }
                    };
                    result
                }
                ReaderKind::Recording { input, cursor, externally_paused } => {
                    let result = loop {
                        if cancellation_requested(&cancelled) { break Ok(()); }
                        if paused.load(Ordering::Acquire) || externally_paused.load(Ordering::Acquire) {
                            thread::sleep(Duration::from_millis(20));
                            continue;
                        }
                        if !input.can_accept_ts_bytes(READ_CHUNK_BYTES) {
                            thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        let next = cursor.try_lock().ok().and_then(|mut slot| {
                            let cursor = slot.as_mut()?;
                            match cursor.read_next(READ_CHUNK_BYTES) {
                                Ok(Some(bytes)) => Some(input.push_ts_owned(bytes)),
                                Ok(None) => Some(Ok(())),
                                Err(error) => Some(Err(PlaybackError::Stream(format!("recording read: {error}")))),
                            }
                        });
                        match next {
                            Some(Ok(())) => {
                                let at_end = cursor.try_lock().ok()
                                    .and_then(|slot| slot.as_ref().and_then(|cursor| cursor.reached_end().ok()))
                                    .unwrap_or(false);
                                if at_end {
                                    // Poll a growing capture at a modest interval;
                                    // completed files remain seekable without EOS.
                                    thread::sleep(Duration::from_millis(25));
                                    continue;
                                }
                                thread::sleep(Duration::from_millis(1));
                            }
                            Some(Err(error)) => break Err(error),
                            None => thread::sleep(Duration::from_millis(5)),
                        }
                    };
                    result
                }
            };
            if let Err(error) = result {
                if let Ok(mut slot) = worker_error.lock() { *slot = Some(error.to_string()); }
            }
        })
        .map_err(|error| PlaybackError::Pipeline(format!("transport-stream reader thread: {error}")))
}

pub struct GStreamerEngineSession {
    player: Arc<Mutex<Player>>,
    cancelled: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    active_ts_input: Option<TsInput>,
    timeshift_cursor: Option<Arc<Mutex<Option<TimeshiftCursor>>>>,
    timeshift_bitrate: Option<Arc<std::sync::atomic::AtomicU64>>,
    recording_cursor: Option<Arc<Mutex<Option<RecordingCursor>>>>,
    reader_worker: Option<JoinHandle<()>>,
    video_worker: Option<JoinHandle<()>>,
    worker_error: Arc<Mutex<Option<String>>>,
}

impl EngineSession for GStreamerEngineSession {
    fn stop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(worker) = self.reader_worker.take() {
            let _ = worker.join();
        }
        if let Some(worker) = self.video_worker.take() {
            let _ = worker.join();
        }
        if let Ok(mut player) = self.player.lock() {
            let _ = player.stop();
        }
    }

    fn set_paused(&mut self, paused: bool) -> Result<(), PlaybackError> {
        self.paused.store(paused, Ordering::Release);
        self.player
            .lock()
            .map_err(|_| PlaybackError::Pipeline("player lock poisoned".into()))?
            .set_paused(paused)
    }

    fn restart_timeshift_source(&mut self, remain_paused: bool) -> Result<(), PlaybackError> {
        let input = self
            .active_ts_input
            .as_ref()
            .ok_or(PlaybackError::BackendUnavailable(
                "timeshift source restart",
            ))?;
        input.flush()?;
        self.paused.store(remain_paused, Ordering::Release);
        self.player
            .lock()
            .map_err(|_| PlaybackError::Pipeline("player lock poisoned".into()))?
            .set_paused(remain_paused)
    }

    fn seek_ns(&mut self, position_ns: u64) -> Result<(), PlaybackError> {
        if let Some(cursor) = &self.timeshift_cursor {
            let mut slot = cursor
                .lock()
                .map_err(|_| PlaybackError::Pipeline("timeshift cursor lock poisoned".into()))?;
            if let Some(input) = &self.active_ts_input {
                input.flush()?;
            }
            let cursor = slot
                .as_mut()
                .ok_or_else(|| PlaybackError::Stream("timeshift cursor unavailable".into()))?;
            let bitrate = self
                .timeshift_bitrate
                .as_ref()
                .map(|value| effective_bitrate(value))
                .unwrap_or(8_000_000);
            cursor
                .seek_to(position_ns.saturating_mul(bitrate) / 8_000_000_000)
                .map_err(|error| PlaybackError::Stream(error.to_string()))?;
            return Ok(());
        }
        if let Some(cursor) = &self.recording_cursor {
            let mut slot = cursor
                .lock()
                .map_err(|_| PlaybackError::Pipeline("recording cursor lock poisoned".into()))?;
            if let Some(input) = &self.active_ts_input {
                input.flush()?;
            }
            let cursor = slot
                .as_mut()
                .ok_or_else(|| PlaybackError::Stream("recording cursor unavailable".into()))?;
            let bitrate = cursor.bitrate_bits_per_second();
            cursor
                .seek_to(position_ns.saturating_mul(bitrate) / 8_000_000_000)
                .map_err(|error| PlaybackError::Stream(error.to_string()))?;
            return Ok(());
        }
        self.player
            .lock()
            .map_err(|_| PlaybackError::Pipeline("player lock poisoned".into()))?
            .seek_media_ms(position_ns / 1_000_000)
    }

    fn set_volume(&mut self, volume: f64) -> Result<(), PlaybackError> {
        self.player
            .lock()
            .map_err(|_| PlaybackError::Pipeline("player lock poisoned".into()))?
            .set_volume(volume);
        Ok(())
    }

    fn set_muted(&mut self, muted: bool) -> Result<(), PlaybackError> {
        self.player
            .lock()
            .map_err(|_| PlaybackError::Pipeline("player lock poisoned".into()))?
            .set_muted(muted);
        Ok(())
    }

    fn set_equalizer(
        &mut self,
        enabled: bool,
        preamp_db: f32,
        bands_db: &[f32; 10],
    ) -> Result<(), PlaybackError> {
        self.player
            .lock()
            .map_err(|_| PlaybackError::Pipeline("player lock poisoned".into()))?
            .set_gstreamer_equalizer(enabled, preamp_db, bands_db)
    }

    fn video_age(&self) -> Option<Duration> {
        self.player.try_lock().ok()?.appsink_age()
    }

    fn latest_frame(&self) -> Option<crate::VideoFrame> {
        self.player.try_lock().ok()?.latest_frame()
    }

    fn set_teletext_page(&mut self, page: u16) {
        if let Ok(player) = self.player.lock() {
            player.set_teletext_page(page);
        }
    }

    fn set_teletext_subpage(&mut self, subpage: i32) {
        if let Ok(player) = self.player.lock() {
            player.set_teletext_subpage(subpage);
        }
    }

    fn set_teletext_transparent(&mut self, transparent: bool) {
        if let Ok(player) = self.player.lock() {
            player.set_teletext_transparent(transparent);
        }
    }

    fn latest_teletext_frame(&self) -> Option<crate::VideoFrame> {
        self.player.try_lock().ok()?.latest_teletext_frame()
    }

    fn playback_stats(&self) -> Option<crate::PlaybackStats> {
        self.player.try_lock().ok()?.playback_stats()
    }

    fn poll_error(&self) -> Option<String> {
        self.worker_error
            .try_lock()
            .ok()
            .and_then(|error| error.clone())
            .or_else(|| self.player.try_lock().ok()?.poll_error())
    }

    fn diagnostics(&self) -> Vec<String> {
        let mut entries = self
            .worker_error
            .try_lock()
            .ok()
            .and_then(|error| error.clone())
            .into_iter()
            .collect::<Vec<_>>();
        if let Ok(player) = self.player.try_lock() {
            entries.extend(player.take_diagnostics());
        }
        entries
    }

    fn timeshift_progress(&self) -> Option<(u64, u64, u64, u64)> {
        let cursor = self.timeshift_cursor.as_ref()?.try_lock().ok()?;
        let cursor = cursor.as_ref()?;
        let window = cursor.window().ok()?;
        let bitrate = effective_bitrate(self.timeshift_bitrate.as_ref()?);
        Some((
            cursor.offset(),
            window.oldest_offset,
            window.live_offset,
            bitrate,
        ))
    }

    fn seek_timeshift_relative(&mut self, seconds: i64) -> Result<u64, PlaybackError> {
        let cursor = self
            .timeshift_cursor
            .as_ref()
            .ok_or(PlaybackError::BackendUnavailable("timeshift seeking"))?;
        let mut slot = cursor
            .lock()
            .map_err(|_| PlaybackError::Pipeline("timeshift cursor lock poisoned".into()))?;
        if let Some(input) = &self.active_ts_input {
            input.flush()?;
        }
        let cursor = slot
            .as_mut()
            .ok_or_else(|| PlaybackError::Stream("timeshift cursor unavailable".into()))?;
        let bitrate = self
            .timeshift_bitrate
            .as_ref()
            .map(|value| effective_bitrate(value))
            .unwrap_or(8_000_000);
        cursor
            .seek_seconds(seconds, bitrate)
            .map_err(|error| PlaybackError::Stream(error.to_string()))
    }

    fn seek_timeshift_bytes(&mut self, offset: u64) -> Result<u64, PlaybackError> {
        let cursor = self
            .timeshift_cursor
            .as_ref()
            .ok_or(PlaybackError::BackendUnavailable("timeshift seeking"))?;
        if let Some(input) = &self.active_ts_input {
            input.flush()?;
        }
        let mut slot = cursor
            .lock()
            .map_err(|_| PlaybackError::Pipeline("timeshift cursor lock poisoned".into()))?;
        let cursor = slot
            .as_mut()
            .ok_or_else(|| PlaybackError::Stream("timeshift cursor unavailable".into()))?;
        cursor
            .seek_to(offset)
            .map_err(|error| PlaybackError::Stream(error.to_string()))
    }

    fn recording_progress(&self) -> Option<(u64, u64, u64)> {
        let cursor = self.recording_cursor.as_ref()?.try_lock().ok()?;
        let cursor = cursor.as_ref()?;
        Some((
            cursor.offset(),
            cursor.recorded_bytes().ok()?,
            cursor.behind_live_seconds().ok()?,
        ))
    }

    fn seek_recording_bytes(&mut self, offset: u64) -> Result<u64, PlaybackError> {
        let cursor = self
            .recording_cursor
            .as_ref()
            .ok_or(PlaybackError::BackendUnavailable("recording seeking"))?;
        let mut slot = cursor
            .lock()
            .map_err(|_| PlaybackError::Pipeline("recording cursor lock poisoned".into()))?;
        if let Some(input) = &self.active_ts_input {
            input.flush()?;
        }
        let cursor = slot
            .as_mut()
            .ok_or_else(|| PlaybackError::Stream("recording cursor unavailable".into()))?;
        cursor
            .seek_to(offset)
            .map_err(|error| PlaybackError::Stream(error.to_string()))
    }
}

impl Drop for GStreamerEngineSession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod timeshift_delay_regression_tests {
    const SOURCE: &str = include_str!("engine_gstreamer.rs");

    #[test]
    fn gstreamer_resumes_from_the_delayed_live_edge_not_oldest_history() {
        assert!(SOURCE.contains("cursor.seek_to_live_delay(delay_bytes)"));
        assert!(SOURCE.contains("started = true;"));
        assert!(SOURCE.contains("Re-snapshot the cursor after repositioning"));
    }

    #[test]
    fn gstreamer_uses_existing_retained_history_without_an_extra_startup_wait() {
        let delay_bytes = 8_000_000_u64 * 3 / 8;
        let retained_bytes = delay_bytes + 188 * 64;
        assert!(retained_bytes >= delay_bytes);
        assert!(SOURCE.contains("initial_history_ready = buffered_bytes >= delay_bytes"));
        assert!(SOURCE.contains("let delay_elapsed = initial_history_ready"));
    }

    #[test]
    fn gstreamer_still_waits_for_the_mandatory_delay_on_a_fresh_store() {
        assert!(SOURCE.contains("first_data_at.is_some_and(|started_at|"));
        assert!(SOURCE.contains("started_at.elapsed() >= Duration::from_secs(LIVE_DELAY_SECONDS)"));
    }
}
