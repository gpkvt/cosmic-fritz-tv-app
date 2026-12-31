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
            outputs: &[EngineOutputKind::Audio, EngineOutputKind::Video],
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

    fn diagnostics(&self) -> Vec<String> {
        self.player.try_lock().ok().and_then(|player| player.poll_error()).into_iter().collect()
    }
}

impl Drop for GStreamerEngineSession {
    fn drop(&mut self) { self.stop(); }
}
