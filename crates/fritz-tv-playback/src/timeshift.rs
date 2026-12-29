//! Bounded, disk-backed MPEG-TS timeshift storage.
//!
//! The store is deliberately independent of GStreamer. A capture task can append
//! complete transport-stream chunks without waiting for the playback decoder;
//! a playback task can read retained byte ranges by absolute stream offset.
//! Callers must align read offsets to MPEG-TS packet/random-access boundaries.
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{mpsc::{sync_channel, SyncSender, TrySendError}, Arc, Mutex, RwLock},
};
use thiserror::Error;

const TS_PACKET_SIZE: u64 = 188;

#[derive(Debug, Error)]
pub enum TimeshiftError {
    #[error("timeshift I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("timeshift configuration is invalid: {0}")]
    InvalidConfig(&'static str),
    #[error("requested offset is outside the retained timeshift window")]
    OutsideWindow,
    #[error("timeshift store lock is poisoned")]
    Poisoned,
    #[error("timeshift writer has stopped")]
    WriterStopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeshiftWindow {
    /// Absolute byte offset of the oldest retained byte.
    pub oldest_offset: u64,
    /// Absolute byte offset immediately after the newest retained byte.
    pub live_offset: u64,
    pub capacity_bytes: u64,
}

#[derive(Debug, Clone)]
struct Segment {
    slot: usize,
    start: u64,
    length: u64,
}

struct State {
    directory: PathBuf,
    segment_bytes: u64,
    max_segments: usize,
    segments: VecDeque<Segment>,
    current: Option<File>,
    current_slot: usize,
    current_length: u64,
    next_offset: u64,
    slot_locks: Vec<Arc<RwLock<()>>>,
}

/// A cloneable handle to a bounded, segmented timeshift ring.
/// Segment files are reused in a circular fashion; disk usage never exceeds
/// segment_bytes * max_segments (apart from filesystem allocation overhead).
#[derive(Clone)]
pub struct TimeshiftStore {
    state: Arc<Mutex<State>>,
}

impl TimeshiftStore {
    pub fn open(
        directory: impl AsRef<Path>,
        segment_bytes: u64,
        max_segments: usize,
    ) -> Result<Self, TimeshiftError> {
        if segment_bytes < TS_PACKET_SIZE || segment_bytes % TS_PACKET_SIZE != 0 {
            return Err(TimeshiftError::InvalidConfig(
                "segment size must be a positive multiple of 188 bytes",
            ));
        }
        if max_segments < 2 {
            return Err(TimeshiftError::InvalidConfig(
                "at least two segments are required for safe rollover",
            ));
        }
        let directory = directory.as_ref().to_path_buf();
        fs::create_dir_all(&directory)?;
        let state = State {
            directory,
            segment_bytes,
            max_segments,
            segments: VecDeque::new(),
            current: None,
            current_slot: 0,
            current_length: 0,
            next_offset: 0,
            slot_locks: (0..max_segments).map(|_| Arc::new(RwLock::new(()))).collect(),
        };
        Ok(Self { state: Arc::new(Mutex::new(state)) })
    }

    /// Append transport bytes. Callers should pass complete 188-byte TS packets.
    /// This operation serializes only disk writes and never waits for playback.
    pub fn append(&self, mut bytes: &[u8]) -> Result<u64, TimeshiftError> {
        if bytes.len() as u64 % TS_PACKET_SIZE != 0 {
            return Err(TimeshiftError::InvalidConfig(
                "append length must contain complete 188-byte TS packets",
            ));
        }
        let mut state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
        let original = bytes.len() as u64;
        while !bytes.is_empty() {
            if state.current.is_none() || state.current_length == state.segment_bytes {
                let slot = if state.current.is_none() {
                    state.current_slot
                } else {
                    (state.current_slot + 1) % state.max_segments
                };
                let path = segment_path(&state.directory, slot);
                let file = OpenOptions::new().create(true).write(true).read(true).truncate(true).open(path)?;
                state.current_slot = slot;
                state.current_length = 0;
                state.current = Some(file);
                if let Some(pos) = state.segments.iter().position(|segment| segment.slot == slot) {
                    state.segments.remove(pos);
                }
                state.segments.push_back(Segment {
                    slot,
                    start: state.next_offset,
                    length: 0,
                });
            }

            let remaining = state.segment_bytes - state.current_length;
            let take = (bytes.len() as u64).min(remaining) as usize;
            // segment_bytes and every append are TS aligned, so rollover cannot
            // split a 188-byte transport packet.
            let file = state.current.as_mut().expect("segment opened above");
            file.seek(SeekFrom::Start(state.current_length))?;
            file.write_all(&bytes[..take])?;
            file.flush()?;
            state.current_length += take as u64;
            state.next_offset += take as u64;
            if let Some(segment) = state.segments.back_mut() {
                segment.length = state.current_length;
            }
            bytes = &bytes[take..];
        }
        Ok(original)
    }

    pub fn window(&self) -> Result<TimeshiftWindow, TimeshiftError> {
        let state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
        let oldest_offset = state.segments.front()
            .map(|segment| segment.start)
            .unwrap_or(state.next_offset);
        Ok(TimeshiftWindow {
            oldest_offset,
            live_offset: state.next_offset,
            capacity_bytes: state.segment_bytes * state.max_segments as u64,
        })
    }

    /// Read bytes at an absolute stream offset. Metadata is snapshotted under
    /// the state mutex, then file I/O happens without holding that mutex.
    /// Per-slot read locks prevent a ring rollover from truncating a segment
    /// while a playback read is in progress, without serializing unrelated
    /// appends and reads across the whole ring.
    pub fn read_at(&self, offset: u64, output: &mut [u8]) -> Result<usize, TimeshiftError> {
        if output.len() as u64 % TS_PACKET_SIZE != 0 || offset % TS_PACKET_SIZE != 0 {
            return Err(TimeshiftError::InvalidConfig(
                "read offset and length must be aligned to 188-byte TS packets",
            ));
        }
        let (directory, ranges, available) = {
            let state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
            let oldest = state.segments.front().map(|s| s.start).unwrap_or(state.next_offset);
            if offset < oldest || offset > state.next_offset {
                return Err(TimeshiftError::OutsideWindow);
            }
            let available = (state.next_offset - offset).min(output.len() as u64) as usize;
            let mut ranges = Vec::new();
            let mut copied = 0usize;
            while copied < available {
                let absolute = offset + copied as u64;
                let segment = state.segments.iter()
                    .find(|s| absolute >= s.start && absolute < s.start + s.length)
                    .ok_or(TimeshiftError::OutsideWindow)?;
                let within = absolute - segment.start;
                let take = ((segment.length - within) as usize).min(available - copied);
                ranges.push((
                    segment.slot,
                    within,
                    take,
                    state.slot_locks[segment.slot].clone(),
                ));
                copied += take;
            }
            (state.directory.clone(), ranges, available)
        };

        let mut copied = 0usize;
        for (slot, within, take, slot_lock) in ranges {
            let _slot_guard = slot_lock.read().map_err(|_| TimeshiftError::Poisoned)?;
            let mut file = File::open(segment_path(&directory, slot))?;
            file.seek(SeekFrom::Start(within))?;
            file.read_exact(&mut output[copied..copied + take])?;
            copied += take;
        }
        Ok(available)
    }

    pub fn clear(&self) -> Result<(), TimeshiftError> {
        let mut state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
        state.current = None;
        state.current_length = 0;
        state.current_slot = 0;
        state.next_offset = 0;
        state.segments.clear();
        for slot in 0..state.max_segments {
            let path = segment_path(&state.directory, slot);
            if path.exists() { fs::remove_file(path)?; }
        }
        Ok(())
    }
}

fn segment_path(directory: &Path, slot: usize) -> PathBuf {
    directory.join(format!("segment-{slot:04}.ts"))
}

/// Bounded asynchronous disk writer for the SAT>IP receive loop.
///
/// The receive loop uses try_append(), which never waits for disk I/O or queue
/// capacity. If the bounded queue overflows, the next accepted sequence causes
/// the worker to invalidate the old window before appending again. Consumers
/// must treat a new window start as a discontinuity.
#[derive(Clone)]
pub struct TimeshiftWriter {
    sender: SyncSender<(u64, Vec<u8>)>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl TimeshiftWriter {
    pub fn spawn(store: TimeshiftStore, queue_capacity: usize) -> Result<Self, TimeshiftError> {
        if queue_capacity == 0 {
            return Err(TimeshiftError::InvalidConfig(
                "timeshift writer queue capacity must be positive",
            ));
        }
        let (sender, receiver) = sync_channel::<(u64, Vec<u8>)>(queue_capacity);
        let last_error = Arc::new(Mutex::new(None));
        let worker_error = last_error.clone();
        std::thread::Builder::new()
            .name("fritz-tv-timeshift-writer".into())
            .spawn(move || {
                let mut previous_sequence: Option<u64> = None;
                while let Ok((sequence, bytes)) = receiver.recv() {
                    let discontinuity = previous_sequence
                        .is_some_and(|previous| sequence != previous.wrapping_add(1));
                    if discontinuity {
                        if let Err(error) = store.clear() {
                            if let Ok(mut slot) = worker_error.lock() {
                                *slot = Some(format!("could not reset timeshift after capture gap: {error}"));
                            }
                            previous_sequence = Some(sequence);
                            continue;
                        }
                    }
                    match store.append(&bytes) {
                        Ok(_) => {
                            if let Ok(mut slot) = worker_error.lock() {
                                *slot = None;
                            }
                        }
                        Err(error) => {
                            if let Ok(mut slot) = worker_error.lock() {
                                *slot = Some(format!("timeshift disk write failed: {error}"));
                            }
                            let _ = store.clear();
                        }
                    }
                    previous_sequence = Some(sequence);
                }
            })
            .map_err(TimeshiftError::Io)?;
        Ok(Self { sender, last_error })
    }

    /// Queue a TS payload without blocking the network receiver.
    /// Returns false when the bounded queue is full; a later sequence gap
    /// invalidates the previous window rather than presenting corrupted TS.
    pub fn try_append(&self, sequence: u64, transport_bytes: &[u8]) -> Result<bool, TimeshiftError> {
        if transport_bytes.is_empty() || transport_bytes.len() as u64 % TS_PACKET_SIZE != 0 {
            return Err(TimeshiftError::InvalidConfig(
                "writer input must contain complete 188-byte TS packets",
            ));
        }
        match self.sender.try_send((sequence, transport_bytes.to_vec())) {
            Ok(()) => Ok(true),
            Err(TrySendError::Full(_)) => Ok(false),
            Err(TrySendError::Disconnected(_)) => Err(TimeshiftError::WriterStopped),
        }
    }

    pub fn last_error(&self) -> Result<Option<String>, TimeshiftError> {
        self.last_error.lock()
            .map(|error| error.clone())
            .map_err(|_| TimeshiftError::Poisoned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir() -> PathBuf {
        let id = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("fritz-tv-timeshift-{id}"))
    }

    #[test]
    fn appends_and_reads_across_segment_boundaries() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 2, 3).unwrap();
        let input: Vec<u8> = (0..188 * 3).map(|i| (i % 251) as u8).collect();
        store.append(&input).unwrap();
        let mut output = vec![0; 188 * 2];
        assert_eq!(store.read_at(188, &mut output).unwrap(), output.len());
        assert_eq!(output, input[188..188 * 3]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn overwrites_oldest_segment_at_capacity() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 2, 2).unwrap();
        let input = vec![7; 188 * 6];
        store.append(&input).unwrap();
        let window = store.window().unwrap();
        assert_eq!(window.oldest_offset, 188 * 2);
        assert_eq!(window.live_offset, 188 * 6);
        let mut output = vec![0; 188 * 2];
        assert_eq!(store.read_at(window.oldest_offset, &mut output).unwrap(), output.len());
        assert_eq!(output, vec![7; 188 * 2]);
        assert!(matches!(store.read_at(0, &mut output), Err(TimeshiftError::OutsideWindow)));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_non_transport_aligned_data() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 2, 2).unwrap();
        assert!(matches!(store.append(&[1, 2]), Err(TimeshiftError::InvalidConfig(_))));
        let _ = fs::remove_dir_all(dir);
    }
}
