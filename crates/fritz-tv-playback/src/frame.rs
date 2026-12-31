use std::sync::{Arc, Mutex, RwLock};

#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub sequence: u64,
    /// Negotiated decoded output frame rate (after deinterlacing).
    pub fps_n: u32,
    pub fps_d: u32,
    /// Pixel aspect ratio from negotiated video caps (display width / stored width).
    pub par_n: u32,
    pub par_d: u32,
    /// Backend-neutral storage. GStreamer frames retain their native buffer;
    /// libVLC frames retain the callback-published newest RGBA frame.
    pub storage: VideoFrameStorage,
    /// Byte stride and offset of the packed RGBA plane.
    pub stride: usize,
    pub offset: usize,
}

#[derive(Debug, Clone)]
pub enum VideoFrameStorage {
    #[cfg(feature = "gstreamer")]
    GStreamer(gstreamer::Buffer),
    Owned(Arc<[u8]>),
    Shared(Arc<RwLock<Vec<u8>>>),
}

impl VideoFrame {
    pub fn byte_len(&self) -> usize {
        match &self.storage {
            #[cfg(feature = "gstreamer")]
            VideoFrameStorage::GStreamer(buffer) => buffer.size(),
            VideoFrameStorage::Owned(bytes) => bytes.len(),
            VideoFrameStorage::Shared(bytes) => bytes.try_read().map(|bytes| bytes.len()).unwrap_or(0),
        }
    }

    /// Access frame bytes without forcing a copy for either backend.
    pub fn with_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        match &self.storage {
            #[cfg(feature = "gstreamer")]
            VideoFrameStorage::GStreamer(buffer) => {
                let mapped = buffer.map_readable().ok()?;
                Some(f(mapped.as_slice()))
            }
            VideoFrameStorage::Owned(bytes) => Some(f(bytes)),
            VideoFrameStorage::Shared(bytes) => Some(f(&bytes.try_read().ok()?)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{VideoFrame, VideoFrameStorage};
    use std::sync::{Arc, RwLock};

    fn frame(storage: VideoFrameStorage) -> VideoFrame {
        VideoFrame {
            width: 2, height: 1, sequence: 1, fps_n: 25, fps_d: 1,
            par_n: 1, par_d: 1, storage, stride: 8, offset: 0,
        }
    }

    #[test]
    fn owned_frame_bytes_are_exposed_without_copying() {
        let bytes: Arc<[u8]> = Arc::from([1, 2, 3, 4, 5, 6, 7, 8]);
        let frame = frame(VideoFrameStorage::Owned(bytes.clone()));
        assert_eq!(frame.byte_len(), 8);
        assert_eq!(frame.with_bytes(|data| data.to_vec()), Some(bytes.to_vec()));
    }

    #[test]
    fn shared_vlc_frame_bytes_are_exposed_without_copying() {
        let bytes = Arc::new(RwLock::new(vec![8, 7, 6, 5, 4, 3, 2, 1]));
        let frame = frame(VideoFrameStorage::Shared(bytes.clone()));
        assert_eq!(frame.byte_len(), 8);
        assert_eq!(frame.with_bytes(|data| data.to_vec()), Some(vec![8, 7, 6, 5, 4, 3, 2, 1]));
    }

    #[test]
    fn busy_shared_frame_is_skipped_instead_of_blocking_rendering() {
        let bytes = Arc::new(RwLock::new(vec![0; 8]));
        let frame = frame(VideoFrameStorage::Shared(bytes.clone()));
        let _guard = bytes.write().unwrap();
        assert_eq!(frame.with_bytes(|data| data.len()), None);
    }
}
