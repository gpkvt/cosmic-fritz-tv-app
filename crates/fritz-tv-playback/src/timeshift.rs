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
    io::{Read, Seek, SeekFrom},
    os::unix::ffi::OsStrExt,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, TryLockError},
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
}

/// A cloneable handle to a segmented timeshift store.
/// Bounded mode reuses segment files as a circular ring. Append-only mode is
/// retained for specialized callers; the application uses bounded rings.
#[derive(Clone)]
pub struct TimeshiftStore {
    state: Arc<Mutex<State>>,
    // Serialises disk writers with resets that may delete or truncate segment
    // files. Playback readers never take this gate; it is always acquired
    // before the state lock.
    io_gate: Arc<Mutex<()>>,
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
        // A newly opened store starts with an empty in-memory segment map;
        // old segment files cannot be resumed and would only consume capacity.
        remove_segment_files(&directory)?;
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
        };
        Ok(Self {
            state: Arc::new(Mutex::new(state)),
            io_gate: Arc::new(Mutex::new(())),
        })
    }

    /// Acquire the writer/reset gate. Lock order is always io_gate, then state.
    fn lock_io(&self) -> Result<std::sync::MutexGuard<'_, ()>, TimeshiftError> {
        self.io_gate.lock().map_err(|_| TimeshiftError::Poisoned)
    }

    /// Return currently available bytes on the filesystem containing a path.
    pub fn available_bytes_on_filesystem(
        directory: impl AsRef<Path>,
    ) -> Result<u64, TimeshiftError> {
        let directory = directory.as_ref();
        fs::create_dir_all(directory)?;
        available_bytes(directory).ok_or(TimeshiftError::InvalidConfig(
            "could not determine available disk space",
        ))
    }

    /// Estimate a rolling disk-buffer capacity from available space,
    /// keeping the requested reserve free for the rest of the system.
    pub fn segments_for_available_space(
        directory: impl AsRef<Path>,
        segment_bytes: u64,
        reserve_bytes: u64,
    ) -> Result<usize, TimeshiftError> {
        let directory = directory.as_ref();
        fs::create_dir_all(directory)?;
        let available = available_bytes(directory).ok_or(TimeshiftError::InvalidConfig(
            "could not determine available disk space",
        ))?;
        segments_for_space(available, segment_bytes, reserve_bytes)
    }

    /// Move the shared store to a new backing directory without touching
    /// the previous directory. This is reserved for emergency fallback when
    /// the old filesystem may be full, unavailable, or returning I/O errors.
    /// Old writers are fenced off before the new ring is initialised.
    #[allow(clippy::manual_is_multiple_of)]
    pub fn reconfigure_detached(
        &self,
        directory: impl AsRef<Path>,
        segment_bytes: u64,
        max_segments: usize,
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
        let _io = self.lock_io()?;
        let mut state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
        // Keep the logical stream offset monotonic. Playback cursors in both
        // engines may still hold offsets from the old ring; moving the new
        // window forward ensures their next read clamps to its new oldest edge
        // instead of waiting forever on an offset beyond a reset live offset.
        let next_offset = state.next_offset;
        state.generation = state.generation.wrapping_add(1);
        state.current = None;
        state.current_length = 0;
        state.current_slot = 0;
        state.segments.clear();
        state.random_access_offsets.clear();
        state.directory = directory.clone();
        state.segment_bytes = segment_bytes;
        state.max_segments = max_segments;
        state.unlimited = false;
        state.next_offset = next_offset;
        remove_segment_files(&directory)?;
        Ok(())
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
        let _io = self.lock_io()?;
        let mut state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
        if state.directory == directory
            && state.segment_bytes == segment_bytes
            && state.max_segments == max_segments
            && state.unlimited == unlimited
        {
            return Ok(());
        }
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
        // Resets and generation changes take the I/O gate, so the generation
        // checked here stays valid for the whole append. That lets the state
        // lock be released around disk I/O.
        let _io = self.lock_io()?;
        {
            let state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
            if state.generation != generation {
                return Err(TimeshiftError::StaleSession);
            }
        }

        let original = bytes.len() as u64;
        while !bytes.is_empty() {
            // Phase 1 (state lock): rotate segments when needed and choose the
            // file position for this chunk. The handle is a duplicate, so the
            // state lock is not held during I/O.
            let (file, write_offset, take, base_offset) = {
                let mut state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
                let needs_new_segment =
                    state.current.is_none() || state.current_length == state.segment_bytes;
                if needs_new_segment {
                    let slot = if state.current.is_none() {
                        state.current_slot
                    } else if state.unlimited {
                        state
                            .current_slot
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
                let file = state
                    .current
                    .as_ref()
                    .expect("segment opened above")
                    .try_clone()?;
                (file, state.current_length, take, state.next_offset)
            };

            // Phase 2 (no state lock): disk I/O. Readers only see committed
            // bytes, so a slow disk cannot block a playback read.
            file.write_all_at(&bytes[..take], write_offset)?;

            // Phase 3 (state lock): publish the bytes written above.
            let mut state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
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

    /// Whether the store is configured for append-only retention.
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
        let _io = self.lock_io()?;
        let mut state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
        state.generation = state.generation.wrapping_add(1);
        reset_store_state(&mut state)?;
        Ok(state.generation)
    }

    /// Start a new capture generation while retaining the existing ring
    /// contents and current segment position.
    fn advance_session_preserving_history(&self) -> Result<u64, TimeshiftError> {
        let _io = self.lock_io()?;
        let mut state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
        state.generation = state.generation.wrapping_add(1);
        Ok(state.generation)
    }

    /// Clear the ring and invalidate all existing writer handles.
    pub fn clear(&self) -> Result<(), TimeshiftError> {
        let _io = self.lock_io()?;
        let mut state = self.state.lock().map_err(|_| TimeshiftError::Poisoned)?;
        state.generation = state.generation.wrapping_add(1);
        reset_store_state(&mut state)
    }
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
        let Some(index) = name
            .strip_prefix("segment-")
            .and_then(|name| name.strip_suffix(".ts"))
        else {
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

fn segments_for_space(
    available: u64,
    segment_bytes: u64,
    reserve_bytes: u64,
) -> Result<usize, TimeshiftError> {
    if segment_bytes < TS_PACKET_SIZE || !segment_bytes.is_multiple_of(TS_PACKET_SIZE) {
        return Err(TimeshiftError::InvalidConfig(
            "segment size must be a positive multiple of 188-byte TS packets",
        ));
    }
    let segments = available.saturating_sub(reserve_bytes) / segment_bytes;
    if segments < 2 {
        return Err(TimeshiftError::InvalidConfig(
            "not enough free disk space for timeshift while keeping the configured reserve",
        ));
    }
    usize::try_from(segments)
        .map_err(|_| TimeshiftError::InvalidConfig("disk timeshift capacity is too large"))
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
        self.store
            .window()
            .map(|window| self.offset.clamp(window.oldest_offset, window.live_offset))
            .unwrap_or(self.offset)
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

    /// Position playback at the mandatory delayed live edge, rather than at
    /// the oldest retained byte. This matters when a capture resumes with
    /// history from a previous receiver session.
    pub fn seek_to_live_delay(&mut self, delay_bytes: u64) -> Result<u64, TimeshiftError> {
        let live = self.store.window()?.live_offset;
        self.seek_to(live.saturating_sub(delay_bytes))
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

struct TimeshiftChunk {
    bytes: Vec<u8>,
    discontinuity_before: bool,
}

/// Bounded queue shared by the SAT>IP receiver and the disk writer.
/// The producer only uses try_lock(), so queue contention never stalls RTP.
struct WriterQueue {
    chunks: Mutex<VecDeque<TimeshiftChunk>>,
    ready: Condvar,
    capacity: usize,
    dropped_chunks: std::sync::atomic::AtomicU64,
    discontinuity_pending: std::sync::atomic::AtomicBool,
    shutdown: std::sync::atomic::AtomicBool,
}

impl WriterQueue {
    fn new(capacity: usize) -> Self {
        Self {
            chunks: Mutex::new(VecDeque::with_capacity(capacity)),
            ready: Condvar::new(),
            capacity,
            dropped_chunks: std::sync::atomic::AtomicU64::new(0),
            discontinuity_pending: std::sync::atomic::AtomicBool::new(false),
            shutdown: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Keep the newest bounded window. Returns false only when the queue lock
    /// is contended; when full, the oldest not-yet-written chunk is evicted.
    fn dropped_chunks(&self) -> u64 {
        self.dropped_chunks
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The worker holds this lock only while moving chunks out, so a short,
    /// bounded retry turns ordinary contention into success instead of loss.
    /// The bound keeps RTP reception from ever waiting indefinitely.
    fn lock_briefly(
        &self,
    ) -> Result<Option<std::sync::MutexGuard<'_, VecDeque<TimeshiftChunk>>>, TimeshiftError> {
        for attempt in 0..64 {
            match self.chunks.try_lock() {
                Ok(chunks) => return Ok(Some(chunks)),
                Err(TryLockError::WouldBlock) => {
                    if attempt < 63 {
                        std::thread::yield_now();
                    }
                }
                Err(TryLockError::Poisoned(_)) => return Err(TimeshiftError::Poisoned),
            }
        }
        Ok(None)
    }

    fn try_push_latest(&self, chunk: TimeshiftChunk) -> Result<bool, TimeshiftError> {
        let mut chunks = match self.lock_briefly()? {
            Some(chunks) => chunks,
            None => {
                self.dropped_chunks
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.discontinuity_pending
                    .store(true, std::sync::atomic::Ordering::Release);
                return Ok(false);
            }
        };
        if self.shutdown.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(false);
        }
        let mut chunk = chunk;
        let pending_gap = self
            .discontinuity_pending
            .swap(false, std::sync::atomic::Ordering::AcqRel);
        if chunks.len() == self.capacity {
            chunks.pop_front();
            self.dropped_chunks
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(first_remaining) = chunks.front_mut() {
                first_remaining.discontinuity_before = true;
            } else {
                chunk.discontinuity_before = true;
            }
        }
        if pending_gap {
            chunk.discontinuity_before = true;
        }
        chunks.push_back(chunk);
        drop(chunks);
        self.ready.notify_one();
        Ok(true)
    }
}

/// Bounded asynchronous disk writer for the SAT>IP receive loop.
///
/// The receive loop never waits for disk I/O, queue capacity, or a contended
/// queue lock. If the writer falls behind, stale queued chunks are evicted so
/// the retained queue always favours the newest transport data.
#[derive(Clone)]
pub struct TimeshiftWriter {
    queue: Arc<WriterQueue>,
    handles: Arc<()>,
    last_error: Arc<Mutex<Option<String>>>,
    stopped: Arc<std::sync::atomic::AtomicBool>,
    storage_failed: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for TimeshiftWriter {
    fn drop(&mut self) {
        if Arc::strong_count(&self.handles) == 1 {
            self.queue
                .shutdown
                .store(true, std::sync::atomic::Ordering::Release);
            self.queue.ready.notify_one();
        }
    }
}

impl TimeshiftWriter {
    #[allow(clippy::collapsible_if)]
    pub fn spawn(store: TimeshiftStore, queue_capacity: usize) -> Result<Self, TimeshiftError> {
        Self::spawn_inner(store, queue_capacity, true)
    }

    /// Resume capture after a transport reconnect without discarding the
    /// already-retained rewind window. A generation change still fences off
    /// writes queued by the previous receiver.
    pub fn spawn_preserving_history(
        store: TimeshiftStore,
        queue_capacity: usize,
    ) -> Result<Self, TimeshiftError> {
        Self::spawn_inner(store, queue_capacity, false)
    }

    fn spawn_inner(
        store: TimeshiftStore,
        queue_capacity: usize,
        reset_history: bool,
    ) -> Result<Self, TimeshiftError> {
        if queue_capacity == 0 {
            return Err(TimeshiftError::InvalidConfig(
                "timeshift writer queue capacity must be positive",
            ));
        }
        let generation = if reset_history {
            store.begin_session()?
        } else {
            store.advance_session_preserving_history()?
        };
        let queue = Arc::new(WriterQueue::new(queue_capacity));
        let worker_queue = queue.clone();
        let handles = Arc::new(());
        let last_error = Arc::new(Mutex::new(None));
        let worker_error = last_error.clone();
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_stopped = stopped.clone();
        let storage_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_storage_failed = storage_failed.clone();
        std::thread::Builder::new()
            .name("fritz-tv-timeshift-writer".into())
            .spawn(move || {
                // Coalesce small RTP payloads before touching the ring file.
                // This keeps disk I/O off the receive thread and reduces lock,
                // seek and write syscall frequency under sustained multiplex load.
                const BATCH_BYTES: usize = 256 * 1024;
                let mut batch = Vec::with_capacity(BATCH_BYTES);
                loop {
                    let mut chunks = match worker_queue.chunks.lock() {
                        Ok(chunks) => chunks,
                        Err(_) => {
                            worker_storage_failed.store(true, std::sync::atomic::Ordering::Release);
                            worker_stopped.store(true, std::sync::atomic::Ordering::Release);
                            if let Ok(mut slot) = worker_error.lock() {
                                *slot = Some("timeshift writer queue lock was poisoned".into());
                            }
                            break;
                        }
                    };
                    while chunks.is_empty()
                        && !worker_queue
                            .shutdown
                            .load(std::sync::atomic::Ordering::Acquire)
                    {
                        chunks = match worker_queue.ready.wait(chunks) {
                            Ok(chunks) => chunks,
                            Err(_) => {
                                worker_storage_failed
                                    .store(true, std::sync::atomic::Ordering::Release);
                                worker_stopped.store(true, std::sync::atomic::Ordering::Release);
                                if let Ok(mut slot) = worker_error.lock() {
                                    *slot = Some("timeshift writer queue lock was poisoned".into());
                                }
                                return;
                            }
                        };
                    }
                    if chunks.is_empty() {
                        break;
                    }

                    batch.clear();
                    while batch.len() < BATCH_BYTES {
                        let Some(chunk) = chunks.pop_front() else {
                            break;
                        };
                        if !batch.is_empty() && chunk.discontinuity_before {
                            chunks.push_front(chunk);
                            break;
                        }
                        batch.extend_from_slice(&chunk.bytes);
                    }
                    drop(chunks);
                    // A lost chunk is a gap in the stream, not a reason to
                    // discard the rewind window. Keep the ring and its absolute
                    // offsets intact; demuxers resynchronise on the next sync byte.

                    match store.append_for_generation(generation, &batch) {
                        Ok(_) => {
                            if let Ok(mut slot) = worker_error.lock() {
                                *slot = None;
                            }
                        }
                        Err(error) => {
                            let storage_error =
                                matches!(&error, TimeshiftError::Io(_) | TimeshiftError::Poisoned);
                            let terminal =
                                storage_error || matches!(error, TimeshiftError::StaleSession);
                            if storage_error {
                                worker_storage_failed
                                    .store(true, std::sync::atomic::Ordering::Release);
                            }
                            if let Ok(mut slot) = worker_error.lock() {
                                *slot = Some(format!("timeshift disk capture stopped: {error}"));
                            }
                            if terminal {
                                worker_stopped.store(true, std::sync::atomic::Ordering::Release);
                                break;
                            }
                        }
                    }
                }
            })
            .map_err(TimeshiftError::Io)?;
        Ok(Self {
            queue,
            handles,
            last_error,
            stopped,
            storage_failed,
        })
    }

    /// Queue a TS payload without blocking the network receiver.
    /// When full, the oldest queued (not yet written) chunk is evicted.
    /// Returns false only when the queue lock is contended or capture is stopped.
    #[allow(clippy::manual_is_multiple_of)]
    pub fn try_append(
        &self,
        _sequence: u64,
        transport_bytes: &[u8],
    ) -> Result<bool, TimeshiftError> {
        if self.stopped.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(false);
        }
        if transport_bytes.is_empty() || transport_bytes.len() as u64 % TS_PACKET_SIZE != 0 {
            return Err(TimeshiftError::InvalidConfig(
                "writer input must contain complete 188-byte TS packets",
            ));
        }
        self.queue.try_push_latest(TimeshiftChunk {
            bytes: transport_bytes.to_vec(),
            discontinuity_before: false,
        })
    }

    pub fn dropped_chunks(&self) -> u64 {
        self.queue.dropped_chunks()
    }

    pub fn capture_stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::Acquire)
    }

    /// True only when the backing store failed with an I/O or lock error.
    /// Stale generations are normal during channel replacement.
    pub fn storage_failed(&self) -> bool {
        self.storage_failed
            .load(std::sync::atomic::Ordering::Acquire)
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
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn temp_dir() -> PathBuf {
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("fritz-tv-timeshift-{id}"))
    }

    #[test]
    fn readers_do_not_wait_for_the_writer_gate() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 4, 4).unwrap();
        store.append(&[0x47; 188 * 2]).unwrap();
        // Hold the gate a writer would use during disk I/O. Reads and window
        // queries must still complete, so playback is not blocked by writes.
        let _writer_gate = store.lock_io().unwrap();
        let window = store.window().unwrap();
        assert_eq!(window.live_offset, 188 * 2);
        let mut output = [0u8; 188];
        assert_eq!(store.read_at(0, &mut output).unwrap(), 188);
        assert_eq!(output[0], 0x47);
        drop(_writer_gate);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn opening_store_removes_unresumable_segment_files_from_previous_runs() {
        let dir = temp_dir();
        fs::create_dir_all(&dir).unwrap();
        fs::write(segment_path(&dir, 0), [1; 188]).unwrap();
        fs::write(segment_path(&dir, 511), [2; 188]).unwrap();
        fs::write(dir.join("keep.txt"), b"diagnostic").unwrap();

        let _store = TimeshiftStore::open(&dir, 188 * 8, 2).unwrap();

        assert!(!segment_path(&dir, 0).exists());
        assert!(!segment_path(&dir, 511).exists());
        assert!(dir.join("keep.txt").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn writer_queue_evicts_oldest_chunk_and_keeps_latest_data() {
        let queue = WriterQueue::new(2);
        for sequence in 1..=2 {
            assert!(
                queue
                    .try_push_latest(TimeshiftChunk {
                        bytes: vec![sequence as u8; 188],
                        discontinuity_before: false,
                    })
                    .unwrap()
            );
        }
        assert!(
            queue
                .try_push_latest(TimeshiftChunk {
                    bytes: vec![3; 188],
                    discontinuity_before: false,
                })
                .unwrap()
        );
        assert_eq!(queue.dropped_chunks(), 1);

        let chunks = queue.chunks.lock().unwrap();
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].bytes[0], 2);
        assert!(chunks[0].discontinuity_before);
        assert_eq!(chunks[1].bytes[0], 3);
    }

    #[test]
    fn writer_queue_never_waits_for_a_contended_queue_lock() {
        let queue = WriterQueue::new(2);
        let held = queue.chunks.lock().unwrap();
        assert!(
            !queue
                .try_push_latest(TimeshiftChunk {
                    bytes: vec![1; 188],
                    discontinuity_before: false,
                })
                .unwrap()
        );
        assert_eq!(queue.dropped_chunks(), 1);
        drop(held);
        assert!(
            queue
                .try_push_latest(TimeshiftChunk {
                    bytes: vec![2; 188],
                    discontinuity_before: false,
                })
                .unwrap()
        );
        assert!(
            queue
                .chunks
                .lock()
                .unwrap()
                .back()
                .unwrap()
                .discontinuity_before
        );
    }

    #[test]
    fn writer_gap_keeps_history_across_a_queue_discontinuity() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 8, 2).unwrap();
        let writer = TimeshiftWriter::spawn(store.clone(), 8).unwrap();
        assert!(writer.try_append(1, &[1; 188]).unwrap());

        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while store.window().unwrap().live_offset < 188 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let before = store.window().unwrap().live_offset;
        assert_eq!(before, 188);

        assert!(
            writer
                .queue
                .try_push_latest(TimeshiftChunk {
                    bytes: vec![2; 188],
                    discontinuity_before: true,
                })
                .unwrap()
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while store.window().unwrap().live_offset < before + 188
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        // The discontinuity marks a gap but keeps the retained history: the
        // oldest offset stays at zero and the bytes before the gap remain readable.
        let window = store.window().unwrap();
        assert_eq!(window.oldest_offset, 0);
        assert_eq!(window.live_offset, before + 188);
        let mut output = vec![0; 188];
        store.read_at(before, &mut output).unwrap();
        assert_eq!(output, vec![2; 188]);
        store.read_at(0, &mut output).unwrap();
        assert_eq!(output, vec![1; 188]);

        drop(writer);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn writer_gap_keeps_retained_history() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 4, 2).unwrap();
        store.append(&[1; 188 * 2]).unwrap();
        let before = store.window().unwrap();
        // A dropped writer chunk must not move the oldest retained offset:
        // the rewind window is the mandatory delay and must survive a gap.
        store.append(&[2; 188]).unwrap();
        let window = store.window().unwrap();
        assert_eq!(window.oldest_offset, before.oldest_offset);
        assert_eq!(window.live_offset, before.live_offset + 188);
        let mut output = vec![0; 188];
        store.read_at(before.live_offset, &mut output).unwrap();
        assert_eq!(output, vec![2; 188]);
        let _ = fs::remove_dir_all(dir);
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
    fn available_space_capacity_respects_free_space_reserve() {
        let segment_bytes = 188 * 2;
        let reserve_bytes = segment_bytes * 3;
        let available = segment_bytes * 17 + reserve_bytes;
        let actual = segments_for_space(available, segment_bytes, reserve_bytes).unwrap();
        assert_eq!(actual, 17);
    }

    #[test]
    fn cursor_recovers_after_timeshift_window_reset() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 4, 2).unwrap();
        store.append(&vec![1; 188 * 2]).unwrap();
        let mut cursor = TimeshiftCursor::at_oldest(store.clone()).unwrap();
        assert_eq!(cursor.read_next(188).unwrap().unwrap(), vec![1; 188]);
        store.clear().unwrap();
        assert_eq!(cursor.offset(), 0);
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
    fn cursor_can_resume_at_mandatory_delayed_live_edge_with_retained_history() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 256, 2).unwrap();
        store.append(&vec![0; 188 * 20]).unwrap();
        let mut cursor = TimeshiftCursor::at_oldest(store.clone()).unwrap();

        assert_eq!(cursor.offset(), 0);
        assert_eq!(cursor.seek_to_live_delay(188 * 5).unwrap(), 188 * 15);
        assert_eq!(cursor.behind_live_seconds(188 * 8), 5);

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
    fn detached_reconfigure_switches_to_fallback_without_touching_old_filesystem() {
        let first_dir = temp_dir();
        let fallback_dir = temp_dir();
        let store = TimeshiftStore::open(&first_dir, 188 * 2, 2).unwrap();
        let old_generation = store.generation().unwrap();
        store
            .append_for_generation(old_generation, &[1; 188])
            .unwrap();
        let mut existing_cursor = TimeshiftCursor::at_oldest(store.clone()).unwrap();
        let old_segment = segment_path(&first_dir, 0);
        assert!(old_segment.exists());

        store
            .reconfigure_detached(&fallback_dir, 188 * 70_000, 2)
            .unwrap();

        // The old filesystem is intentionally untouched by emergency
        // fallback; stale files can be cleaned on a later normal reconfigure.
        assert!(old_segment.exists());
        assert!(matches!(
            store.append_for_generation(old_generation, &[3; 188]),
            Err(TimeshiftError::StaleSession)
        ));
        assert_eq!(store.window().unwrap().live_offset, 188);
        assert_eq!(existing_cursor.offset(), 188);
        assert!(existing_cursor.read_next(188).unwrap().is_none());
        assert_eq!(existing_cursor.offset(), 188);
        store.append(&[2; 188]).unwrap();
        assert_eq!(
            existing_cursor.read_next(188).unwrap().unwrap(),
            vec![2; 188]
        );
        let mut output = vec![0; 188];
        assert_eq!(store.read_at(188, &mut output).unwrap(), 188);
        assert_eq!(output, vec![2; 188]);

        let _ = fs::remove_dir_all(first_dir);
        let _ = fs::remove_dir_all(fallback_dir);
    }

    #[test]
    fn preserving_writer_keeps_logical_offset_after_detached_fallback() {
        let first_dir = temp_dir();
        let fallback_dir = temp_dir();
        let store = TimeshiftStore::open(&first_dir, 188 * 2, 2).unwrap();
        store.append(&[1; 188 * 3]).unwrap();
        let logical_live = store.window().unwrap().live_offset;

        store
            .reconfigure_detached(&fallback_dir, 188 * 70_000, 2)
            .unwrap();
        let writer = TimeshiftWriter::spawn_preserving_history(store.clone(), 2).unwrap();

        assert_eq!(store.window().unwrap().live_offset, logical_live);
        drop(writer);
        let _ = fs::remove_dir_all(first_dir);
        let _ = fs::remove_dir_all(fallback_dir);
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
    fn stale_writer_generation_is_not_reported_as_storage_failure() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 2, 2).unwrap();
        let writer = TimeshiftWriter::spawn(store.clone(), 2).unwrap();
        store.clear().unwrap();
        writer.try_append(1, &[1; 188]).unwrap();

        for _ in 0..100 {
            if writer.capture_stopped() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(writer.capture_stopped());
        assert!(!writer.storage_failed());
        drop(writer);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn backing_store_io_error_is_distinguished_from_session_fencing() {
        let dir = temp_dir();
        let store = TimeshiftStore::open(&dir, 188 * 2, 2).unwrap();
        let writer = TimeshiftWriter::spawn(store, 2).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        fs::write(&dir, b"not a directory").unwrap();
        writer.try_append(1, &[1; 188]).unwrap();

        for _ in 0..100 {
            if writer.storage_failed() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(writer.capture_stopped());
        assert!(writer.storage_failed());
        drop(writer);
        let _ = fs::remove_file(dir);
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
        while store.window().unwrap().live_offset < 188 * 2 && std::time::Instant::now() < deadline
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
