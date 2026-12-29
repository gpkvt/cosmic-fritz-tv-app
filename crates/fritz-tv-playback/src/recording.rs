use std::{fs::File, io::{self, Read, Seek, SeekFrom}, path::{Path, PathBuf}};

const TS_PACKET_SIZE: u64 = 188;
const RANDOM_ACCESS_SCAN_BYTES: u64 = 8 * 1024 * 1024;

/// Read-only cursor for a transport-stream recording that may still be growing.
///
/// The cursor re-checks file length on every read, so a reader can wait at the
/// current end while the independent recording task continues appending data.
/// Seeking is byte-rate based and prefers a preceding MPEG-TS random-access
/// indicator when the broadcaster supplies one.
pub struct RecordingCursor {
    file: File,
    path: PathBuf,
    offset: u64,
    bitrate_bits_per_second: u64,
}

impl RecordingCursor {
    pub fn open(path: impl AsRef<Path>, bitrate_bits_per_second: u64) -> io::Result<Self> {
        let path = path.as_ref();
        let metadata = std::fs::metadata(path)?;
        if !metadata.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "recording path is not a regular file"));
        }
        let file = File::open(path)?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
            offset: 0,
            bitrate_bits_per_second: bitrate_bits_per_second.max(1),
        })
    }

    pub fn path(&self) -> &Path { &self.path }

    pub fn offset(&self) -> u64 { self.offset }

    /// Read up to max_bytes of complete 188-byte transport packets.
    /// Returns None at the current end; a later call can see newly appended data.
    pub fn read_next(&mut self, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
        let capacity = (max_bytes as u64 / TS_PACKET_SIZE) * TS_PACKET_SIZE;
        if capacity == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "read size must fit one 188-byte TS packet"));
        }
        let length = self.file.metadata()?.len();
        if self.offset >= length { return Ok(None); }
        let available = ((length - self.offset).min(capacity) / TS_PACKET_SIZE) * TS_PACKET_SIZE;
        if available == 0 { return Ok(None); }
        let mut bytes = vec![0; available as usize];
        // read_next is sequential; seek_to repositions the file handle when
        // the user changes position. Avoid a redundant seek for every chunk.
        self.file.read_exact(&mut bytes)?;
        self.offset = self.offset.saturating_add(available);
        Ok(Some(bytes))
    }

    /// Seek relative to the current cursor, clamped to the bytes currently recorded.
    pub fn seek_seconds(&mut self, seconds: i64) -> io::Result<u64> {
        let length = self.file.metadata()?.len();
        let bytes_per_second = self.bitrate_bits_per_second / 8;
        let delta = bytes_per_second.saturating_mul(seconds.unsigned_abs());
        let requested = if seconds < 0 {
            self.offset.saturating_sub(delta)
        } else {
            self.offset.saturating_add(delta)
        }.min(length);
        self.seek_to(requested)
    }

    pub fn seek_to(&mut self, requested: u64) -> io::Result<u64> {
        let length = self.file.metadata()?.len();
        let live_edge = (length / TS_PACKET_SIZE) * TS_PACKET_SIZE;
        let aligned = (requested.min(live_edge) / TS_PACKET_SIZE) * TS_PACKET_SIZE;
        let last_packet = aligned.min(live_edge.saturating_sub(TS_PACKET_SIZE));
        let scan_start = last_packet.saturating_sub(RANDOM_ACCESS_SCAN_BYTES)
            / TS_PACKET_SIZE * TS_PACKET_SIZE;
        let scan_length = last_packet.saturating_sub(scan_start) + TS_PACKET_SIZE;
        let mut candidate = aligned;

        if length >= TS_PACKET_SIZE {
            // Read the bounded search window once, then inspect packet headers
            // in memory. The old implementation performed up to 43,000 tiny
            // seek/read syscalls for an 8 MiB random-access search.
            let mut scan = vec![0u8; scan_length as usize];
            self.file.seek(SeekFrom::Start(scan_start))?;
            self.file.read_exact(&mut scan)?;
            let last_relative = (last_packet - scan_start) as usize;
            // Walk packet-aligned offsets backwards explicitly. `step_by().rev()`
            // is not supported for usize inclusive ranges on stable Rust because
            // the iterator does not implement ExactSizeIterator.
            let packet_size = TS_PACKET_SIZE as usize;
            let mut relative = (last_relative / packet_size) * packet_size;
            loop {
                let packet: &[u8; TS_PACKET_SIZE as usize] = scan[relative..relative + packet_size]
                    .try_into().expect("packet-aligned scan window");
                if has_random_access_indicator(packet) {
                    candidate = scan_start + relative as u64;
                    break;
                }
                if relative == 0 { break; }
                relative -= packet_size;
            }
        }

        self.offset = candidate;
        self.file.seek(SeekFrom::Start(self.offset))?;
        Ok(self.offset)
    }

    /// Move near the latest complete data, preferring a preceding random-access
    /// packet so the decoder can resume with a usable video reference frame.
    pub fn go_live(&mut self) -> io::Result<u64> {
        let length = self.file.metadata()?.len();
        let latest = (length / TS_PACKET_SIZE) * TS_PACKET_SIZE;
        self.seek_to(latest)
    }

    pub fn behind_live_seconds(&self) -> io::Result<u64> {
        let live = (self.file.metadata()?.len() / TS_PACKET_SIZE) * TS_PACKET_SIZE;
        Ok(live.saturating_sub(self.offset).saturating_mul(8) / self.bitrate_bits_per_second)
    }

    pub fn recorded_bytes(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }
}

fn has_random_access_indicator(packet: &[u8; TS_PACKET_SIZE as usize]) -> bool {
    if packet[0] != 0x47 { return false; }
    let adaptation_control = (packet[3] >> 4) & 0x03;
    if adaptation_control != 2 && adaptation_control != 3 { return false; }
    let adaptation_length = packet[4] as usize;
    adaptation_length >= 1 && 5 + adaptation_length <= packet.len() && packet[5] & 0x40 != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Write, time::{SystemTime, UNIX_EPOCH}};

    fn temp_path() -> PathBuf {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("fritz-tv-recording-cursor-{}-{nonce}.ts", std::process::id()))
    }

    fn packet(random_access: bool, fill: u8) -> [u8; 188] {
        let mut packet = [fill; 188];
        packet[0] = 0x47;
        packet[3] = if random_access { 0x30 } else { 0x10 };
        if random_access { packet[4] = 1; packet[5] = 0x40; }
        packet
    }

    #[test]
    fn follows_data_appended_after_reader_reaches_end() {
        let path = temp_path();
        fs::write(&path, packet(false, 0xff)).unwrap();
        let mut cursor = RecordingCursor::open(&path, 8_000_000).unwrap();
        assert_eq!(cursor.read_next(188).unwrap().unwrap().len(), 188);
        assert!(cursor.read_next(188).unwrap().is_none());
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&packet(false, 0xfe)).unwrap();
        assert_eq!(cursor.read_next(188).unwrap().unwrap().len(), 188);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn seek_prefers_preceding_random_access_packet() {
        let path = temp_path();
        let mut data = Vec::new();
        data.extend_from_slice(&packet(true, 0xff));
        data.extend_from_slice(&packet(false, 0xfe));
        data.extend_from_slice(&packet(false, 0xfd));
        fs::write(&path, data).unwrap();
        let mut cursor = RecordingCursor::open(&path, 8_000_000).unwrap();
        assert_eq!(cursor.seek_to(3 * 188).unwrap(), 0);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn seek_searches_before_requested_position_not_file_end() {
        let path = temp_path();
        let mut data = Vec::new();
        for index in 0..10 {
            data.extend_from_slice(&packet(matches!(index, 1 | 4 | 8), 0xff - index));
        }
        fs::write(&path, data).unwrap();
        let mut cursor = RecordingCursor::open(&path, 8_000_000).unwrap();
        assert_eq!(cursor.seek_to(5 * 188).unwrap(), 4 * 188);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn go_live_uses_recent_random_access_packet_when_available() {
        let path = temp_path();
        let mut data = Vec::new();
        data.extend_from_slice(&packet(true, 0xff));
        for _ in 0..20 { data.extend_from_slice(&packet(false, 0xfe)); }
        fs::write(&path, data).unwrap();
        let mut cursor = RecordingCursor::open(&path, 8_000_000).unwrap();
        assert_eq!(cursor.go_live().unwrap(), 0);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn recording_reader_does_not_inspect_each_transport_packet() {
        let path = temp_path();
        fs::write(&path, [0u8; 188]).unwrap();
        let mut cursor = RecordingCursor::open(&path, 8_000_000).unwrap();
        assert_eq!(cursor.read_next(188).unwrap().unwrap(), vec![0u8; 188]);
        fs::remove_file(path).unwrap();
    }
}


/// Start a clock-driven MPEG-TS reader for a saved or still-growing recording.
///
/// The growing flag keeps the reader waiting at the current file end; completed
/// files send EOS to GStreamer once their final packet has been delivered. Pausing
/// playback only pauses this reader and never affects the independent capture.
pub fn spawn_recording_reader(
    cursor: std::sync::Arc<std::sync::Mutex<Option<RecordingCursor>>>,
    input: super::TsInput,
    _bitrate_bits_per_second: u64,
    growing: std::sync::Arc<std::sync::atomic::AtomicBool>,
    paused: std::sync::Arc<std::sync::atomic::AtomicBool>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::io::Result<std::thread::JoinHandle<Result<(), super::PlaybackError>>> {
    use std::{sync::atomic::Ordering, thread, time::Duration};

    thread::Builder::new()
        .name("fritz-tv-recording-reader".into())
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                if paused.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }

                let next = cursor.lock().ok().map(|mut slot| {
                    let reader = slot.as_mut().ok_or_else(|| super::PlaybackError::Stream(
                        "Recording playback cursor is unavailable".into()
                    ))?;
                    match reader.read_next(64 * 1024) {
                        Ok(Some(bytes)) => {
                            // Publish file data as quickly as the bounded
                            // appsrc accepts it. MPEG-TS PCR/PTS and the pipeline
                            // clock govern presentation; software bitrate sleeps
                            // only add latency and create a second media clock.
                            // Keep the cursor lock through push so a seek cannot
                            // be overtaken by a previously-read chunk.
                            input.push_ts(&bytes)?;
                            Ok(true)
                        }
                        Ok(None) => Ok(false),
                        Err(error) => Err(super::PlaybackError::Stream(format!(
                            "Could not read recording: {error}"
                        ))),
                    }
                });

                match next {
                    Some(Ok(true)) => {}
                    Some(Ok(false)) if growing.load(Ordering::Acquire) => {
                        thread::sleep(Duration::from_millis(25));
                    }
                    Some(Ok(false)) => {
                        input.end_of_stream()?;
                        break;
                    }
                    Some(Err(error)) => return Err(error),
                    None => return Err(super::PlaybackError::Stream(
                        "Recording playback cursor is unavailable".into()
                    )),
                }
            }
            Ok(())
        })
}
