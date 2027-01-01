use std::ops::{Deref, DerefMut};
use std::sync::{Arc, RwLock};

/// Heap storage whose first byte is guaranteed to be 32-byte aligned.
/// libVLC requires this alignment for every plane supplied by its video
/// lock callback; Vec<u8> does not provide that guarantee.
#[derive(Debug)]
pub struct AlignedBuffer {
    blocks: Vec<AlignedBlock>,
    len: usize,
}

#[repr(C, align(32))]
#[derive(Debug, Clone, Copy)]
struct AlignedBlock([u8; 32]);

impl AlignedBuffer {
    pub fn zeroed(len: usize) -> Self {
        let block_count = len.div_ceil(32);
        Self {
            blocks: vec![AlignedBlock([0; 32]); block_count],
            len,
        }
    }

    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.deref_mut().as_mut_ptr()
    }
}

impl Deref for AlignedBuffer {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        // AlignedBlock is repr(align(32)) and consists only of contiguous bytes.
        unsafe { std::slice::from_raw_parts(self.blocks.as_ptr().cast::<u8>(), self.len) }
    }
}

impl DerefMut for AlignedBuffer {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // AlignedBlock is repr(align(32)) and consists only of contiguous bytes.
        unsafe { std::slice::from_raw_parts_mut(self.blocks.as_mut_ptr().cast::<u8>(), self.len) }
    }
}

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
    Shared(Arc<RwLock<AlignedBuffer>>),
}

impl VideoFrame {
    pub fn byte_len(&self) -> usize {
        match &self.storage {
            #[cfg(feature = "gstreamer")]
            VideoFrameStorage::GStreamer(buffer) => buffer.size(),
            VideoFrameStorage::Owned(bytes) => bytes.len(),
            VideoFrameStorage::Shared(bytes) => {
                bytes.try_read().map(|bytes| bytes.len()).unwrap_or(0)
            }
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
    use super::{AlignedBuffer, VideoFrame, VideoFrameStorage};
    use std::sync::{Arc, RwLock};

    fn frame(storage: VideoFrameStorage) -> VideoFrame {
        VideoFrame {
            width: 2,
            height: 1,
            sequence: 1,
            fps_n: 25,
            fps_d: 1,
            par_n: 1,
            par_d: 1,
            storage,
            stride: 8,
            offset: 0,
        }
    }

    #[test]
    fn vlc_buffer_is_32_byte_aligned_and_exposes_exact_length() {
        let mut bytes = AlignedBuffer::zeroed(65);
        assert_eq!((bytes.as_mut_ptr() as usize) % 32, 0);
        assert_eq!(bytes.len(), 65);
        bytes[64] = 0x5a;
        assert_eq!(bytes[64], 0x5a);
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
        let bytes = Arc::new(RwLock::new(AlignedBuffer::zeroed(8)));
        bytes
            .write()
            .unwrap()
            .copy_from_slice(&[8, 7, 6, 5, 4, 3, 2, 1]);
        let frame = frame(VideoFrameStorage::Shared(bytes.clone()));
        assert_eq!(frame.byte_len(), 8);
        assert_eq!(
            frame.with_bytes(|data| data.to_vec()),
            Some(vec![8, 7, 6, 5, 4, 3, 2, 1])
        );
    }

    #[test]
    fn busy_shared_frame_is_skipped_instead_of_blocking_rendering() {
        let bytes = Arc::new(RwLock::new(AlignedBuffer::zeroed(8)));
        let frame = frame(VideoFrameStorage::Shared(bytes.clone()));
        let _guard = bytes.write().unwrap();
        assert_eq!(frame.with_bytes(|data| data.len()), None);
    }
}
