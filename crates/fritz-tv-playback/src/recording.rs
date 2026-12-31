use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

const TS_PACKET_SIZE: u64 = 188;
const RANDOM_ACCESS_SCAN_BYTES: u64 = 8 * 1024 * 1024;

/// Read-only cursor for a transport-stream recording that may still be growing.
/// Reads are packet-aligned and seeking prefers a preceding random-access packet.
pub struct RecordingCursor {
    file: File,
    path: PathBuf,
    offset: u64,
    bitrate_bits_per_second: u64,
}

impl RecordingCursor {
    pub fn open(path: impl AsRef<Path>, bitrate_bits_per_second: u64) -> io::Result<Self> {
        let path = path.as_ref();
        if !path.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "recording path is not a regular file",
            ));
        }
        Ok(Self {
            file: File::open(path)?,
            path: path.to_path_buf(),
            offset: 0,
            bitrate_bits_per_second: bitrate_bits_per_second.max(1),
        })
    }

    /// Open an independent reader at the same logical offset.
    pub fn try_clone(&self) -> io::Result<Self> {
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(self.offset))?;
        Ok(Self {
            file,
            path: self.path.clone(),
            offset: self.offset,
            bitrate_bits_per_second: self.bitrate_bits_per_second,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn position_ms(&self) -> u64 {
        self.offset.saturating_mul(8_000) / self.bitrate_bits_per_second.max(1)
    }

    pub fn bitrate_bits_per_second(&self) -> u64 {
        self.bitrate_bits_per_second
    }

    pub fn read_next(&mut self, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
        let capacity = (max_bytes as u64 / TS_PACKET_SIZE) * TS_PACKET_SIZE;
        if capacity == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "read size must fit one 188-byte TS packet",
            ));
        }
        let length = self.file.metadata()?.len();
        if self.offset >= length {
            return Ok(None);
        }
        let available = ((length - self.offset).min(capacity) / TS_PACKET_SIZE) * TS_PACKET_SIZE;
        if available == 0 {
            return Ok(None);
        }
        let mut bytes = vec![0; available as usize];
        self.file.read_exact(&mut bytes)?;
        self.offset = self.offset.saturating_add(available);
        Ok(Some(bytes))
    }

    pub fn seek_seconds(&mut self, seconds: i64) -> io::Result<u64> {
        let bytes_per_second = self.bitrate_bits_per_second / 8;
        let delta = bytes_per_second.saturating_mul(seconds.unsigned_abs());
        let requested = if seconds < 0 {
            self.offset.saturating_sub(delta)
        } else {
            self.offset.saturating_add(delta)
        }
        .min(self.file.metadata()?.len());
        self.seek_to(requested)
    }

    pub fn seek_to(&mut self, requested: u64) -> io::Result<u64> {
        let length = self.file.metadata()?.len();
        let live_edge = (length / TS_PACKET_SIZE) * TS_PACKET_SIZE;
        let aligned = (requested.min(live_edge) / TS_PACKET_SIZE) * TS_PACKET_SIZE;
        let last_packet = aligned.min(live_edge.saturating_sub(TS_PACKET_SIZE));
        let scan_start =
            last_packet.saturating_sub(RANDOM_ACCESS_SCAN_BYTES) / TS_PACKET_SIZE * TS_PACKET_SIZE;
        let scan_length = last_packet.saturating_sub(scan_start) + TS_PACKET_SIZE;
        let mut candidate = aligned;

        if length >= TS_PACKET_SIZE {
            let mut scan = vec![0u8; scan_length as usize];
            self.file.seek(SeekFrom::Start(scan_start))?;
            self.file.read_exact(&mut scan)?;
            let packet_size = TS_PACKET_SIZE as usize;
            let mut relative = ((last_packet - scan_start) as usize / packet_size) * packet_size;
            loop {
                let packet: &[u8; TS_PACKET_SIZE as usize] = scan[relative..relative + packet_size]
                    .try_into()
                    .expect("packet-aligned scan window");
                if has_random_access_indicator(packet) {
                    candidate = scan_start + relative as u64;
                    break;
                }
                if relative == 0 {
                    break;
                }
                relative -= packet_size;
            }
        }
        self.offset = candidate;
        self.file.seek(SeekFrom::Start(self.offset))?;
        Ok(self.offset)
    }

    pub fn go_live(&mut self) -> io::Result<u64> {
        let latest = (self.file.metadata()?.len() / TS_PACKET_SIZE) * TS_PACKET_SIZE;
        self.seek_to(latest)
    }

    pub fn behind_live_seconds(&self) -> io::Result<u64> {
        let live = (self.file.metadata()?.len() / TS_PACKET_SIZE) * TS_PACKET_SIZE;
        Ok(live.saturating_sub(self.offset).saturating_mul(8) / self.bitrate_bits_per_second)
    }

    pub fn recorded_bytes(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    pub fn reached_end(&self) -> io::Result<bool> {
        let complete_length = self.file.metadata()?.len() / TS_PACKET_SIZE * TS_PACKET_SIZE;
        Ok(self.offset >= complete_length)
    }
}

fn has_random_access_indicator(packet: &[u8; TS_PACKET_SIZE as usize]) -> bool {
    if packet[0] != 0x47 {
        return false;
    }
    let control = (packet[3] >> 4) & 0x03;
    if control != 2 && control != 3 {
        return false;
    }
    let length = packet[4] as usize;
    length >= 1 && 5 + length <= packet.len() && packet[5] & 0x40 != 0
}

/// Read a recording on a dedicated worker. It publishes owned, complete TS
/// chunks to appsrc without an extra copy or an artificial bitrate sleep.
pub fn spawn_recording_reader(
    cursor: std::sync::Arc<std::sync::Mutex<Option<RecordingCursor>>>,
    input: super::TsInput,
    growing: std::sync::Arc<std::sync::atomic::AtomicBool>,
    paused: std::sync::Arc<std::sync::atomic::AtomicBool>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> io::Result<std::thread::JoinHandle<Result<(), super::PlaybackError>>> {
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
                    let reader = slot.as_mut().ok_or_else(|| {
                        super::PlaybackError::Stream(
                            "Recording playback cursor is unavailable".into(),
                        )
                    })?;
                    match reader.read_next(64 * 1024) {
                        Ok(Some(bytes)) => {
                            input.push_ts_owned(bytes)?;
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
                        thread::sleep(Duration::from_millis(25))
                    }
                    Some(Ok(false)) => {
                        input.end_of_stream()?;
                        break;
                    }
                    Some(Err(error)) => return Err(error),
                    None => {
                        return Err(super::PlaybackError::Stream(
                            "Recording playback cursor is unavailable".into(),
                        ));
                    }
                }
            }
            Ok(())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::Write,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn temp_path() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "fritz-tv-recording-cursor-{}-{nonce}.ts",
            std::process::id()
        ))
    }
    fn packet(random_access: bool, fill: u8) -> [u8; 188] {
        let mut packet = [fill; 188];
        packet[0] = 0x47;
        packet[3] = if random_access { 0x30 } else { 0x10 };
        if random_access {
            packet[4] = 1;
            packet[5] = 0x40;
        }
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
    fn reached_end_ignores_trailing_partial_transport_packet() {
        let path = temp_path();
        let mut data = Vec::new();
        data.extend_from_slice(&packet(false, 0x11));
        data.extend_from_slice(&[0x47, 0x00, 0x01]);
        fs::write(&path, data).unwrap();
        let mut cursor = RecordingCursor::open(&path, 8_000_000).unwrap();
        assert_eq!(cursor.read_next(188).unwrap().unwrap().len(), 188);
        assert!(cursor.reached_end().unwrap());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn cloned_cursor_has_an_independent_file_position() {
        let path = temp_path();
        let mut data = Vec::new();
        data.extend_from_slice(&packet(false, 0x11));
        data.extend_from_slice(&packet(false, 0x22));
        data.extend_from_slice(&packet(false, 0x33));
        fs::write(&path, data).unwrap();
        let mut cursor = RecordingCursor::open(&path, 8_000_000).unwrap();
        assert_eq!(cursor.read_next(188).unwrap().unwrap()[10], 0x11);
        let mut clone = cursor.try_clone().unwrap();
        assert_eq!(cursor.read_next(188).unwrap().unwrap()[10], 0x22);
        assert_eq!(clone.read_next(188).unwrap().unwrap()[10], 0x22);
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
        for _ in 0..20 {
            data.extend_from_slice(&packet(false, 0xfe));
        }
        fs::write(&path, data).unwrap();
        let mut cursor = RecordingCursor::open(&path, 8_000_000).unwrap();
        assert_eq!(cursor.go_live().unwrap(), 0);
        fs::remove_file(path).unwrap();
    }
}
