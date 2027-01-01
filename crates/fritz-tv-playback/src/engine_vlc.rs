//! libVLC adapter implementing the independent engine plugin contract.
//!
//! libVLC owns media ingest, demux, decode, clocking and native audio output.
//! This adapter only publishes its latest video frame through the host sink.

use crate::{
    EngineCapabilities, EngineInput, EngineOutput, EngineOutputKind, EngineOutputSink,
    EnginePlugin, EngineSession, PlaybackError, PublishResult, VlcPlayer, cancellation_requested,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub struct VlcEnginePlugin;

impl EnginePlugin for VlcEnginePlugin {
    fn id(&self) -> &'static str {
        "vlc"
    }

    fn display_name(&self) -> &'static str {
        "VLC"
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
        let mut player = VlcPlayer::new().map_err(|error| PlaybackError::Vlc(error.to_string()))?;
        match input {
            EngineInput::Uri(uri) => player.play_uri(&uri),
            EngineInput::Timeshift {
                cursor,
                bitrate_bits_per_second,
            } => player.play_timeshift(cursor, bitrate_bits_per_second),
            EngineInput::Recording {
                cursor,
                growing,
                paused,
            } => player.play_recording_cursor(cursor, growing, paused),
            EngineInput::TransportStream(_) => Err(crate::vlc::VlcError::Timeshift(
                "raw TS reader input is not yet adapted to VLC callbacks".into(),
            )),
        }
        .map_err(|error| PlaybackError::Vlc(error.to_string()))?;
        let player = Arc::new(Mutex::new(player));
        let worker_player = player.clone();
        let worker_cancelled = cancelled.clone();
        let output_dropped = Arc::new(AtomicU64::new(0));
        let worker_output_dropped = output_dropped.clone();
        let worker = thread::Builder::new()
            .name("cosmic-tv-vlc-publish".into())
            .spawn(move || {
                // VLC's callback owns frame production. This lightweight worker
                // only observes the latest-frame slot and never queues history.
                // Publish each decoded frame at most once; when the sink drops
                // it, move on to the next frame instead of retrying stale video.
                let mut last_sequence = 0;
                while !cancellation_requested(&worker_cancelled) {
                    if let Ok(player) = worker_player.try_lock()
                        && let Some(frame) = player.latest_frame()
                        && frame.sequence != last_sequence
                    {
                        if frame.sequence > last_sequence.saturating_add(1) {
                            worker_output_dropped
                                .fetch_add(frame.sequence - last_sequence - 1, Ordering::Relaxed);
                        }
                        last_sequence = frame.sequence;
                        match output.try_publish(EngineOutput::Video(frame)) {
                            PublishResult::Accepted => {}
                            PublishResult::Dropped => {
                                worker_output_dropped.fetch_add(1, Ordering::Relaxed);
                            }
                            PublishResult::Closed => break,
                        }
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            })
            .map_err(|error| PlaybackError::Vlc(format!("video publisher thread: {error}")))?;

        Ok(Box::new(VlcEngineSession {
            player,
            cancelled,
            worker: Some(worker),
            output_dropped,
        }))
    }
}

pub struct VlcEngineSession {
    player: Arc<Mutex<VlcPlayer>>,
    cancelled: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    output_dropped: Arc<AtomicU64>,
}

impl EngineSession for VlcEngineSession {
    fn stop(&mut self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if let Ok(mut player) = self.player.lock() {
            player.stop();
        }
    }

    fn set_paused(&mut self, paused: bool) -> Result<(), PlaybackError> {
        self.player
            .lock()
            .map_err(|_| PlaybackError::Vlc("player lock poisoned".into()))?
            .set_paused(paused);
        Ok(())
    }

    fn seek_ns(&mut self, position_ns: u64) -> Result<(), PlaybackError> {
        self.player
            .lock()
            .map_err(|_| PlaybackError::Vlc("player lock poisoned".into()))?
            .seek_ms(position_ns / 1_000_000);
        Ok(())
    }

    fn set_volume(&mut self, volume: f64) -> Result<(), PlaybackError> {
        self.player
            .lock()
            .map_err(|_| PlaybackError::Vlc("player lock poisoned".into()))?
            .set_volume(volume)
            .map_err(|error| PlaybackError::Vlc(error.to_string()))
    }

    fn set_muted(&mut self, muted: bool) -> Result<(), PlaybackError> {
        self.player
            .lock()
            .map_err(|_| PlaybackError::Vlc("player lock poisoned".into()))?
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
            .map_err(|_| PlaybackError::Vlc("player lock poisoned".into()))?
            .set_equalizer(enabled, preamp_db, bands_db)
            .map_err(|error| PlaybackError::Vlc(error.to_string()))
    }

    fn timeshift_progress(&self) -> Option<(u64, u64, u64, u64)> {
        self.player.try_lock().ok()?.timeshift_progress()
    }

    fn seek_timeshift_relative(&mut self, seconds: i64) -> Result<u64, PlaybackError> {
        self.player
            .lock()
            .map_err(|_| PlaybackError::Vlc("player lock poisoned".into()))?
            .seek_timeshift_relative(seconds)
            .map_err(|error| PlaybackError::Vlc(error.to_string()))
    }

    fn seek_timeshift_bytes(&mut self, offset: u64) -> Result<u64, PlaybackError> {
        self.player
            .lock()
            .map_err(|_| PlaybackError::Vlc("player lock poisoned".into()))?
            .seek_timeshift_bytes(offset)
            .map_err(|error| PlaybackError::Vlc(error.to_string()))
    }

    fn recording_progress(&self) -> Option<(u64, u64, u64)> {
        self.player.try_lock().ok()?.recording_progress()
    }

    fn seek_recording_bytes(&mut self, offset: u64) -> Result<u64, PlaybackError> {
        self.player
            .lock()
            .map_err(|_| PlaybackError::Vlc("player lock poisoned".into()))?
            .seek_recording_bytes(offset)
            .map_err(|error| PlaybackError::Vlc(error.to_string()))
    }

    fn media_position_ms(&self) -> Option<u64> {
        self.player.try_lock().ok()?.position_ms()
    }

    fn media_duration_ms(&self) -> Option<u64> {
        self.player.try_lock().ok()?.duration_ms()
    }

    fn video_age(&self) -> Option<Duration> {
        self.player.try_lock().ok()?.video_age()
    }

    fn latest_frame(&self) -> Option<crate::VideoFrame> {
        self.player.try_lock().ok()?.latest_frame()
    }

    fn frame_summary(&self) -> Option<String> {
        self.player
            .try_lock()
            .ok()
            .map(|player| player.frame_summary())
    }

    fn set_teletext_page(&mut self, page: u16) {
        if let Ok(player) = self.player.lock() {
            player.set_teletext_page(page);
        }
    }

    fn set_teletext_transparent(&mut self, transparent: bool) {
        if let Ok(player) = self.player.lock() {
            player.set_teletext_transparent(transparent);
        }
    }

    fn poll_error(&self) -> Option<String> {
        self.player.try_lock().ok()?.poll_error()
    }

    fn diagnostics(&self) -> Vec<String> {
        let mut entries = self
            .player
            .try_lock()
            .map(|player| player.diagnostics())
            .unwrap_or_default();
        entries.push(format!(
            "libVLC latest-frame handoff drops: {}",
            self.output_dropped.load(Ordering::Relaxed)
        ));
        entries
    }
}

impl Drop for VlcEngineSession {
    fn drop(&mut self) {
        self.stop();
    }
}
