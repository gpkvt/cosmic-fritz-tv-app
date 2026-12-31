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
    atomic::AtomicBool,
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
        let mut player = VlcPlayer::new().map_err(|error| PlaybackError::Vlc(error.to_string()))?;
        match input {
            EngineInput::Uri(uri) => player.play_uri(&uri),
            EngineInput::Timeshift { cursor, bitrate_bits_per_second } => {
                player.play_timeshift(cursor, bitrate_bits_per_second)
            }
            EngineInput::Recording { cursor, growing, paused } => {
                player.play_recording_cursor(cursor, growing, paused)
            }
            EngineInput::TransportStream(_) => Err(crate::vlc::VlcError::Timeshift(
                "raw TS reader input is not yet adapted to VLC callbacks".into(),
            )),
        }.map_err(|error| PlaybackError::Vlc(error.to_string()))?;
        let player = Arc::new(Mutex::new(player));
        let worker_player = player.clone();
        let worker_cancelled = cancelled.clone();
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
                        last_sequence = frame.sequence;
                        if output.try_publish(EngineOutput::Video(frame)) == PublishResult::Closed {
                            break;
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
        }))
    }
}

pub struct VlcEngineSession {
    player: Arc<Mutex<VlcPlayer>>,
    cancelled: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl EngineSession for VlcEngineSession {
    fn stop(&mut self) {
        self.cancelled.store(true, std::sync::atomic::Ordering::Release);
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

    fn diagnostics(&self) -> Vec<String> {
        self.player
            .try_lock()
            .ok()
            .and_then(|player| player.poll_error())
            .into_iter()
            .collect()
    }
}

impl Drop for VlcEngineSession {
    fn drop(&mut self) {
        self.stop();
    }
}
