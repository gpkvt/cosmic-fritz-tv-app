//! Dynamically loaded libVLC engine.
//!
//! libVLC is loaded at runtime so a GStreamer-only installation can still
//! build and start. Install the distribution's libVLC runtime to use this
//! backend. Video is delivered through libVLC callbacks into a bounded
//! latest-frame slot; audio remains on libVLC's native audio output path.

use crate::{AlignedBuffer, RecordingCursor, TimeshiftCursor, VideoFrame, VideoFrameStorage};
use libloading::Library;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// Request an explicit RGBA byte layout; RV32 is native-endian XRGB
// and does not match the COSMIC texture's RGBA upload format.
const RGBA: &[u8; 5] = b"RGBA\0";

#[derive(Debug, Clone)]
pub struct VlcVideoFrame {
    pub width: u32,
    pub height: u32,
    pub sequence: u64,
    pub stride: usize,
    /// libVLC RGBA packed pixels; byte order matches the COSMIC texture format.
    pub pixels: Arc<std::sync::RwLock<AlignedBuffer>>,
}

#[derive(Debug, thiserror::Error)]
pub enum VlcError {
    #[error("libVLC is unavailable: {0}")]
    Unavailable(String),
    #[error("invalid media URL")]
    InvalidUri,
    #[error("libVLC could not create a media player")]
    PlayerCreation,
    #[error("libVLC could not start playback")]
    Start,
    #[error("the timeshift window has not accumulated the mandatory three-second delay")]
    TimeshiftNotReady,
    #[error("timeshift stream callback failed: {0}")]
    Timeshift(String),
}

#[derive(Default)]
struct PublishedFrame {
    latest: Option<VlcVideoFrame>,
    sequence: u64,
    last_frame_at: Option<Instant>,
}

const GAP_WINDOW_SECS: u64 = 10;

#[derive(Clone, Copy, Default)]
struct GapBucket {
    second: u64,
    max_ns: u64,
}

/// Longest interval between consecutive libVLC display callbacks, kept per
/// second over the last `GAP_WINDOW_SECS`. Ring buckets keep the window exact
/// to one second without storing every frame.
#[derive(Default)]
struct FrameGaps {
    last_ns: u64,
    buckets: [GapBucket; GAP_WINDOW_SECS as usize],
}

impl FrameGaps {
    fn record_frame(&mut self, now_ns: u64) {
        if self.last_ns != 0 {
            let gap = now_ns.saturating_sub(self.last_ns);
            let second = now_ns / 1_000_000_000;
            let bucket = &mut self.buckets[(second % GAP_WINDOW_SECS) as usize];
            if bucket.second != second {
                *bucket = GapBucket { second, max_ns: 0 };
            }
            bucket.max_ns = bucket.max_ns.max(gap);
        }
        self.last_ns = now_ns;
    }

    /// Worst gap in the window, including a stall still in progress now.
    fn worst_ns(&self, now_ns: u64) -> u64 {
        let now_second = now_ns / 1_000_000_000;
        let pending = if self.last_ns == 0 {
            0
        } else {
            now_ns.saturating_sub(self.last_ns)
        };
        self.buckets
            .iter()
            .filter(|bucket| now_second.saturating_sub(bucket.second) < GAP_WINDOW_SECS)
            .map(|bucket| bucket.max_ns)
            .fold(pending, u64::max)
    }
}

struct SharedVideo {
    buffers: Mutex<Vec<Arc<std::sync::RwLock<AlignedBuffer>>>>,
    // vmem's Prepare() copies pixels even when the lock callback returns
    // null. This private scratch target is therefore always supplied when
    // the UI-facing pool cannot accept a frame.
    discard_buffer: Arc<std::sync::RwLock<AlignedBuffer>>,
    width: AtomicU64,
    height: AtomicU64,
    stride: AtomicU64,
    published: Mutex<PublishedFrame>,
    decoded_frames: AtomicU64,
    published_frames: AtomicU64,
    dropped_frames: AtomicU64,
    last_callback_ns: AtomicU64,
    frame_gaps: Mutex<FrameGaps>,
}

struct CallbackFrame {
    buffer: Arc<std::sync::RwLock<AlignedBuffer>>,
    _guard: std::sync::RwLockWriteGuard<'static, AlignedBuffer>,
    width: u32,
    height: u32,
    stride: usize,
    publish: bool,
}

/// Reuse only when the pool is the sole owner. The current published frame
/// is excluded separately, and extra references mean the UI still holds a snapshot.
fn monotonic_ns() -> u64 {
    static ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    ORIGIN
        .get_or_init(Instant::now)
        .elapsed()
        .as_nanos()
        .min(u128::from(u64::MAX)) as u64
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    a
}

fn callback_buffer_reusable(buffer: &Arc<std::sync::RwLock<AlignedBuffer>>) -> bool {
    Arc::strong_count(buffer) == 1
}

#[cfg(test)]
mod recording_callback_tests {
    use super::{RecordingStream, recording_read, recording_seek};
    use crate::RecordingCursor;
    use std::ffi::c_void;
    use std::fs;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    };

    static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

    fn packet(payload: u8) -> [u8; 188] {
        let mut packet = [0xff; 188];
        packet[0] = 0x47;
        packet[1] = 0x1f;
        packet[2] = 0xff;
        packet[3] = 0x10;
        packet[4] = payload;
        packet
    }

    #[test]
    fn recording_callbacks_read_and_seek_complete_transport_packets() {
        let path = std::env::temp_dir().join(format!(
            "cosmic-vlc-recording-{}-{}.ts",
            std::process::id(),
            NEXT_FILE.fetch_add(1, Ordering::Relaxed),
        ));
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&packet(0x11));
        bytes.extend_from_slice(&packet(0x22));
        fs::write(&path, bytes).unwrap();

        let cursor = RecordingCursor::open(&path, 8_000_000).unwrap();
        let stream = Box::new(Mutex::new(RecordingStream {
            cursor,
            growing: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(false)),
            pending: Vec::new(),
            pending_offset: 0,
        }));
        let data = (&*stream as *const Mutex<RecordingStream>) as *mut c_void;
        let mut output = [0u8; 376];

        let read = unsafe { recording_read(data, output.as_mut_ptr(), output.len()) };
        assert_eq!(read, 376);
        assert_eq!(output[0], 0x47);
        assert_eq!(output[4], 0x11);
        assert_eq!(output[188], 0x47);
        assert_eq!(output[192], 0x22);
        assert_eq!(
            unsafe { recording_read(data, output.as_mut_ptr(), output.len()) },
            0
        );

        assert_eq!(unsafe { recording_seek(data, 0) }, 0);
        assert_eq!(
            unsafe { recording_read(data, output.as_mut_ptr(), 188) },
            188
        );
        assert_eq!(output[4], 0x11);
        fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
mod video_format_tests {
    use super::{PublishedFrame, SharedVideo, video_setup};
    use crate::AlignedBuffer;
    use std::ffi::{c_char, c_void};
    use std::sync::{Arc, Mutex, atomic::AtomicU64};

    #[test]
    fn setup_pads_1080_line_buffers_without_changing_visible_dimensions() {
        let shared = Arc::new(SharedVideo {
            buffers: Mutex::new(Vec::new()),
            discard_buffer: Arc::new(std::sync::RwLock::new(AlignedBuffer::zeroed(0))),
            width: AtomicU64::new(0),
            height: AtomicU64::new(0),
            stride: AtomicU64::new(0),
            published: Mutex::new(PublishedFrame::default()),
            decoded_frames: AtomicU64::new(0),
            published_frames: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            last_callback_ns: AtomicU64::new(0),
            frame_gaps: Mutex::default(),
        });
        let mut opaque = Arc::as_ptr(&shared) as *mut c_void;
        let mut chroma = [0i8; 4];
        let mut width = 720u32;
        let mut height = 1080u32;
        let mut pitch = 0u32;
        let mut lines = 0u32;
        let count = unsafe {
            video_setup(
                &mut opaque,
                chroma.as_mut_ptr() as *mut c_char,
                &mut width,
                &mut height,
                &mut pitch,
                &mut lines,
            )
        };
        assert_eq!(count, 3);
        assert_eq!(chroma, [b'R' as i8, b'G' as i8, b'B' as i8, b'A' as i8]);
        assert_eq!((width, height), (720, 1080));
        assert_eq!(pitch, 2880);
        assert_eq!(lines, 1088);
        assert_eq!(shared.width.load(std::sync::atomic::Ordering::Acquire), 720);
        assert_eq!(
            shared.height.load(std::sync::atomic::Ordering::Acquire),
            1080
        );
        assert_eq!(
            shared.stride.load(std::sync::atomic::Ordering::Acquire),
            2880
        );
        assert_eq!(shared.buffers.lock().unwrap().len(), 3);
        assert!(
            shared
                .buffers
                .lock()
                .unwrap()
                .iter()
                .all(|buffer| { buffer.read().unwrap().len() == 2880 * 1088 })
        );
    }

    #[test]
    fn setup_rejects_unreasonable_frame_allocations() {
        let shared = Arc::new(SharedVideo {
            buffers: Mutex::new(Vec::new()),
            discard_buffer: Arc::new(std::sync::RwLock::new(AlignedBuffer::zeroed(0))),
            width: AtomicU64::new(0),
            height: AtomicU64::new(0),
            stride: AtomicU64::new(0),
            published: Mutex::new(PublishedFrame::default()),
            decoded_frames: AtomicU64::new(0),
            published_frames: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            last_callback_ns: AtomicU64::new(0),
            frame_gaps: Mutex::default(),
        });
        let mut opaque = Arc::as_ptr(&shared) as *mut c_void;
        let mut chroma = [0i8; 4];
        let mut width = 8192u32;
        let mut height = 8192u32;
        let mut pitch = 0u32;
        let mut lines = 0u32;
        let count = unsafe {
            video_setup(
                &mut opaque,
                chroma.as_mut_ptr() as *mut c_char,
                &mut width,
                &mut height,
                &mut pitch,
                &mut lines,
            )
        };
        assert_eq!(count, 0);
        assert!(shared.buffers.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod callback_pool_tests {
    use super::callback_buffer_reusable;
    use crate::AlignedBuffer;
    use std::sync::{Arc, RwLock};

    #[test]
    fn published_frame_is_not_recycled_until_replaced() {
        let buffer = Arc::new(RwLock::new(AlignedBuffer::zeroed(0)));
        let published = buffer.clone();
        assert!(!callback_buffer_reusable(&buffer));
        drop(published);
        assert!(callback_buffer_reusable(&buffer));
    }

    #[test]
    fn ui_retained_frame_is_not_overwritten() {
        let buffer = Arc::new(RwLock::new(AlignedBuffer::zeroed(0)));
        let published = buffer.clone();
        let ui_snapshot = published.clone();
        assert!(!callback_buffer_reusable(&buffer));
        drop(published);
        assert!(!callback_buffer_reusable(&buffer));
        drop(ui_snapshot);
        assert!(callback_buffer_reusable(&buffer));
    }
}

#[cfg(test)]
mod callback_diagnostics_tests {
    use super::{PublishedFrame, SharedVideo, video_display, video_lock, video_unlock};
    use crate::AlignedBuffer;
    use std::ffi::c_void;
    use std::sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    };

    fn shared_video() -> Arc<SharedVideo> {
        Arc::new(SharedVideo {
            buffers: Mutex::new(
                (0..3)
                    .map(|_| Arc::new(RwLock::new(AlignedBuffer::zeroed(256))))
                    .collect(),
            ),
            discard_buffer: Arc::new(RwLock::new(AlignedBuffer::zeroed(256))),
            width: AtomicU64::new(2),
            height: AtomicU64::new(2),
            stride: AtomicU64::new(8),
            published: Mutex::new(PublishedFrame::default()),
            decoded_frames: AtomicU64::new(0),
            published_frames: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            last_callback_ns: AtomicU64::new(0),
            frame_gaps: Mutex::default(),
        })
    }

    #[test]
    fn callback_counters_track_published_frames() {
        let shared = shared_video();
        let opaque = Arc::as_ptr(&shared) as *mut c_void;
        let mut plane = std::ptr::null_mut();
        let picture = unsafe { video_lock(opaque, &mut plane) };
        assert!(!picture.is_null());
        assert!(!plane.is_null());
        unsafe {
            video_unlock(opaque, picture, std::ptr::null());
            video_display(opaque, picture);
        }
        assert_eq!(shared.decoded_frames.load(Ordering::Relaxed), 1);
        assert_eq!(shared.published_frames.load(Ordering::Relaxed), 1);
        assert_eq!(shared.dropped_frames.load(Ordering::Relaxed), 0);
        assert!(shared.last_callback_ns.load(Ordering::Relaxed) > 0);
        assert!(shared.published.lock().unwrap().last_frame_at.is_some());
    }

    #[test]
    fn callback_counters_track_frames_discarded_when_pool_is_busy() {
        let shared = shared_video();
        let retained: Vec<_> = shared.buffers.lock().unwrap().iter().cloned().collect();
        let opaque = Arc::as_ptr(&shared) as *mut c_void;
        let mut plane = std::ptr::null_mut();
        let picture = unsafe { video_lock(opaque, &mut plane) };
        assert!(!picture.is_null());
        unsafe {
            video_unlock(opaque, picture, std::ptr::null());
            video_display(opaque, picture);
        }
        assert_eq!(shared.decoded_frames.load(Ordering::Relaxed), 1);
        assert_eq!(shared.published_frames.load(Ordering::Relaxed), 0);
        assert_eq!(shared.dropped_frames.load(Ordering::Relaxed), 1);
        assert!(shared.last_callback_ns.load(Ordering::Relaxed) > 0);
        assert!(shared.published.lock().unwrap().last_frame_at.is_none());
        drop(retained);
    }
}

type LockCallback = unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> *mut c_void;
type UnlockCallback = unsafe extern "C" fn(*mut c_void, *mut c_void, *const *const c_void);
type DisplayCallback = unsafe extern "C" fn(*mut c_void, *mut c_void);
type VideoFormatCallback = unsafe extern "C" fn(
    *mut *mut c_void,
    *mut c_char,
    *mut u32,
    *mut u32,
    *mut u32,
    *mut u32,
) -> u32;
type VideoCleanupCallback = unsafe extern "C" fn(*mut c_void);
type StreamOpenCallback = unsafe extern "C" fn(*mut c_void, *mut *mut c_void, *mut u64) -> c_int;
type StreamReadCallback = unsafe extern "C" fn(*mut c_void, *mut u8, usize) -> isize;
type StreamSeekCallback = unsafe extern "C" fn(*mut c_void, u64) -> c_int;
type StreamCloseCallback = unsafe extern "C" fn(*mut c_void);

struct Api {
    _library: Library,
    instance_new: unsafe extern "C" fn(c_int, *const *const c_char) -> *mut c_void,
    instance_release: unsafe extern "C" fn(*mut c_void),
    free: unsafe extern "C" fn(*mut c_void),
    media_new_location: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    media_new_callbacks: unsafe extern "C" fn(
        *mut c_void,
        Option<StreamOpenCallback>,
        Option<StreamReadCallback>,
        Option<StreamSeekCallback>,
        Option<StreamCloseCallback>,
        *mut c_void,
    ) -> *mut c_void,
    media_release: unsafe extern "C" fn(*mut c_void),
    player_new: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    player_new_from_media: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    player_release: unsafe extern "C" fn(*mut c_void),
    player_play: unsafe extern "C" fn(*mut c_void) -> c_int,
    player_stop: unsafe extern "C" fn(*mut c_void),
    player_set_pause: unsafe extern "C" fn(*mut c_void, c_int),
    player_set_time: unsafe extern "C" fn(*mut c_void, i64),
    player_get_time: unsafe extern "C" fn(*mut c_void) -> i64,
    player_get_length: unsafe extern "C" fn(*mut c_void) -> i64,
    player_is_playing: unsafe extern "C" fn(*mut c_void) -> c_int,
    player_audio_set_volume: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    player_audio_set_mute: unsafe extern "C" fn(*mut c_void, bool),
    player_set_equalizer: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int>,
    equalizer_new: Option<unsafe extern "C" fn() -> *mut c_void>,
    equalizer_release: Option<unsafe extern "C" fn(*mut c_void)>,
    equalizer_set_preamp: Option<unsafe extern "C" fn(*mut c_void, f32) -> c_int>,
    equalizer_set_amp: Option<unsafe extern "C" fn(*mut c_void, f32, u32) -> c_int>,
    video_set_teletext: unsafe extern "C" fn(*mut c_void, c_int),
    video_toggle_teletext: unsafe extern "C" fn(*mut c_void),
    video_get_aspect_ratio: unsafe extern "C" fn(*mut c_void) -> *mut c_char,
    video_set_aspect_ratio: unsafe extern "C" fn(*mut c_void, *const c_char),
    video_set_callbacks: unsafe extern "C" fn(
        *mut c_void,
        Option<LockCallback>,
        Option<UnlockCallback>,
        Option<DisplayCallback>,
        *mut c_void,
    ),
    video_set_format_callbacks: unsafe extern "C" fn(
        *mut c_void,
        Option<VideoFormatCallback>,
        Option<VideoCleanupCallback>,
    ),
}

impl Api {
    fn load() -> Result<Self, VlcError> {
        let library = unsafe {
            Library::new("libvlc.so.5")
                .or_else(|_| Library::new("libvlc.so"))
                .map_err(|error| VlcError::Unavailable(error.to_string()))?
        };

        unsafe fn symbol<T: Copy>(library: &Library, name: &'static [u8]) -> Result<T, VlcError> {
            unsafe { library.get::<T>(name) }
                .map(|symbol| *symbol)
                .map_err(|error| VlcError::Unavailable(error.to_string()))
        }

        // SAFETY: Function signatures match libVLC's public C API. The library
        // is retained in Api for as long as any loaded function pointer is used.
        unsafe {
            Ok(Self {
                instance_new: symbol(&library, b"libvlc_new\0")?,
                instance_release: symbol(&library, b"libvlc_release\0")?,
                free: symbol(&library, b"libvlc_free\0")?,
                media_new_location: symbol(&library, b"libvlc_media_new_location\0")?,
                media_new_callbacks: symbol(&library, b"libvlc_media_new_callbacks\0")?,
                media_release: symbol(&library, b"libvlc_media_release\0")?,
                player_new: symbol(&library, b"libvlc_media_player_new\0")?,
                player_new_from_media: symbol(&library, b"libvlc_media_player_new_from_media\0")?,
                player_release: symbol(&library, b"libvlc_media_player_release\0")?,
                player_play: symbol(&library, b"libvlc_media_player_play\0")?,
                player_stop: symbol(&library, b"libvlc_media_player_stop\0")?,
                player_set_pause: symbol(&library, b"libvlc_media_player_set_pause\0")?,
                player_set_time: symbol(&library, b"libvlc_media_player_set_time\0")?,
                player_get_time: symbol(&library, b"libvlc_media_player_get_time\0")?,
                player_get_length: symbol(&library, b"libvlc_media_player_get_length\0")?,
                player_is_playing: symbol(&library, b"libvlc_media_player_is_playing\0")?,
                player_audio_set_volume: symbol(&library, b"libvlc_audio_set_volume\0")?,
                player_audio_set_mute: symbol(&library, b"libvlc_audio_set_mute\0")?,
                player_set_equalizer: library
                    .get::<unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int>(
                        b"libvlc_media_player_set_equalizer\0",
                    )
                    .ok()
                    .map(|symbol| *symbol),
                equalizer_new: library
                    .get::<unsafe extern "C" fn() -> *mut c_void>(b"libvlc_audio_equalizer_new\0")
                    .ok()
                    .map(|symbol| *symbol),
                equalizer_release: library
                    .get::<unsafe extern "C" fn(*mut c_void)>(b"libvlc_audio_equalizer_release\0")
                    .ok()
                    .map(|symbol| *symbol),
                equalizer_set_preamp: library
                    .get::<unsafe extern "C" fn(*mut c_void, f32) -> c_int>(
                        b"libvlc_audio_equalizer_set_preamp\0",
                    )
                    .ok()
                    .map(|symbol| *symbol),
                equalizer_set_amp: library
                    .get::<unsafe extern "C" fn(*mut c_void, f32, u32) -> c_int>(
                        b"libvlc_audio_equalizer_set_amp_at_index\0",
                    )
                    .ok()
                    .map(|symbol| *symbol),
                video_set_teletext: symbol(&library, b"libvlc_video_set_teletext\0")?,
                video_toggle_teletext: symbol(&library, b"libvlc_toggle_teletext\0")?,
                video_get_aspect_ratio: symbol(&library, b"libvlc_video_get_aspect_ratio\0")?,
                video_set_aspect_ratio: symbol(&library, b"libvlc_video_set_aspect_ratio\0")?,
                video_set_callbacks: symbol(&library, b"libvlc_video_set_callbacks\0")?,
                video_set_format_callbacks: symbol(
                    &library,
                    b"libvlc_video_set_format_callbacks\0",
                )?,
                _library: library,
            })
        }
    }
}

struct TimeshiftStream {
    cursor: TimeshiftCursor,
    // libVLC seeks in the logical stream address space (zero is the first
    // byte exposed to this media), while TimeshiftCursor addresses the ring.
    // Keep the mapping so demuxer seeks cannot jump to the beginning of the
    // entire retained ring or bypass the delayed live edge.
    stream_start_offset: u64,
    bitrate_bits_per_second: Arc<AtomicU64>,
    pending: Vec<u8>,
    pending_offset: usize,
    stop: Arc<AtomicBool>,
    // Bytes copied into libVLC; distinguishes input starvation from decoder stalls.
    delivered_bytes: u64,
    capture_started_at: Option<Instant>,
    initial_history_ready: bool,
}

struct RecordingStream {
    cursor: RecordingCursor,
    growing: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    pending: Vec<u8>,
    pending_offset: usize,
}

pub struct VlcPlayer {
    api: Api,
    instance: *mut c_void,
    player: *mut c_void,
    callback_state: *const SharedVideo,
    timeshift_stream: Option<Box<Mutex<TimeshiftStream>>>,
    timeshift_stop: Option<Arc<AtomicBool>>,
    recording_stream: Option<Box<Mutex<RecordingStream>>>,
    recording_stop: Option<Arc<AtomicBool>>,
    aspect_ratio_cache: Mutex<Option<(u32, u32, u32, u32)>>,
    started_at: Mutex<Option<Instant>>,
    paused: AtomicBool,
    error_reported: AtomicBool,
    teletext_transparent: AtomicBool,
}

// libVLC invokes callbacks from its own worker threads. The callback state is
// synchronized and remains alive until the player has stopped and been freed.
unsafe impl Send for VlcPlayer {}

impl VlcPlayer {
    /// Create an embedded libVLC player with native audio and callback video.
    pub fn new() -> Result<Self, VlcError> {
        let api = Api::load()?;
        let args = [
            CString::new("--no-video-title-show").expect("static argument"),
            CString::new("--quiet").expect("static argument"),
        ];
        let pointers: Vec<*const c_char> = args.iter().map(|arg| arg.as_ptr()).collect();
        let instance = unsafe { (api.instance_new)(pointers.len() as c_int, pointers.as_ptr()) };
        if instance.is_null() {
            return Err(VlcError::Unavailable("libvlc_new returned null".into()));
        }
        let player = unsafe { (api.player_new)(instance) };
        if player.is_null() {
            unsafe { (api.instance_release)(instance) };
            return Err(VlcError::PlayerCreation);
        }

        let shared = Arc::new(SharedVideo {
            buffers: Mutex::new(Vec::with_capacity(3)),
            discard_buffer: Arc::new(std::sync::RwLock::new(AlignedBuffer::zeroed(0))),
            width: AtomicU64::new(0),
            height: AtomicU64::new(0),
            stride: AtomicU64::new(0),
            published: Mutex::new(PublishedFrame::default()),
            decoded_frames: AtomicU64::new(0),
            published_frames: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            last_callback_ns: AtomicU64::new(0),
            frame_gaps: Mutex::default(),
        });
        let callback_state = Arc::into_raw(shared);
        unsafe {
            (api.video_set_callbacks)(
                player,
                Some(video_lock),
                Some(video_unlock),
                Some(video_display),
                callback_state as *mut c_void,
            );
            (api.video_set_format_callbacks)(player, Some(video_setup), None);
        }

        Ok(Self {
            api,
            instance,
            player,
            callback_state,
            timeshift_stream: None,
            timeshift_stop: None,
            recording_stream: None,
            recording_stop: None,
            aspect_ratio_cache: Mutex::new(None),
            started_at: Mutex::new(None),
            paused: AtomicBool::new(false),
            error_reported: AtomicBool::new(false),
            teletext_transparent: AtomicBool::new(false),
        })
    }

    /// Start a network or local media URL. libVLC owns demux, decode and audio.
    pub fn play_uri(&mut self, uri: &str) -> Result<(), VlcError> {
        let uri = CString::new(uri).map_err(|_| VlcError::InvalidUri)?;
        let media = unsafe { (self.api.media_new_location)(self.instance, uri.as_ptr()) };
        if media.is_null() {
            return Err(VlcError::InvalidUri);
        }
        self.play_media(media)
    }

    /// Play a recording cursor directly. A growing file waits at EOF until
    /// the capture writer appends more complete transport-stream packets.
    pub fn play_recording_cursor(
        &mut self,
        cursor: RecordingCursor,
        growing: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
    ) -> Result<(), VlcError> {
        let stop = Arc::new(AtomicBool::new(false));
        let stream = Box::new(Mutex::new(RecordingStream {
            cursor,
            growing,
            paused,
            stop: stop.clone(),
            pending: Vec::new(),
            pending_offset: 0,
        }));
        let opaque = (&*stream as *const Mutex<RecordingStream>) as *mut c_void;
        let media = unsafe {
            (self.api.media_new_callbacks)(
                self.instance,
                Some(recording_open),
                Some(recording_read),
                Some(recording_seek),
                Some(recording_close),
                opaque,
            )
        };
        if media.is_null() {
            return Err(VlcError::PlayerCreation);
        }
        let result = self.play_media(media);
        if result.is_ok() {
            self.recording_stream = Some(stream);
            self.recording_stop = Some(stop);
        } else {
            stop.store(true, Ordering::Release);
        }
        result
    }

    /// Feed libVLC from the bounded timeshift ring, preserving the minimum
    /// three-second live delay while capture continues independently.
    pub fn play_timeshift(
        &mut self,
        mut cursor: TimeshiftCursor,
        bitrate_bits_per_second: Arc<AtomicU64>,
    ) -> Result<(), VlcError> {
        let bitrate = bitrate_bits_per_second.load(Ordering::Relaxed).max(1);
        let delay_bytes = bitrate.saturating_mul(3) / 8;
        let window = cursor
            .window()
            .map_err(|error| VlcError::Timeshift(error.to_string()))?;
        // If a full delayed window already exists, start at its delayed edge.
        // That history has already aged for at least three seconds, so the read
        // callback must not impose another three-second startup wait.
        let initial_history_ready =
            timeshift_history_ready(window.oldest_offset, window.live_offset, delay_bytes);
        if initial_history_ready {
            cursor
                .seek_to(window.live_offset.saturating_sub(delay_bytes))
                .map_err(|error| VlcError::Timeshift(error.to_string()))?;
        }
        let stream_start_offset = cursor.offset();
        let stop = Arc::new(AtomicBool::new(false));
        let stream = Box::new(Mutex::new(TimeshiftStream {
            cursor,
            stream_start_offset,
            bitrate_bits_per_second,
            pending: Vec::new(),
            pending_offset: 0,
            stop: stop.clone(),
            delivered_bytes: 0,
            capture_started_at: None,
            initial_history_ready,
        }));
        let opaque = (&*stream as *const Mutex<TimeshiftStream>) as *mut c_void;
        let media = unsafe {
            (self.api.media_new_callbacks)(
                self.instance,
                Some(timeshift_open),
                Some(timeshift_read),
                Some(timeshift_seek),
                Some(timeshift_close),
                opaque,
            )
        };
        if media.is_null() {
            return Err(VlcError::PlayerCreation);
        }
        let result = self.play_media(media);
        if result.is_ok() {
            self.timeshift_stream = Some(stream);
            self.timeshift_stop = Some(stop);
        } else {
            stop.store(true, Ordering::Release);
        }
        result
    }

    fn play_media(&mut self, media: *mut c_void) -> Result<(), VlcError> {
        if let Ok(mut cache) = self.aspect_ratio_cache.lock() {
            *cache = None;
        }
        if media.is_null() {
            return Err(VlcError::InvalidUri);
        }
        let player = unsafe { (self.api.player_new_from_media)(media) };
        unsafe { (self.api.media_release)(media) };
        if player.is_null() {
            return Err(VlcError::PlayerCreation);
        }

        if let Some(stop) = self.timeshift_stop.take() {
            stop.store(true, Ordering::Release);
        }
        if let Some(stop) = self.recording_stop.take() {
            stop.store(true, Ordering::Release);
        }
        unsafe {
            (self.api.player_stop)(self.player);
            (self.api.player_release)(self.player);
        }
        self.timeshift_stream = None;
        self.recording_stream = None;
        // DVB-C channels are presented in a 16:9 viewport regardless of
        // incomplete or incorrect aspect-ratio metadata in the transport stream.
        static ASPECT_RATIO_16_9: &[u8] = b"16:9\0";
        unsafe {
            (self.api.video_set_aspect_ratio)(player, ASPECT_RATIO_16_9.as_ptr().cast());
            (self.api.video_set_callbacks)(
                player,
                Some(video_lock),
                Some(video_unlock),
                Some(video_display),
                self.callback_state as *mut c_void,
            );
            (self.api.video_set_format_callbacks)(player, Some(video_setup), None);
        }
        // Never expose the previous channel's last frame or timestamp while
        // the new decoder is starting. Keep sequence monotonic for UI snapshots.
        let shared = unsafe { &*self.callback_state };
        if let Ok(mut published) = shared.published.lock() {
            published.latest = None;
            published.last_frame_at = None;
        }
        if let Ok(mut gaps) = shared.frame_gaps.lock() {
            *gaps = FrameGaps::default();
        }
        self.player = player;
        if unsafe { (self.api.player_play)(self.player) } != 0 {
            return Err(VlcError::Start);
        }
        if let Ok(mut started_at) = self.started_at.lock() {
            *started_at = Some(Instant::now());
        }
        self.paused.store(false, Ordering::Release);
        self.error_reported.store(false, Ordering::Release);
        self.teletext_transparent.store(false, Ordering::Release);
        Ok(())
    }

    pub fn stop(&mut self) {
        if let Some(stop) = self.timeshift_stop.take() {
            stop.store(true, Ordering::Release);
        }
        if let Some(stop) = self.recording_stop.take() {
            stop.store(true, Ordering::Release);
        }
        unsafe { (self.api.player_stop)(self.player) };
        self.timeshift_stream = None;
        self.recording_stream = None;
        self.paused.store(false, Ordering::Release);
        self.error_reported.store(false, Ordering::Release);
        if let Ok(mut started_at) = self.started_at.lock() {
            *started_at = None;
        }
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
        unsafe { (self.api.player_set_pause)(self.player, i32::from(paused)) };
    }

    /// Reposition the live timeshift stream without restarting libVLC.
    /// The requested byte offset is clamped so it can never consume the
    /// mandatory three-second live delay.
    /// (cursor offset, oldest retained offset, live offset, bitrate).
    pub fn timeshift_progress(&self) -> Option<(u64, u64, u64, u64)> {
        let stream = self.timeshift_stream.as_ref()?;
        let stream = stream.try_lock().ok()?;
        let window = stream.cursor.window().ok()?;
        let bitrate = stream
            .bitrate_bits_per_second
            .load(Ordering::Relaxed)
            .max(1);
        let delivered_offset = timeshift_delivered_offset(
            stream.cursor.offset(),
            stream.pending.len(),
            stream.pending_offset,
        );
        Some((
            delivered_offset,
            window.oldest_offset,
            window.live_offset,
            bitrate,
        ))
    }

    /// Bytes copied from the timeshift ring into libVLC since this input opened.
    pub fn timeshift_delivered_bytes(&self) -> Option<u64> {
        let stream = self.timeshift_stream.as_ref()?;
        let stream = stream.try_lock().ok()?;
        Some(stream.delivered_bytes)
    }

    pub fn seek_timeshift_relative(&self, seconds: i64) -> Result<u64, VlcError> {
        let stream = self
            .timeshift_stream
            .as_ref()
            .ok_or_else(|| VlcError::Timeshift("no active timeshift input".into()))?;
        let mut stream = stream
            .lock()
            .map_err(|_| VlcError::Timeshift("timeshift input lock is poisoned".into()))?;
        let window = stream
            .cursor
            .window()
            .map_err(|error| VlcError::Timeshift(error.to_string()))?;
        let bitrate = stream
            .bitrate_bits_per_second
            .load(Ordering::Relaxed)
            .max(1);
        let delay = bitrate.saturating_mul(3) / 8;
        let delta = (bitrate / 8).saturating_mul(seconds.unsigned_abs());
        // The ring cursor can be ahead of bytes already handed to libVLC
        // because its read callback fills a small pending chunk. Seek from the
        // delivered position, not from that read-ahead cursor.
        let current_offset = timeshift_delivered_offset(
            stream.cursor.offset(),
            stream.pending.len(),
            stream.pending_offset,
        );
        let requested = if seconds < 0 {
            current_offset.saturating_sub(delta)
        } else {
            current_offset.saturating_add(delta)
        };
        let delayed_edge = window.live_offset.saturating_sub(delay);
        let position = stream
            .cursor
            .seek_to(requested.min(delayed_edge))
            .map_err(|error| VlcError::Timeshift(error.to_string()))?;
        if window.live_offset.saturating_sub(position) < delay {
            return Err(VlcError::TimeshiftNotReady);
        }
        stream.pending.clear();
        stream.pending_offset = 0;
        Ok(position)
    }

    pub fn seek_timeshift_bytes(&self, requested: u64) -> Result<u64, VlcError> {
        let stream = self
            .timeshift_stream
            .as_ref()
            .ok_or_else(|| VlcError::Timeshift("no active timeshift input".into()))?;
        let mut stream = stream
            .lock()
            .map_err(|_| VlcError::Timeshift("timeshift input lock is poisoned".into()))?;
        let window = stream
            .cursor
            .window()
            .map_err(|error| VlcError::Timeshift(error.to_string()))?;
        let bitrate = stream
            .bitrate_bits_per_second
            .load(Ordering::Relaxed)
            .max(1);
        let delay = bitrate.saturating_mul(3) / 8;
        let delayed_edge = window.live_offset.saturating_sub(delay);
        let position = stream
            .cursor
            .seek_to(requested.min(delayed_edge))
            .map_err(|error| VlcError::Timeshift(error.to_string()))?;
        if window.live_offset.saturating_sub(position) < delay {
            return Err(VlcError::TimeshiftNotReady);
        }
        stream.pending.clear();
        stream.pending_offset = 0;
        Ok(position)
    }

    pub fn recording_progress(&self) -> Option<(u64, u64, u64)> {
        let stream = self.recording_stream.as_ref()?;
        let stream = stream.try_lock().ok()?;
        Some((
            stream.cursor.offset(),
            stream.cursor.recorded_bytes().ok()?,
            stream.cursor.behind_live_seconds().ok()?,
        ))
    }

    pub fn seek_recording_bytes(&self, offset: u64) -> Result<u64, VlcError> {
        let stream = self
            .recording_stream
            .as_ref()
            .ok_or_else(|| VlcError::Timeshift("no active recording input".into()))?;
        let mut stream = stream
            .lock()
            .map_err(|_| VlcError::Timeshift("recording input lock is poisoned".into()))?;
        let position = stream
            .cursor
            .seek_to(offset)
            .map_err(|error| VlcError::Timeshift(error.to_string()))?;
        let position_ms = stream.cursor.position_ms();
        stream.pending.clear();
        stream.pending_offset = 0;
        drop(stream);
        // Notify libVLC's demuxer as well as repositioning the custom stream
        // cursor, so already buffered packets from the previous position drain.
        unsafe { (self.api.player_set_time)(self.player, position_ms.min(i64::MAX as u64) as i64) };
        Ok(position)
    }

    pub fn seek_ms(&self, position: u64) {
        unsafe { (self.api.player_set_time)(self.player, position.min(i64::MAX as u64) as i64) };
    }

    pub fn position_ms(&self) -> Option<u64> {
        let position = unsafe { (self.api.player_get_time)(self.player) };
        (position >= 0).then_some(position as u64)
    }

    pub fn duration_ms(&self) -> Option<u64> {
        let duration = unsafe { (self.api.player_get_length)(self.player) };
        (duration >= 0).then_some(duration as u64)
    }

    /// Select a DVB teletext page, or zero to disable the teletext overlay.
    pub fn set_teletext_page(&self, page: u16) {
        let page = if page < 1000 { i32::from(page) } else { 100 };
        unsafe { (self.api.video_set_teletext)(self.player, page) };
    }

    /// Match the requested teletext background transparency.
    pub fn set_teletext_transparent(&self, transparent: bool) {
        let previous = self
            .teletext_transparent
            .swap(transparent, Ordering::AcqRel);
        if previous != transparent {
            // libVLC 3.0 exposes a toggle API for teletext transparency.
            unsafe { (self.api.video_toggle_teletext)(self.player) };
        }
    }

    /// Match the application's normalized 0.0–1.0 volume scale.
    pub fn set_volume(&self, volume: f64) -> Result<(), VlcError> {
        let percent = (volume.clamp(0.0, 1.0) * 100.0).round() as c_int;
        let result = unsafe { (self.api.player_audio_set_volume)(self.player, percent) };
        if result == 0 {
            Ok(())
        } else {
            Err(VlcError::Start)
        }
    }

    pub fn set_muted(&self, muted: bool) {
        unsafe { (self.api.player_audio_set_mute)(self.player, muted) };
    }

    /// Apply the native libVLC ten-band graphic equalizer. The equalizer
    /// object is copied by libVLC when attached to the player and can then be
    /// released immediately.
    pub fn set_equalizer(
        &self,
        enabled: bool,
        preamp_db: f32,
        bands_db: &[f32; 10],
    ) -> Result<(), VlcError> {
        let (Some(set_player), Some(new), Some(release), Some(set_preamp), Some(set_amp)) = (
            self.api.player_set_equalizer,
            self.api.equalizer_new,
            self.api.equalizer_release,
            self.api.equalizer_set_preamp,
            self.api.equalizer_set_amp,
        ) else {
            return Err(VlcError::Unavailable(
                "libVLC equalizer API is unavailable".into(),
            ));
        };
        if !enabled {
            let result = unsafe { set_player(self.player, ptr::null_mut()) };
            return if result == 0 {
                Ok(())
            } else {
                Err(VlcError::Start)
            };
        }
        let equalizer = unsafe { new() };
        if equalizer.is_null() {
            return Err(VlcError::PlayerCreation);
        }
        let mut valid = unsafe { set_preamp(equalizer, preamp_db.clamp(-20.0, 20.0)) == 0 };
        for (index, gain) in bands_db.iter().enumerate() {
            valid &= unsafe { set_amp(equalizer, gain.clamp(-20.0, 20.0), index as u32) == 0 };
        }
        let result = if valid {
            unsafe { set_player(self.player, equalizer) }
        } else {
            -1
        };
        unsafe { release(equalizer) };
        if result == 0 {
            Ok(())
        } else {
            Err(VlcError::Start)
        }
    }

    pub fn is_playing(&self) -> bool {
        self.paused.load(Ordering::Acquire)
            || unsafe { (self.api.player_is_playing)(self.player) == 1 }
    }

    /// Report a stopped stream after allowing for the three-second timeshift
    /// preroll and libVLC's initial demux/decoder startup.
    pub fn poll_error(&self) -> Option<String> {
        if self.paused.load(Ordering::Acquire) {
            return None;
        }
        let started_at = self
            .started_at
            .try_lock()
            .ok()
            .and_then(|started| *started)?;
        if started_at.elapsed() < Duration::from_secs(8) || self.is_playing() {
            return None;
        }
        if let Some(stream) = &self.timeshift_stream {
            let Ok(stream) = stream.try_lock() else {
                return None;
            };
            let capture_started_at = stream.capture_started_at?;
            let window = stream.cursor.window().ok()?;
            let bitrate = stream
                .bitrate_bits_per_second
                .load(Ordering::Relaxed)
                .max(1);
            let delay = bitrate.saturating_mul(3) / 8;
            if capture_started_at.elapsed() < Duration::from_secs(3)
                || window.live_offset.saturating_sub(stream.cursor.offset()) <= delay
            {
                return None;
            }
            let shared = unsafe { &*self.callback_state };
            // A callback may be active while every frame is intentionally
            // discarded because the UI still holds its bounded frame pool.
            // That is not a decoder-start failure and must not suppress the
            // stopped-player check.
            if shared.decoded_frames.load(Ordering::Relaxed) == 0 {
                return None;
            }
        }
        if let Some(stream) = &self.recording_stream {
            let Ok(stream) = stream.try_lock() else {
                return None;
            };
            let length = stream.cursor.recorded_bytes().unwrap_or(u64::MAX);
            let at_end = stream.cursor.offset() >= length;
            if stream.growing.load(Ordering::Acquire) && at_end {
                return None;
            }
            if !stream.growing.load(Ordering::Acquire) && length > 0 && at_end {
                return None;
            }
        }
        let duration = self.duration_ms().unwrap_or(0);
        let position = self.position_ms().unwrap_or(0);
        if duration > 0 && position.saturating_add(500) >= duration {
            return None;
        }
        self.error_reported
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| "libVLC stopped playback unexpectedly.".into())
    }

    fn pixel_aspect_ratio(&self, width: u32, height: u32) -> (u32, u32) {
        if let Ok(cache) = self.aspect_ratio_cache.try_lock()
            && let Some((cached_width, cached_height, par_n, par_d)) = *cache
            && cached_width == width
            && cached_height == height
        {
            return (par_n, par_d);
        }

        let aspect_ptr = unsafe { (self.api.video_get_aspect_ratio)(self.player) };
        let mut par = (1, 1);
        let mut cache_result = false;
        if !aspect_ptr.is_null() {
            cache_result = true;
            let aspect = unsafe { CStr::from_ptr(aspect_ptr) }.to_string_lossy();
            if let Some((numerator, denominator)) = aspect.split_once(':')
                && let (Ok(numerator), Ok(denominator)) =
                    (numerator.parse::<u32>(), denominator.parse::<u32>())
                && numerator > 0
                && denominator > 0
            {
                let pixel_n = u64::from(numerator) * u64::from(height);
                let pixel_d = u64::from(denominator) * u64::from(width.max(1));
                let divisor = gcd(pixel_n, pixel_d).max(1);
                par = (
                    (pixel_n / divisor).min(u64::from(u32::MAX)) as u32,
                    (pixel_d / divisor).min(u64::from(u32::MAX)) as u32,
                );
            }
            unsafe { (self.api.free)(aspect_ptr.cast()) };
        }
        if cache_result && let Ok(mut cache) = self.aspect_ratio_cache.try_lock() {
            *cache = Some((width, height, par.0, par.1));
        }
        par
    }

    /// Age of the last libVLC vmem display callback, independent of whether
    /// the UI-facing frame pool accepted that frame.
    pub fn video_age(&self) -> Option<Duration> {
        let shared = unsafe { &*self.callback_state };
        let last = shared.last_callback_ns.load(Ordering::Relaxed);
        (last != 0).then(|| Duration::from_nanos(monotonic_ns().saturating_sub(last)))
    }

    pub fn diagnostics(&self) -> Vec<String> {
        let shared = unsafe { &*self.callback_state };
        let callbacks = shared.decoded_frames.load(Ordering::Relaxed);
        let published_count = shared.published_frames.load(Ordering::Relaxed);
        let dropped = shared.dropped_frames.load(Ordering::Relaxed);
        let callback_ns = shared.last_callback_ns.load(Ordering::Relaxed);
        let callback_age = if callback_ns == 0 {
            "n/a".to_owned()
        } else {
            format!(
                "{:.1}s",
                monotonic_ns().saturating_sub(callback_ns) as f64 / 1_000_000_000.0
            )
        };
        let published_age = shared
            .published
            .try_lock()
            .map(|state| {
                state.last_frame_at.map_or_else(
                    || "n/a".to_owned(),
                    |at| format!("{:.1}s", at.elapsed().as_secs_f64()),
                )
            })
            .unwrap_or_else(|_| "busy".into());
        vec![format!(
            "libVLC active={}, paused={}, vmem-callbacks={callbacks}, published={published_count}, dropped={dropped}, last-callback-age={callback_age}, last-published-age={published_age}",
            self.is_playing(),
            self.paused.load(Ordering::Acquire)
        )]
    }

    /// Lock-free summary of libVLC frame callbacks for the playback readout.
    pub fn frame_summary(&self) -> String {
        let shared = unsafe { &*self.callback_state };
        let decoded = shared.decoded_frames.load(Ordering::Relaxed);
        let shown = shared.published_frames.load(Ordering::Relaxed);
        let dropped = shared.dropped_frames.load(Ordering::Relaxed);
        let age = self
            .video_age()
            .map_or_else(|| "n/a".to_owned(), |age| ms_field(age.as_millis()));
        let input = self.timeshift_delivered_bytes().map_or_else(
            || "n/a".to_owned(),
            |bytes| format!("{:.1} MB", bytes as f64 / 1_000_000.0),
        );
        let worst = shared.frame_gaps.try_lock().ok().map_or_else(
            || "busy".to_owned(),
            |gaps| ms_field(u128::from(gaps.worst_ns(monotonic_ns()) / 1_000_000)),
        );
        format!(
            "decoded {decoded} · shown {shown} · dropped {dropped} · input {input} · last frame {age} · worst gap {worst} (last 10 s)"
        )
    }

    pub fn latest_frame(&self) -> Option<VideoFrame> {
        let shared = unsafe { &*self.callback_state };
        let frame = shared.published.try_lock().ok()?.latest.clone()?;
        let (par_n, par_d) = self.pixel_aspect_ratio(frame.width, frame.height);
        Some(VideoFrame {
            width: frame.width,
            height: frame.height,
            sequence: frame.sequence,
            // libVLC does not expose a frame-rate callback in this interface.
            fps_n: 25,
            fps_d: 1,
            par_n,
            par_d,
            storage: VideoFrameStorage::Shared(frame.pixels),
            stride: frame.stride,
            offset: 0,
        })
    }
}

impl Drop for VlcPlayer {
    fn drop(&mut self) {
        unsafe {
            if let Some(stop) = self.timeshift_stop.take() {
                stop.store(true, Ordering::Release);
            }
            if let Some(stop) = self.recording_stop.take() {
                stop.store(true, Ordering::Release);
            }
            (self.api.player_stop)(self.player);
            (self.api.player_release)(self.player);
            self.timeshift_stream = None;
            self.recording_stream = None;
            (self.api.instance_release)(self.instance);
            drop(Arc::from_raw(self.callback_state));
        }
    }
}

unsafe extern "C" fn recording_open(
    opaque: *mut c_void,
    data: *mut *mut c_void,
    size: *mut u64,
) -> c_int {
    if opaque.is_null() || data.is_null() || size.is_null() {
        return -1;
    }
    let stream = unsafe { &*(opaque as *const Mutex<RecordingStream>) };
    let Ok(stream) = stream.lock() else {
        return -1;
    };
    let length = stream.cursor.recorded_bytes().unwrap_or(0);
    unsafe {
        *data = opaque;
        *size = if stream.growing.load(Ordering::Acquire) {
            u64::MAX
        } else {
            length
        };
    }
    0
}

unsafe extern "C" fn recording_read(data: *mut c_void, output: *mut u8, length: usize) -> isize {
    if data.is_null() || output.is_null() {
        return -1;
    }
    if length == 0 {
        return 0;
    }
    let stream_mutex = unsafe { &*(data as *const Mutex<RecordingStream>) };
    let Ok(mut stream) = stream_mutex.lock() else {
        return -1;
    };
    let output = unsafe { std::slice::from_raw_parts_mut(output, length.min(64 * 1024)) };
    let mut copied = 0usize;

    while copied < output.len() {
        if stream.stop.load(Ordering::Acquire) {
            break;
        }
        if stream.paused.load(Ordering::Acquire) {
            drop(stream);
            std::thread::sleep(Duration::from_millis(10));
            stream = match stream_mutex.lock() {
                Ok(stream) => stream,
                Err(_) => return if copied > 0 { copied as isize } else { -1 },
            };
            continue;
        }
        if stream.pending_offset < stream.pending.len() {
            let take = (stream.pending.len() - stream.pending_offset).min(output.len() - copied);
            output[copied..copied + take].copy_from_slice(
                &stream.pending[stream.pending_offset..stream.pending_offset + take],
            );
            stream.pending_offset += take;
            copied += take;
            continue;
        }
        match stream.cursor.read_next(64 * 1024) {
            Ok(Some(bytes)) => {
                stream.pending = bytes;
                stream.pending_offset = 0;
            }
            Ok(None) if stream.growing.load(Ordering::Acquire) => {
                drop(stream);
                std::thread::sleep(Duration::from_millis(25));
                stream = match stream_mutex.lock() {
                    Ok(stream) => stream,
                    Err(_) => return if copied > 0 { copied as isize } else { -1 },
                };
            }
            Ok(None) => return copied as isize,
            Err(_) => return if copied > 0 { copied as isize } else { -1 },
        }
    }
    copied as isize
}

unsafe extern "C" fn recording_seek(data: *mut c_void, offset: u64) -> c_int {
    if data.is_null() {
        return -1;
    }
    let stream = unsafe { &*(data as *const Mutex<RecordingStream>) };
    let Ok(mut stream) = stream.lock() else {
        return -1;
    };
    match stream.cursor.seek_to(offset) {
        Ok(_) => {
            stream.pending.clear();
            stream.pending_offset = 0;
            0
        }
        Err(_) => -1,
    }
}

unsafe extern "C" fn recording_close(_data: *mut c_void) {}

unsafe extern "C" fn timeshift_open(
    opaque: *mut c_void,
    data: *mut *mut c_void,
    size: *mut u64,
) -> c_int {
    if opaque.is_null() || data.is_null() || size.is_null() {
        return -1;
    }
    unsafe {
        *data = opaque;
        *size = u64::MAX;
    }
    0
}

unsafe extern "C" fn timeshift_read(data: *mut c_void, output: *mut u8, length: usize) -> isize {
    if data.is_null() || output.is_null() {
        return -1;
    }
    if length == 0 {
        return 0;
    }
    let stream_mutex = unsafe { &*(data as *const Mutex<TimeshiftStream>) };
    let Ok(mut stream) = stream_mutex.lock() else {
        return -1;
    };
    let output = unsafe { std::slice::from_raw_parts_mut(output, length.min(64 * 1024)) };
    let mut copied = 0usize;

    while copied < output.len() {
        if stream.stop.load(Ordering::Acquire) {
            break;
        }
        if stream.pending_offset < stream.pending.len() {
            let take = (stream.pending.len() - stream.pending_offset).min(output.len() - copied);
            output[copied..copied + take].copy_from_slice(
                &stream.pending[stream.pending_offset..stream.pending_offset + take],
            );
            stream.pending_offset += take;
            stream.delivered_bytes += take as u64;
            copied += take;
            continue;
        }

        let window = match stream.cursor.window() {
            Ok(window) => window,
            Err(_) => return if copied > 0 { copied as isize } else { -1 },
        };
        if window.live_offset > 0 && stream.capture_started_at.is_none() {
            stream.capture_started_at = Some(Instant::now());
        }
        let bitrate = stream
            .bitrate_bits_per_second
            .load(Ordering::Relaxed)
            .max(1);
        let delay = bitrate.saturating_mul(3) / 8;
        let readable_edge = window.live_offset.saturating_sub(delay);
        let readable_bytes = readable_edge.saturating_sub(stream.cursor.offset());
        let capture_age_ready = timeshift_capture_age_ready(
            stream.initial_history_ready,
            stream.capture_started_at,
            Instant::now(),
        );
        let aligned_readable = readable_bytes / 188 * 188;

        // No bitrate pacing on this pull path. The delayed readable edge alone
        // enforces the three-second lag. A second rate cap derived from a
        // two-second bitrate estimate only adds read-side stalls and bursts
        // that libVLC's PCR-driven demux clock then has to absorb.
        if !capture_age_ready || aligned_readable == 0 {
            // Never hold the cursor mutex while waiting; seek/stop callbacks
            // must remain able to proceed.
            drop(stream);
            std::thread::sleep(Duration::from_millis(10));
            stream = match stream_mutex.lock() {
                Ok(stream) => stream,
                Err(_) => return if copied > 0 { copied as isize } else { -1 },
            };
            continue;
        }
        let read_limit = (64 * 1024).min(aligned_readable as usize);
        match stream.cursor.read_next(read_limit) {
            Ok(Some(bytes)) => {
                stream.pending = bytes;
                stream.pending_offset = 0;
            }
            Ok(None) => {
                drop(stream);
                std::thread::sleep(Duration::from_millis(10));
                stream = match stream_mutex.lock() {
                    Ok(stream) => stream,
                    Err(_) => return if copied > 0 { copied as isize } else { -1 },
                };
            }
            Err(_) => return if copied > 0 { copied as isize } else { -1 },
        }
    }
    copied as isize
}

fn timeshift_history_ready(oldest_offset: u64, live_offset: u64, delay_bytes: u64) -> bool {
    delay_bytes > 0 && live_offset.saturating_sub(oldest_offset) >= delay_bytes
}

fn timeshift_capture_age_ready(
    initial_history_ready: bool,
    capture_started_at: Option<Instant>,
    now: Instant,
) -> bool {
    initial_history_ready
        || capture_started_at
            .is_some_and(|started| now.saturating_duration_since(started) >= Duration::from_secs(3))
}

fn timeshift_delivered_offset(
    cursor_offset: u64,
    pending_len: usize,
    pending_offset: usize,
) -> u64 {
    cursor_offset.saturating_sub(pending_len.saturating_sub(pending_offset) as u64)
}

fn timeshift_seek_target(
    stream_start_offset: u64,
    logical_offset: u64,
    oldest_offset: u64,
    live_offset: u64,
    bitrate_bits_per_second: u64,
) -> Option<u64> {
    let mandatory_delay = bitrate_bits_per_second.max(1).saturating_mul(3) / 8;
    let requested = stream_start_offset.saturating_add(logical_offset);
    let Some(delayed_live_edge) = live_offset.checked_sub(mandatory_delay) else {
        // Demuxers may probe/seek to byte zero immediately after opening the
        // stream, before the initial three-second window has accumulated.
        // Accept only that initial position; timeshift_read still blocks until
        // the capture has aged three seconds and the delayed byte edge is readable.
        return (logical_offset == 0).then_some(stream_start_offset.max(oldest_offset));
    };
    let target = requested.max(oldest_offset).min(delayed_live_edge);
    (live_offset.saturating_sub(target) >= mandatory_delay).then_some(target)
}

#[cfg(test)]
mod timeshift_seek_tests {
    use super::{
        timeshift_capture_age_ready, timeshift_delivered_offset, timeshift_history_ready,
        timeshift_seek_target,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn retained_history_satisfies_the_initial_delay_without_an_extra_wait() {
        let delay_bytes = 8_000_000_u64 * 3 / 8;
        let retained_bytes = delay_bytes + 188 * 32;
        assert!(timeshift_history_ready(0, retained_bytes, delay_bytes));
        let now = Instant::now();
        assert!(timeshift_capture_age_ready(true, None, now));
    }

    #[test]
    fn incomplete_history_still_requires_three_seconds_of_capture_age() {
        let delay_bytes = 8_000_000_u64 * 3 / 8;
        let retained_bytes = delay_bytes.saturating_sub(188);
        assert!(!timeshift_history_ready(0, retained_bytes, delay_bytes));
        let now = Instant::now();
        assert!(!timeshift_capture_age_ready(
            false,
            Some(now - Duration::from_secs(2)),
            now,
        ));
        assert!(timeshift_capture_age_ready(
            false,
            Some(now - Duration::from_secs(3)),
            now,
        ));
    }

    #[test]
    fn relative_seeks_use_bytes_delivered_to_libvlc_not_read_ahead() {
        assert_eq!(timeshift_delivered_offset(10_000, 4_000, 1_000), 7_000);
        assert_eq!(timeshift_delivered_offset(10_000, 4_000, 4_000), 10_000);
    }

    #[test]
    fn libvlc_logical_seek_is_translated_from_stream_origin() {
        // 8 Mbps means a 3 MB mandatory delay. Stream begins at 5 MB.
        assert_eq!(
            timeshift_seek_target(5_000_000, 1_000_000, 2_000_000, 12_000_000, 8_000_000),
            Some(6_000_000)
        );
    }

    #[test]
    fn libvlc_seek_is_clamped_to_retained_history_and_delayed_edge() {
        assert_eq!(
            timeshift_seek_target(1_000_000, 0, 4_000_000, 12_000_000, 8_000_000),
            Some(4_000_000)
        );
        assert_eq!(
            timeshift_seek_target(1_000_000, u64::MAX, 4_000_000, 12_000_000, 8_000_000),
            Some(9_000_000)
        );
    }

    #[test]
    fn initial_zero_seek_is_safe_while_mandatory_delay_accumulates() {
        assert_eq!(
            timeshift_seek_target(0, 0, 0, 2_000_000, 8_000_000),
            Some(0)
        );
        assert_eq!(timeshift_seek_target(0, 188, 0, 2_000_000, 8_000_000), None);
    }
}

unsafe extern "C" fn timeshift_seek(data: *mut c_void, offset: u64) -> c_int {
    if data.is_null() {
        return -1;
    }
    let stream = unsafe { &*(data as *const Mutex<TimeshiftStream>) };
    let Ok(mut stream) = stream.lock() else {
        return -1;
    };
    let window = match stream.cursor.window() {
        Ok(window) => window,
        Err(_) => return -1,
    };
    let bitrate = stream
        .bitrate_bits_per_second
        .load(Ordering::Relaxed)
        .max(1);
    let mandatory_delay = bitrate.saturating_mul(3) / 8;
    // libVLC's callback offset is relative to the beginning of this media,
    // not to the underlying ring file. Clamp it to retained history and the
    // mandatory delayed live edge before translating it back to ring space.
    let Some(bounded_target) = timeshift_seek_target(
        stream.stream_start_offset,
        offset,
        window.oldest_offset,
        window.live_offset,
        bitrate,
    ) else {
        return -1;
    };
    match stream.cursor.seek_to(bounded_target) {
        Ok(position) if window.live_offset.saturating_sub(position) >= mandatory_delay => {
            stream.pending.clear();
            stream.pending_offset = 0;
            0
        }
        Ok(_) | Err(_) => -1,
    }
}

unsafe extern "C" fn timeshift_close(_data: *mut c_void) {}

unsafe extern "C" fn video_setup(
    opaque: *mut *mut c_void,
    chroma: *mut c_char,
    width: *mut u32,
    height: *mut u32,
    pitches: *mut u32,
    lines: *mut u32,
) -> u32 {
    if opaque.is_null()
        || chroma.is_null()
        || width.is_null()
        || height.is_null()
        || pitches.is_null()
        || lines.is_null()
    {
        return 0;
    }
    let shared_ptr = unsafe { *opaque as *const SharedVideo };
    if shared_ptr.is_null() {
        return 0;
    }
    let shared = unsafe { &*shared_ptr };
    let width_value = unsafe { *width };
    let height_value = unsafe { *height };
    if width_value == 0 || height_value == 0 {
        return 0;
    }
    let row_bytes = match width_value.checked_mul(4) {
        Some(value) => value,
        None => return 0,
    };
    // libVLC recommends scanline pitches aligned to 32 bytes.
    let stride = match row_bytes.checked_add(31) {
        Some(value) => value & !31,
        None => return 0,
    };
    // VLC's optimized pixel-copy paths may read padded scanlines. The
    // format callback contract recommends line counts, like pitches, be
    // multiples of 32. Keep the visible height unchanged, but allocate and
    // report enough padded lines for those vectorized paths.
    let padded_lines = match height_value.checked_add(31) {
        Some(value) => value & !31,
        None => return 0,
    };
    let size = match (stride as usize).checked_mul(padded_lines as usize) {
        Some(value) if value <= 64 * 1024 * 1024 => value,
        _ => return 0,
    };
    unsafe {
        ptr::copy_nonoverlapping(RGBA.as_ptr().cast::<c_char>(), chroma, 4);
        *pitches = stride;
        *lines = padded_lines;
    }
    let mut buffers = match shared.buffers.lock() {
        Ok(buffers) => buffers,
        Err(_) => return 0,
    };
    *buffers = (0..3)
        .map(|_| Arc::new(std::sync::RwLock::new(AlignedBuffer::zeroed(size))))
        .collect();
    // The fallback is never published to the UI. vmem's Prepare() always
    // copies into the pointer returned by lock(), even if that callback
    // returns null, so every valid callback invocation needs writable memory.
    match shared.discard_buffer.write() {
        Ok(mut discard) => *discard = AlignedBuffer::zeroed(size),
        Err(_) => return 0,
    }
    shared.width.store(width_value as u64, Ordering::Release);
    shared.height.store(height_value as u64, Ordering::Release);
    shared.stride.store(stride as u64, Ordering::Release);
    3
}

unsafe extern "C" fn video_lock(opaque: *mut c_void, planes: *mut *mut c_void) -> *mut c_void {
    if planes.is_null() {
        return ptr::null_mut();
    }
    // Never leave an uninitialized plane pointer behind. More importantly,
    // never return null for a valid setup: VLC 3.0's vmem Prepare() does not
    // check the lock callback result before calling picture_CopyPixels().
    unsafe { *planes = ptr::null_mut() };
    if opaque.is_null() {
        return ptr::null_mut();
    }
    let shared = unsafe { &*(opaque as *const SharedVideo) };
    let width = shared.width.load(Ordering::Acquire) as u32;
    let height = shared.height.load(Ordering::Acquire) as u32;
    let stride = shared.stride.load(Ordering::Acquire) as usize;
    if width == 0 || height == 0 || stride == 0 {
        return ptr::null_mut();
    }

    // Prefer a free UI-facing buffer. The published-frame lock prevents a
    // concurrent snapshot from retaining the current frame between the
    // refcount check and acquisition of its write lock.
    if let Ok(published) = shared.published.try_lock()
        && let Ok(buffers) = shared.buffers.try_lock()
    {
        let latest = published.latest.as_ref().map(|frame| &frame.pixels);
        for buffer in buffers.iter() {
            if latest.is_some_and(|latest| Arc::ptr_eq(latest, buffer))
                || !callback_buffer_reusable(buffer)
            {
                continue;
            }
            let guard: std::sync::RwLockWriteGuard<'_, AlignedBuffer> = match buffer.try_write() {
                Ok(guard) => guard,
                Err(_) => continue,
            };
            // SAFETY: SharedVideo and its buffer pool outlive all libVLC callbacks.
            let mut guard: std::sync::RwLockWriteGuard<'static, AlignedBuffer> =
                unsafe { std::mem::transmute(guard) };
            unsafe { *planes = guard.as_mut_ptr() as *mut c_void };
            return Box::into_raw(Box::new(CallbackFrame {
                buffer: buffer.clone(),
                _guard: guard,
                width,
                height,
                stride,
                publish: true,
            }))
            .cast();
        }
    }

    // The normal pool is busy or retained by the UI. Use a private scratch
    // frame instead: vmem can complete its copy safely, then unlock/display
    // discard it without exposing stale or partially-written pixels.
    shared.dropped_frames.fetch_add(1, Ordering::Relaxed);
    let guard = match shared.discard_buffer.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let mut guard: std::sync::RwLockWriteGuard<'static, AlignedBuffer> =
        unsafe { std::mem::transmute(guard) };
    unsafe { *planes = guard.as_mut_ptr() as *mut c_void };
    Box::into_raw(Box::new(CallbackFrame {
        buffer: shared.discard_buffer.clone(),
        _guard: guard,
        width,
        height,
        stride,
        publish: false,
    }))
    .cast()
}
unsafe extern "C" fn video_unlock(
    opaque: *mut c_void,
    picture: *mut c_void,
    _planes: *const *const c_void,
) {
    if opaque.is_null() || picture.is_null() {
        return;
    }
    let shared = unsafe { &*(opaque as *const SharedVideo) };
    // libVLC calls display after unlock with the same picture pointer.
    // Keep the callback frame (and its pixel buffer/write guard) alive until
    // display; freeing it here leaves vmem's subsequent pixel copy dangling.
    let frame = unsafe { &*(picture as *const CallbackFrame) };
    if !frame.publish {
        return;
    }
    if let Ok(mut published) = shared.published.try_lock() {
        published.sequence = published.sequence.wrapping_add(1);
        published.last_frame_at = Some(Instant::now());
        published.latest = Some(VlcVideoFrame {
            width: frame.width,
            height: frame.height,
            sequence: published.sequence,
            stride: frame.stride,
            pixels: frame.buffer.clone(),
        });
        shared.published_frames.fetch_add(1, Ordering::Relaxed);
    } else {
        shared.dropped_frames.fetch_add(1, Ordering::Relaxed);
    }
}

unsafe extern "C" fn video_display(opaque: *mut c_void, picture: *mut c_void) {
    if !picture.is_null() {
        if !opaque.is_null() {
            let shared = unsafe { &*(opaque as *const SharedVideo) };
            shared.decoded_frames.fetch_add(1, Ordering::Relaxed);
            let now = monotonic_ns().max(1);
            shared.last_callback_ns.store(now, Ordering::Relaxed);
            if let Ok(mut gaps) = shared.frame_gaps.try_lock() {
                gaps.record_frame(now);
            }
        }
        // SAFETY: this is the Box allocated by video_lock and retained by
        // video_unlock. libVLC's display callback ends the picture lifetime.
        drop(unsafe { Box::from_raw(picture as *mut CallbackFrame) });
    }
}
#[cfg(test)]
mod frame_gap_tests {
    use super::FrameGaps;

    const S: u64 = 1_000_000_000;

    #[test]
    fn worst_gap_reports_the_longest_interval_in_the_window() {
        let mut gaps = FrameGaps::default();
        gaps.record_frame(5 * S);
        gaps.record_frame(5 * S + S / 25);
        gaps.record_frame(7 * S);
        assert_eq!(gaps.worst_ns(7 * S), 2 * S - S / 25);
    }

    #[test]
    fn gaps_older_than_the_window_are_forgotten() {
        let mut gaps = FrameGaps::default();
        gaps.record_frame(S);
        gaps.record_frame(4 * S);
        gaps.record_frame(5 * S);
        assert_eq!(gaps.worst_ns(5 * S), 3 * S);
        assert_eq!(gaps.worst_ns(20 * S), 15 * S);
        gaps.record_frame(20 * S);
        assert_eq!(gaps.worst_ns(20 * S), 15 * S);
        // The 15 s gap was in second 20; once that second leaves the window
        // only the still-running gap since the frame at 20 s remains.
        assert_eq!(gaps.worst_ns(31 * S), 11 * S);
    }

    #[test]
    fn a_stall_in_progress_counts_before_the_next_frame() {
        let mut gaps = FrameGaps::default();
        gaps.record_frame(S);
        assert_eq!(gaps.worst_ns(6 * S), 5 * S);
    }
}

/// Fixed-width millisecond field for the readout. Zero-padding keeps the text
/// width constant while the value changes, so the row does not jump.
fn ms_field(ms: u128) -> String {
    format!("{:05} ms", ms.min(99_999))
}

#[cfg(test)]
mod ms_field_tests {
    use super::ms_field;

    #[test]
    fn the_width_does_not_change_with_the_value() {
        let width = ms_field(0).len();
        for value in [1, 9, 10, 99, 120, 999, 12_345, 99_999, 500_000] {
            assert_eq!(ms_field(value).len(), width, "value {value}");
        }
        assert_eq!(ms_field(40), "00040 ms");
    }
}
