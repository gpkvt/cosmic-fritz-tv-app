//! Bounded, disk-backed MPEG-TS timeshift storage.
//!
//! The store is deliberately independent of GStreamer. A capture task can append
//! complete transport-stream chunks without waiting for the playback decoder;
//! a playback task can read retained byte ranges by absolute stream offset.
//! Callers must align read offsets to MPEG-TS packet/random-access boundaries.
use std::{
    collections::VecDeque,
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{SyncSender, TrySendError, sync_channel},
    },
    time::{Duration, Instant},
};
use thiserror::Error;

const TS_PACKET_SIZE: u64 = 188;
const UNLIMITED_FREE_SPACE_RESERVE_BYTES: u64 = 25_000_000_000;
const FREE_SPACE_CHECK_INTERVAL: Duration = Duration::from_secs(1);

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
    #[error("timeshift writer belongs to an obsolete channel session")]
    StaleSession,
    #[error("unlimited timeshift segment index exhausted")]
    SegmentIndexExhausted,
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
    unlimited: bool,
    segments: VecDeque<Segment>,
    current: Option<File>,
    current_slot: usize,
    current_length: u64,
    next_offset: u64,
    random_access_offsets: VecDeque<u64>,
    generation: u64,
    last_space_check: Instant,
}

/// A cloneable handle to a segmented timeshift store.
/// Bounded mode reuses segment files as a circular ring. Unlimited mode appends
/// uniquely numbered segments and retains the complete current channel session.
#[derive(Clone)]
pub struct TimeshiftStore {
    state: Arc<Mutex<State>>,
}

impl TimeshiftStore {
    // Keep explicit TS packet-alignment checks in this storage boundary.
    #[allow(clippy::manual_is_multiple_of)]
    pub fn open(
        directory: impl AsRef<Path>,
        segment_bytes: u64,
        max_segments: usize,
    ) -> Result<Self, TimeshiftError> {
        Self::open_with_unlimited(directory, segment_bytes, max_segments, false)
    }

    #[allow(clippy::manual_is_multiple_of)]
    pub fn open_with_unlimited(
        directory: impl AsRef<Path>,
        segment_bytes: u64,
        max_segments: usize,
        unlimited: bool,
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
        if unlimited {
            remove_segment_files(&directory)?;
        }
        let state = State {
            directory,
            segment_bytes,
            max_segments,
            unlimited,
            segments: VecDeque::new(),
            current: None,
            current_slot: 0,
            current_length: 0,
            next_offset: 0,
            random_access_offsets: VecDeque::new(),
            generation: 0,
            last_space_check: Instant::now() - FREE_SPACE_CHECK_INTERVAL,
        };
        Ok(Self {
            state: Arc::new(Mutex::new(state)),
        })
    }

    /// Reconfigure this shared store in place. Existing writer handles are
    /// invalidated by a generation change, preventing old and new channel
    /// sessions from interleaving even when the directory remains the same.
    #[allow(clippy::manual_is_multiple_of)]
    pub fn reconfigure(
        &self,
        directory: impl AsRef<Path>,
        segment_bytes: u64,
        max_segments: usize,
    ) -> Result<(), TimeshiftError> {
        self.reconfigure_with_unlimited(directory, segment_bytes, max_segments, false)
    }

    #[allow(clippy::manual_is_multiple_of)]
    pub fn reconfigure_with_unlimited(
        &self,
        directory: impl AsRef<Path>,
        segment_bytes: u64,
        max_segments: usize,
        unlimited: bool,
    ) -> Result<(), TimeshiftError> {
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
        let mut state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
        state.generation = state.generation.wrapping_add(1);
        reset_store_state(&mut state)?;
        state.directory = directory;
        state.segment_bytes = segment_bytes;
        state.max_segments = max_segments;
        state.unlimited = unlimited;
        if unlimited {
            remove_segment_files(&state.directory)?;
        }
        state.current_slot = 0;
        reset_store_state(&mut state)?;
        Ok(())
    }

    /// Append transport bytes for callers that manage the store directly.
    pub fn append(&self, bytes: &[u8]) -> Result<u64, TimeshiftError> {
        let generation = self.generation()?;
        self.append_for_generation(generation, bytes)
    }

    fn generation(&self) -> Result<u64, TimeshiftError> {
        self.state
            .lock()
            .map(|state| state.generation)
            .map_err(|_| TimeshiftError::Poisoned)
    }

    // Preserve the explicit 188-byte packet framing checks in the writer path.
    #[allow(clippy::manual_is_multiple_of)]
    fn append_for_generation(
        &self,
        generation: u64,
        mut bytes: &[u8],
    ) -> Result<u64, TimeshiftError> {
        if bytes.len() as u64 % TS_PACKET_SIZE != 0 {
            return Err(TimeshiftError::InvalidConfig(
                "append length must contain complete 188-byte TS packets",
            ));
        }
        let mut state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
        if state.generation != generation {
            return Err(TimeshiftError::StaleSession);
        }
        if state.unlimited && state.last_space_check.elapsed() >= FREE_SPACE_CHECK_INTERVAL {
            state.last_space_check = Instant::now();
            let free_bytes = available_bytes(&state.directory);
            enforce_free_space_reserve(&mut state, free_bytes)?;
        }
        let original = bytes.len() as u64;
        while !bytes.is_empty() {
            let needs_new_segment =
                state.current.is_none() || state.current_length == state.segment_bytes;
            if needs_new_segment {
                let slot = if state.current.is_none() {
                    state.current_slot
                } else if state.unlimited {
                    state.current_slot
                        .checked_add(1)
                        .ok_or(TimeshiftError::SegmentIndexExhausted)?
                } else {
                    (state.current_slot + 1) % state.max_segments
                };
                let path = segment_path(&state.directory, slot);
                let file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .read(true)
                    .truncate(true)
                    .open(path)?;
                state.current_slot = slot;
                state.current_length = 0;
                state.current = Some(file);
                if !state.unlimited
                    && let Some(pos) = state
                        .segments
                        .iter()
                        .position(|segment| segment.slot == slot)
                {
                    state.segments.remove(pos);
                }
                let segment_start = state.next_offset;
                state.segments.push_back(Segment {
                    slot,
                    start: segment_start,
                    length: 0,
                });
            }

            let remaining = state.segment_bytes - state.current_length;
            let take = (bytes.len() as u64).min(remaining) as usize;
            let base_offset = state.next_offset;
            for (index, packet) in bytes[..take]
                .as_chunks::<{ TS_PACKET_SIZE as usize }>()
                .0
                .iter()
                .enumerate()
            {
                if has_random_access_indicator(packet) {
                    state
                        .random_access_offsets
                        .push_back(base_offset + index as u64 * TS_PACKET_SIZE);
                    while state.random_access_offsets.len() > 100_000 {
                        state.random_access_offsets.pop_front();
                    }
                }
            }

            let write_offset = state.current_length;
            let file = state.current.as_mut().expect("segment opened above");
            file.seek(SeekFrom::Start(write_offset))?;
            file.write_all(&bytes[..take])?;
            file.flush()?;
            state.current_length += take as u64;
            state.next_offset += take as u64;
            let current_length = state.current_length;
            if let Some(segment) = state.segments.back_mut() {
                segment.length = current_length;
            }
            let oldest = state
                .segments
                .front()
                .map(|segment| segment.start)
                .unwrap_or(state.next_offset);
            while state
                .random_access_offsets
                .front()
                .is_some_and(|offset| *offset < oldest)
            {
                state.random_access_offsets.pop_front();
            }
            bytes = &bytes[take..];
        }
        Ok(original)
    }

    /// Whether append-only retention is still active. The store automatically
    /// switches to a bounded circular window when free space reaches the
    /// 25 GB safety reserve.
    pub fn unlimited(&self) -> Result<bool, TimeshiftError> {
        self.state
            .lock()
            .map(|state| state.unlimited)
            .map_err(|_| TimeshiftError::Poisoned)
    }

    pub fn window(&self) -> Result<TimeshiftWindow, TimeshiftError> {
        let state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
        let oldest_offset = state
            .segments
            .front()
            .map(|segment| segment.start)
            .unwrap_or(state.next_offset);
        Ok(TimeshiftWindow {
            oldest_offset,
            live_offset: state.next_offset,
            capacity_bytes: if state.unlimited {
                u64::MAX
            } else {
                state.segment_bytes * state.max_segments as u64
            },
        })
    }

    /// Read bytes at an absolute stream offset. The state lock protects the
    /// segment map and file slot from being overwritten during this small read.
    /// Network reception remains non-blocking because only the disk-writer worker
    /// and playback reader contend for this lock.
    #[allow(clippy::manual_is_multiple_of)]
    pub fn read_at(&self, offset: u64, output: &mut [u8]) -> Result<usize, TimeshiftError> {
        if output.len() as u64 % TS_PACKET_SIZE != 0 || offset % TS_PACKET_SIZE != 0 {
            return Err(TimeshiftError::InvalidConfig(
                "read offset and length must be aligned to 188-byte TS packets",
            ));
        }
        let state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
        let oldest = state
            .segments
            .front()
            .map(|s| s.start)
            .unwrap_or(state.next_offset);
        if offset < oldest || offset > state.next_offset {
            return Err(TimeshiftError::OutsideWindow);
        }
        let available = (state.next_offset - offset).min(output.len() as u64) as usize;
        let mut copied = 0usize;
        while copied < available {
            let absolute = offset + copied as u64;
            let segment = state
                .segments
                .iter()
                .find(|s| absolute >= s.start && absolute < s.start + s.length)
                .ok_or(TimeshiftError::OutsideWindow)?;
            let within = absolute - segment.start;
            let take = ((segment.length - within) as usize).min(available - copied);
            let mut file = File::open(segment_path(&state.directory, segment.slot))?;
            file.seek(SeekFrom::Start(within))?;
            file.read_exact(&mut output[copied..copied + take])?;
            copied += take;
        }
        Ok(available)
    }

    /// Return the most recent transport random-access hint at or before offset.
    /// Not all broadcasters set this adaptation-field flag; callers must retain
    /// their packet-aligned fallback when no hint is available.
    pub fn nearest_random_access(&self, offset: u64) -> Result<Option<u64>, TimeshiftError> {
        let state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
        Ok(state
            .random_access_offsets
            .iter()
            .copied()
            .take_while(|candidate| *candidate <= offset)
            .last())
    }

    /// Start a new channel session, invalidating all older writer handles.
    fn begin_session(&self) -> Result<u64, TimeshiftError> {
        let mut state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
        state.generation = state.generation.wrapping_add(1);
        reset_store_state(&mut state)?;
        Ok(state.generation)
    }

    /// Clear the ring and invalidate all existing writer handles.
    pub fn clear(&self) -> Result<(), TimeshiftError> {
        let mut state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
        state.generation = state.generation.wrapping_add(1);
        reset_store_state(&mut state)
    }
}

fn available_bytes(directory: &Path) -> Option<u64> {
    let path = CString::new(directory.as_os_str().as_bytes()).ok()?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: path is a valid NUL-terminated C string and stats points to writable storage.
    let result = unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) };
    if result != 0 {
        return None;
    }
    // SAFETY: statvfs initialized stats when it returned success.
    let stats = unsafe { stats.assume_init() };
    let bytes = u128::from(stats.f_bavail).checked_mul(u128::from(stats.f_frsize))?;
    u64::try_from(bytes).ok()
}

fn enforce_free_space_reserve(
    state: &mut State,
    available: Option<u64>,
) -> Result<(), TimeshiftError> {
    if state.unlimited
        && available.is_none_or(|bytes| bytes <= UNLIMITED_FREE_SPACE_RESERVE_BYTES)
    {
        switch_to_bounded(state)?;
    }
    Ok(())
}

fn switch_to_bounded(state: &mut State) -> Result<(), TimeshiftError> {
    if !state.unlimited {
        return Ok(());
    }

    let had_current = state.current.take().is_some();
    // Do not let the fallback circular buffer consume more disk than the
    // history already retained when the free-space reserve was reached.
    state.max_segments = state.max_segments.min(state.segments.len().max(2));
    let retain_from = state.segments.len().saturating_sub(state.max_segments);
    let previous_segments = std::mem::take(&mut state.segments);
    let mut retained = Vec::with_capacity(previous_segments.len().saturating_sub(retain_from));
    for (index, segment) in previous_segments.into_iter().enumerate() {
        if index < retain_from {
            let path = segment_path(&state.directory, segment.slot);
            if path.exists() {
                fs::remove_file(path)?;
            }
        } else {
            retained.push(segment);
        }
    }

    let mut temporary_paths = Vec::with_capacity(retained.len());
    for (index, segment) in retained.iter().enumerate() {
        let source = segment_path(&state.directory, segment.slot);
        let temporary = state.directory.join(format!(
            ".timeshift-reserve-{}-{index}.tmp",
            std::process::id()
        ));
        if temporary.exists() {
            fs::remove_file(&temporary)?;
        }
        fs::rename(source, &temporary)?;
        temporary_paths.push(temporary);
    }

    for (index, (segment, temporary)) in retained.iter_mut().zip(temporary_paths).enumerate() {
        let destination = segment_path(&state.directory, index);
        if destination.exists() {
            fs::remove_file(&destination)?;
        }
        fs::rename(temporary, destination)?;
        segment.slot = index;
    }

    state.segments = retained.into();
    state.current_slot = state.segments.back().map(|segment| segment.slot).unwrap_or(0);
    state.unlimited = false;

    if had_current {
        let path = segment_path(&state.directory, state.current_slot);
        state.current = Some(
            OpenOptions::new()
                .create(true)
                .write(true)
                .read(true)
                .open(path)?,
        );
    }

    let oldest = state.segments.front().map(|segment| segment.start).unwrap_or(state.next_offset);
    while state.random_access_offsets.front().is_some_and(|offset| *offset < oldest) {
        state.random_access_offsets.pop_front();
    }
    Ok(())
}

fn reset_store_state(state: &mut State) -> Result<(), TimeshiftError> {
    state.current = None;
    state.current_length = 0;
    state.current_slot = 0;
    state.next_offset = 0;
    let retained_segments = std::mem::take(&mut state.segments);
    state.random_access_offsets.clear();
    if state.unlimited {
        for segment in retained_segments {
            let path = segment_path(&state.directory, segment.slot);
            if path.exists() {
                fs::remove_file(path)?;
            }
        }
    } else {
        for slot in 0..state.max_segments {
            let path = segment_path(&state.directory, slot);
            if path.exists() {
                fs::remove_file(path)?;
            }
        }
    }
    Ok(())
}

fn remove_segment_files(directory: &Path) -> Result<(), TimeshiftError> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(index) = name.strip_prefix("segment-").and_then(|name| name.strip_suffix(".ts")) else {
            continue;
        };
        if !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

fn has_random_access_indicator(packet: &[u8]) -> bool {
    if packet.len() != TS_PACKET_SIZE as usize || packet[0] != 0x47 {
        return false;
    }
    let adaptation_control = (packet[3] >> 4) & 0x03;
    if adaptation_control != 2 && adaptation_control != 3 {
        return false;
    }
    let adaptation_length = packet[4] as usize;
    adaptation_length >= 1 && 5 + adaptation_length <= packet.len() && packet[5] & 0x40 != 0
}

fn segment_path(directory: &Path, slot: usize) -> PathBuf {
    directory.join(format!("segment-{slot:04}.ts"))
}

/** A byte-aligned playback cursor over a timeshift ring.
 *
 * Positions are MPEG-TS packet offsets, not codec random-access points.
 * A playback engine must align a requested position to a preceding PAT/PMT
 * and video random-access frame before resuming decoded presentation.
 */
#[derive(Clone)]
pub struct TimeshiftCursor {
    store: TimeshiftStore,
    offset: u64,
}

impl TimeshiftCursor {
    pub fn at_live_edge(store: TimeshiftStore) -> Result<Self, TimeshiftError> {
        let offset = store.window()?.live_offset;
        Ok(Self { store, offset })
    }

    pub fn at_oldest(store: TimeshiftStore) -> Result<Self, TimeshiftError> {
        let offset = store.window()?.oldest_offset;
        Ok(Self { store, offset })
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn window(&self) -> Result<TimeshiftWindow, TimeshiftError> {
        self.store.window()
    }

    /// Move to an absolute MPEG-TS byte offset, clamped to the retained window.
    pub fn seek_to(&mut self, requested: u64) -> Result<u64, TimeshiftError> {
        let window = self.store.window()?;
        let aligned = requested - (requested % TS_PACKET_SIZE);
        let random_access = self.store.nearest_random_access(aligned)?;
        let target = random_access.unwrap_or(aligned);
        self.offset = target.clamp(window.oldest_offset, window.live_offset);
        Ok(self.offset)
    }

    /// Seek relative to the cursor using a caller-supplied bitrate estimate.
    /// The playback engine must subsequently align to a decodable frame.
    pub fn seek_seconds(
        &mut self,
        seconds: i64,
        bitrate_bits_per_second: u64,
    ) -> Result<u64, TimeshiftError> {
        let bytes_per_second = bitrate_bits_per_second / 8;
        let delta = bytes_per_second.saturating_mul(seconds.unsigned_abs());
        let requested = if seconds < 0 {
            self.offset.saturating_sub(delta)
        } else {
            self.offset.saturating_add(delta)
        };
        self.seek_to(requested)
    }

    pub fn go_live(&mut self) -> Result<u64, TimeshiftError> {
        let live = self.store.window()?.live_offset;
        self.offset = live;
        Ok(live)
    }

    /// Read the next whole-TS-packet chunk. Returns None at the live edge.
    /// If capture overwrote this cursor, clamp to the new oldest retained byte.
    pub fn read_next(&mut self, max_bytes: usize) -> Result<Option<Vec<u8>>, TimeshiftError> {
        let aligned_capacity = max_bytes as u64 / TS_PACKET_SIZE * TS_PACKET_SIZE;
        if aligned_capacity == 0 {
            return Err(TimeshiftError::InvalidConfig(
                "cursor read size must fit at least one 188-byte TS packet",
            ));
        }
        let window = self.store.window()?;
        if self.offset < window.oldest_offset || self.offset > window.live_offset {
            self.offset = window.oldest_offset;
        }
        if self.offset >= window.live_offset {
            return Ok(None);
        }
        let length = (window.live_offset - self.offset).min(aligned_capacity) as usize;
        let mut bytes = vec![0u8; length];
        let read = self.store.read_at(self.offset, &mut bytes)?;
        bytes.truncate(read);
        self.offset = self.offset.saturating_add(read as u64);
        Ok((read > 0).then_some(bytes))
    }

    pub fn buffered_seconds(&self, bitrate_bits_per_second: u64) -> u64 {
        if bitrate_bits_per_second == 0 {
            return 0;
        }
        self.store
            .window()
            .map(|window| {
                window
                    .live_offset
                    .saturating_sub(window.oldest_offset)
                    .saturating_mul(8)
                    / bitrate_bits_per_second
            })
            .unwrap_or(0)
    }

    pub fn behind_live_seconds(&self, bitrate_bits_per_second: u64) -> u64 {
        if bitrate_bits_per_second == 0 {
            return 0;
        }
        self.store
            .window()
            .map(|window| {
                window
                    .live_offset
                    .saturating_sub(self.offset)
                    .saturating_mul(8)
                    / bitrate_bits_per_second
            })
            .unwrap_or(0)
    }
}

/// Bounded asynchronous disk writer for the SAT>IP receive loop.
///
/// The receive loop uses try_append(), which never waits for disk I/O or queue
/// capacity. A full queue drops only the incoming chunk; already-retained rewind
/// history is preserved. Sequence numbers remain attached to queued chunks for
/// diagnostic correlation and do not trigger a ring reset.
#[derive(Clone)]
pub struct TimeshiftWriter {
    sender: SyncSender<(u64, Vec<u8>)>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl TimeshiftWriter {
    #[allow(clippy::collapsible_if)]
    pub fn spawn(store: TimeshiftStore, queue_capacity: usize) -> Result<Self, TimeshiftError> {
        if queue_capacity == 0 {
            return Err(TimeshiftError::InvalidConfig(
                "timeshift writer queue capacity must be positive",
            ));
        }
        // Invalidate queued writes from an older tuned service before starting
        // this writer, so two channel sessions can never interleave TS packets.
        let generation = store.begin_session()?;
        let (sender, receiver) = sync_channel::<(u64, Vec<u8>)>(queue_capacity);
        let last_error = Arc::new(Mutex::new(None));
        let worker_error = last_error.clone();
        std::thread::Builder::new()
            .name("fritz-tv-timeshift-writer".into())
            .spawn(move || {
                while let Ok((_sequence, bytes)) = receiver.recv() {
                    match store.append_for_generation(generation, &bytes) {
                        Ok(_) => {
                            if let Ok(mut slot) = worker_error.lock() {
                                *slot = None;
                            }
                        }
                        Err(error) => {
                            if matches!(error, TimeshiftError::StaleSession) {
                                break;
                            }
                            if let Ok(mut slot) = worker_error.lock() {
                                *slot = Some(format!("timeshift disk write failed: {error}"));
                            }
                        }
                    }
                }
            })
            .map_err(TimeshiftError::Io)?;
        Ok(Self { sender, last_error })
    }

    /// Queue a TS payload without blocking the network receiver.
    /// Returns false when the bounded queue is full; only this payload is dropped,
    /// while previously captured timeshift history remains available.
    #[allow(clippy::manual_is_multiple_of)]
    pub fn try_append(
        &self,
        sequence: u64,
        transport_bytes: &[u8],
    ) -> Result<bool, TimeshiftError> {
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
        self.last_error
            .lock()
            .map(|error| error.clone())
            .map_err(|_| TimeshiftError::Poisoned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir() -> PathBuf {
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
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
        assert_eq!(
            store.read_at(window.oldest_offset, &mut output).unwrap(),
            output.len()
        );
        assert_eq!(output, vec![7; 188 * 2]);
        assert!(matches!(
            store.read_at(0, &mut output),
            Err(TimeshiftError::OutsideWindow)
        ));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn unlimited_mode_appends_segments_without_overwriting_history() {
        let dir = temp_dir();
        let store = TimeshiftStore::open_with_unlimited(&dir, 188 * 2, 2, true).unwrap();
        store.state.lock().unwrap().last_space_check = Instant::now();
        let input = vec![9; 188 * 6];

        store.append(&input).unwrap();

        let window = store.window().unwrap();
        assert_eq!(window.oldest_offset, 0);
        assert_eq!(window.live_offset, 188 * 6);
        assert_eq!(window.capacity_bytes, u64::MAX);
        assert_eq!(store.state.lock().unwrap().segments.len(), 3);
        for slot in 0..3 {
            assert!(segment_path(&dir, slot).exists());
        }

        store.clear().unwrap();
        for slot in 0..3 {
            assert!(!segment_path(&dir, slot).exists());
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn unlimited_retention_switches_to_circular_before_free_space_reserve() {
        let dir = temp_dir();
        let store = TimeshiftStore::open_with_unlimited(&dir, 188 * 2, 2, true).unwrap();
        store.state.lock().unwrap().last_space_check = Instant::now();
        store.append(&vec![1; 188 * 8]).unwrap();
        assert!(store.unlimited().unwrap());
        assert_eq!(store.window().unwrap().oldest_offset, 0);

        {
            let mut state = store.state.lock().unwrap();
            enforce_free_space_reserve(
                &mut state,
                Some(UNLIMITED_FREE_SPACE_RESERVE_BYTES),
            )
            .unwrap();
        }

        let window = store.window().unwrap();
        assert!(!store.unlimited().unwrap());
        assert_eq!(window.oldest_offset, 188 * 4);
        assert_eq!(window.live_offset, 188 * 8);
        assert_eq!(window.capacity_bytes, 188 * 4);
        assert!(segment_path(&dir, 0).exists());
        assert!(segment_path(&dir, 1).exists());
        assert!(!segment_path(&dir, 2).exists());
        assert!(!segment_path(&dir, 3).exists());

        store.append(&vec![2; 188 * 4]).unwrap();
        let window = store.window().unwrap();
        assert_eq!(window.oldest_offset, 188 * 8);
        assert_eq!(window.live_offset, 188 * 12);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn free_space_fallback_does_not_expand_a_small_retained_window() {
        let dir = temp_dir();
        let store = TimeshiftStore::open_with_unlimited(&dir, 188 * 2, 8, true).unwrap();
        store.state.lock().unwrap().last_space_check = Instant::now();
        store.append(&vec![1; 188 * 4]).unwrap();

        {
            let mut state = store.state.lock().unwrap();
            enforce_free_space_reserve(
                &mut state,
                Some(UNLIMITED_FREE_SPACE_RESERVE_BYTES),
            )
            .unwrap();
        }

        assert_eq!(store.window().unwrap().capacity_bytes, 188 * 4);
        store.append(&vec![2; 188 * 20]).unwrap();
        let window = store.window().unwrap();
        assert_eq!(window.capacity_bytes, 188 * 4);
        assert_eq!(window.live_offset, 188 * 24);
        assert_eq!(window.oldest_offset, 188 * 20);
        assert!(!segment_path(&dir, 2).exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cursor_recovers_after_timeshift_window_reset() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 4, 2).unwrap();
        store.append(&vec![1; 188 * 2]).unwrap();
        let mut cursor = TimeshiftCursor::at_oldest(store.clone()).unwrap();
        assert_eq!(cursor.read_next(188).unwrap().unwrap(), vec![1; 188]);
        store.clear().unwrap();
        assert!(cursor.read_next(188).unwrap().is_none());
        assert_eq!(cursor.offset(), 0);
        store.append(&[2; 188]).unwrap();
        assert_eq!(cursor.read_next(188).unwrap().unwrap(), vec![2; 188]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cursor_prefers_previous_transport_random_access_hint() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 8, 2).unwrap();
        let mut packets = vec![vec![0x47; 188]; 6];
        for packet in &mut packets {
            packet[0] = 0x47;
            packet[3] = 0x10;
        }
        for index in [1usize, 4usize] {
            packets[index][3] = 0x20;
            packets[index][4] = 1;
            packets[index][5] = 0x40;
        }
        let bytes: Vec<u8> = packets.into_iter().flatten().collect();
        store.append(&bytes).unwrap();
        let mut cursor = TimeshiftCursor::at_oldest(store.clone()).unwrap();
        assert_eq!(cursor.seek_to(5 * 188).unwrap(), 4 * 188);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cursor_reads_and_seeks_within_retained_window() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 4, 3).unwrap();
        let input = vec![9; 188 * 6];
        store.append(&input).unwrap();
        let mut cursor = TimeshiftCursor::at_oldest(store.clone()).unwrap();
        assert_eq!(cursor.offset(), 0);
        let chunk = cursor.read_next(188 * 2).unwrap().unwrap();
        assert_eq!(chunk.len(), 188 * 2);
        assert_eq!(cursor.offset(), 188 * 2);
        assert_eq!(cursor.seek_to(188 * 5 + 10).unwrap(), 188 * 5);
        assert_eq!(cursor.go_live().unwrap(), 188 * 6);
        assert!(cursor.read_next(188).unwrap().is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cursor_tracks_overwritten_oldest_offset() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 2, 2).unwrap();
        store.append(&vec![1; 188 * 2]).unwrap();
        let mut cursor = TimeshiftCursor::at_oldest(store.clone()).unwrap();
        store.append(&vec![2; 188 * 4]).unwrap();
        let chunk = cursor.read_next(188).unwrap().unwrap();
        assert_eq!(chunk, vec![2; 188]);
        assert_eq!(cursor.offset(), 188 * 3);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cursor_stays_behind_live_while_capture_continues() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 256, 2).unwrap();
        store.append(&vec![1; 188 * 100]).unwrap();

        let mut cursor = TimeshiftCursor::at_live_edge(store.clone()).unwrap();
        assert_eq!(cursor.seek_to(188 * 40).unwrap(), 188 * 40);
        assert_eq!(cursor.behind_live_seconds(188 * 8), 60);

        // New live packets must extend the live edge without moving the
        // playback cursor. Reading a small amount must preserve the delay.
        store.append(&vec![2; 188 * 20]).unwrap();
        assert_eq!(
            cursor.read_next(188 * 5).unwrap().unwrap(),
            vec![1; 188 * 5]
        );
        assert_eq!(cursor.offset(), 188 * 45);
        assert_eq!(cursor.behind_live_seconds(188 * 8), 75);

        store.append(&vec![3; 188 * 10]).unwrap();
        assert_eq!(
            cursor.read_next(188 * 5).unwrap().unwrap(),
            vec![1; 188 * 5]
        );
        assert_eq!(cursor.offset(), 188 * 50);
        assert_eq!(cursor.behind_live_seconds(188 * 8), 80);
        assert_ne!(cursor.offset(), store.window().unwrap().live_offset);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn reconfigure_invalidates_old_generation_and_changes_capacity() {
        let first_dir = temp_dir();
        let second_dir = temp_dir();
        let store = TimeshiftStore::open(&first_dir, 188 * 2, 2).unwrap();
        let first_generation = store.generation().unwrap();
        store
            .append_for_generation(first_generation, &[1; 188])
            .unwrap();
        store.reconfigure(&second_dir, 188 * 4, 3).unwrap();
        assert!(matches!(
            store.append_for_generation(first_generation, &[2; 188]),
            Err(TimeshiftError::StaleSession)
        ));
        assert_eq!(store.window().unwrap().capacity_bytes, 188 * 12);
        store.append(&[3; 188]).unwrap();
        let mut output = vec![0; 188];
        store.read_at(0, &mut output).unwrap();
        assert_eq!(output, vec![3; 188]);
        let _ = fs::remove_dir_all(first_dir);
        let _ = fs::remove_dir_all(second_dir);
    }

    #[test]
    fn new_writer_session_invalidates_previous_writer_generation() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 2, 2).unwrap();
        let first = store.begin_session().unwrap();
        store.append_for_generation(first, &[1; 188]).unwrap();
        let second = store.begin_session().unwrap();
        assert_ne!(first, second);
        assert!(matches!(
            store.append_for_generation(first, &[2; 188]),
            Err(TimeshiftError::StaleSession)
        ));
        store.append_for_generation(second, &[3; 188]).unwrap();
        let window = store.window().unwrap();
        assert_eq!(window.live_offset, 188);
        let mut output = vec![0; 188];
        store.read_at(0, &mut output).unwrap();
        assert_eq!(output, vec![3; 188]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn writer_preserves_rewind_history_across_capture_gaps() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 8, 2).unwrap();
        let writer = TimeshiftWriter::spawn(store.clone(), 8).unwrap();
        assert!(writer.try_append(10, &[1; 188]).unwrap());
        // A sequence gap marks missing TS packets, not invalid prior history.
        assert!(writer.try_append(12, &[2; 188]).unwrap());

        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while store.window().unwrap().live_offset < 188 * 2
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let window = store.window().unwrap();
        assert_eq!(window.oldest_offset, 0);
        assert_eq!(window.live_offset, 188 * 2);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_non_transport_aligned_data() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 2, 2).unwrap();
        assert!(matches!(
            store.append(&[1, 2]),
            Err(TimeshiftError::InvalidConfig(_))
        ));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cursor_starts_at_live_edge_and_reads_new_capture_without_restarting() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 4, 2).unwrap();
        store.append(&vec![1; 188 * 2]).unwrap();
        let mut cursor = TimeshiftCursor::at_live_edge(store.clone()).unwrap();
        assert_eq!(cursor.offset(), 188 * 2);
        assert!(cursor.read_next(188).unwrap().is_none());

        store.append(&[2; 188]).unwrap();
        assert_eq!(cursor.read_next(188).unwrap().unwrap(), vec![2; 188]);
        assert_eq!(cursor.offset(), 188 * 3);
        let _ = fs::remove_dir_all(dir);
    }
}
