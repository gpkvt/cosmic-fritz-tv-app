//! GStreamer adapter implementing the independent engine plugin contract.
//!
//! The GStreamer pipeline owns URI ingest, demux, decode, synchronization
//! and native audio output. The adapter publishes only fresh decoded frames.

use crate::{
    EngineCapabilities, EngineInput, EngineOutput, EngineOutputKind, EngineOutputSink,
    EnginePlugin, EngineSession, PlaybackError, PublishResult, Player, cancellation_requested,
};
use std::sync::{Arc, Mutex, atomic::AtomicBool};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub struct GStreamerEnginePlugin;

impl EnginePlugin for GStreamerEnginePlugin {
    fn id(&self) -> &'static str { "gstreamer" }
    fn display_name(&self) -> &'static str { "GStreamer" }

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
        let EngineInput::Uri(uri) = input else {
            return Err(PlaybackError::BackendUnavailable(
                "GStreamer plugin currently accepts URI input; SAT>IP TS input remains on the legacy host",
            ));
        };
        let mut player = Player::new()?;
        player.play_uri(&uri)?;
        let player = Arc::new(Mutex::new(player));
        let worker_player = player.clone();
        let worker_cancelled = cancelled.clone();
        let worker = thread::Builder::new()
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
        Ok(Box::new(GStreamerEngineSession { player, cancelled, worker: Some(worker) }))
    }
}

pub struct GStreamerEngineSession {
    player: Arc<Mutex<Player>>,
    cancelled: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl EngineSession for GStreamerEngineSession {
    fn stop(&mut self) {
        self.cancelled.store(true, std::sync::atomic::Ordering::Release);
        if let Some(worker) = self.worker.take() { let _ = worker.join(); }
        if let Ok(mut player) = self.player.lock() { player.stop(); }
    }

    fn set_paused(&mut self, paused: bool) -> Result<(), PlaybackError> {
        self.player.lock().map_err(|_| PlaybackError::Pipeline("player lock poisoned".into()))?.set_paused(paused);
        Ok(())
    }

    fn seek_ns(&mut self, position_ns: u64) -> Result<(), PlaybackError> {
        self.player.lock().map_err(|_| PlaybackError::Pipeline("player lock poisoned".into()))?.seek_media_ms(position_ns / 1_000_000);
        Ok(())
    }

    fn set_volume(&mut self, volume: f64) -> Result<(), PlaybackError> {
        self.player.lock().map_err(|_| PlaybackError::Pipeline("player lock poisoned".into()))?.set_volume(volume);
        Ok(())
    }

    fn set_muted(&mut self, muted: bool) -> Result<(), PlaybackError> {
        self.player.lock().map_err(|_| PlaybackError::Pipeline("player lock poisoned".into()))?.set_muted(muted);
        Ok(())
    }

    fn video_age(&self) -> Option<Duration> {
        self.player.try_lock().ok()?.appsink_age()
    }

    fn latest_frame(&self) -> Option<crate::VideoFrame> {
        self.player.try_lock().ok()?.latest_frame()
    }

    fn set_teletext_page(&mut self, page: u16) {
        if let Ok(player) = self.player.lock() { player.set_teletext_page(page); }
    }

    fn set_teletext_transparent(&mut self, transparent: bool) {
        if let Ok(player) = self.player.lock() { player.set_teletext_transparent(transparent); }
    }

    fn poll_error(&self) -> Option<String> {
        self.player.try_lock().ok()?.poll_error()
    }

    fn diagnostics(&self) -> Vec<String> {
        self.poll_error().into_iter().collect()
    }
}

impl Drop for GStreamerEngineSession {
    fn drop(&mut self) { self.stop(); }
}
