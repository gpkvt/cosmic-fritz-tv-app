use chrono::Datelike;
use cosmic::iced::{Alignment, Length, Subscription};
use cosmic::prelude::*;
use cosmic::widget;
use fritz_tv_core::{
    DvbCParams, Playlist, Programme, RtpPacket, RtpReorderBuffer, SatIpError, SatIpRtcpStatus,
    TunerPool, XmltvGuide,
};
use fritz_tv_playback::{
    PlaybackStats, Player, RecordingCursor, TimeshiftCursor, TimeshiftStore, TimeshiftWriter,
    VideoFrame,
};
use fritz_tv_store::{RecordingRule, ScheduledRecording, Store};
use std::time::{Duration, Instant};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use tokio::sync::oneshot;
use url::Url;

/// Timing of the first channel tune after the app starts. Each milestone is
/// the time from the click until the UI first observed it. RTP and timeshift
/// milestones count only after this tune's tuner reports ready, so earlier
/// traffic from other receivers cannot satisfy them.
#[derive(Clone, Copy, Debug)]
struct FirstTuneTiming {
    started: Instant,
    ready_at: Option<Instant>,
    live_at_ready: Option<u64>,
    rtp: Option<Duration>,
    timeshift: Option<Duration>,
    frame: Option<Duration>,
}

const FIRST_TUNE_TIMING_LIMIT: Duration = Duration::from_secs(60);

/// Record each first-tune milestone once. Returns the updated timing, the log
/// lines to append, and whether timing is finished.
fn advance_first_tune_timing(
    timing: FirstTuneTiming,
    now: Instant,
    ready: bool,
    rtp_at: Option<Instant>,
    live_offset: u64,
    frame_shown: bool,
) -> (FirstTuneTiming, Vec<String>, bool) {
    let mut timing = timing;
    let mut lines = Vec::new();
    let since = now.saturating_duration_since(timing.started);
    let ms = |duration: Duration| format!("{:.0} ms", duration.as_secs_f64() * 1000.0);
    if timing.ready_at.is_none() && ready {
        timing.ready_at = Some(now);
        timing.live_at_ready = Some(live_offset);
    }
    if timing.rtp.is_none()
        && let Some(ready_at) = timing.ready_at
        && let Some(at) = rtp_at.filter(|at| *at >= ready_at)
    {
        let elapsed = at.saturating_duration_since(timing.started);
        timing.rtp = Some(elapsed);
        lines.push(format!(
            "First tune: first RTP packet after {}",
            ms(elapsed)
        ));
    }
    if timing.timeshift.is_none()
        && let Some(base) = timing.live_at_ready
        && live_offset > base
    {
        timing.timeshift = Some(since);
        lines.push(format!(
            "First tune: first timeshift write observed after {}",
            ms(since)
        ));
    }
    if timing.frame.is_none() && frame_shown {
        timing.frame = Some(since);
        lines.push(format!(
            "First tune: first video frame observed after {}",
            ms(since)
        ));
    }
    let complete = timing.rtp.is_some() && timing.timeshift.is_some() && timing.frame.is_some();
    let expired = !complete && since >= FIRST_TUNE_TIMING_LIMIT;
    if expired {
        let show = |value: Option<Duration>| value.map_or_else(|| "not seen".to_owned(), ms);
        lines.push(format!(
            "First tune: timing stopped after 60 s (RTP {}, timeshift write {}, first frame {})",
            show(timing.rtp),
            show(timing.timeshift),
            show(timing.frame),
        ));
    }
    (timing, lines, complete || expired)
}

/// The mandatory live delay. Within it the viewer is simply live, so the
/// status shows no offset.
const LIVE_DELAY_SECONDS: u64 = 3;

fn clock_text(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

/// Status text for the timeshift position. Only a real rewind shows its offset
/// from live; the built-in live delay is not shown to the viewer.
fn timeshift_position_label(buffered: u64, behind: u64) -> String {
    if behind <= LIVE_DELAY_SECONDS {
        format!("BUFFER {}", clock_text(buffered))
    } else {
        format!(
            "BUFFER {}  ·  −{} LIVE",
            clock_text(buffered),
            clock_text(behind)
        )
    }
}

/// Which channels the list shows. Cycled from the toolbar button.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ChannelFilter {
    #[default]
    All,
    Favorites,
    NotFavorites,
}

impl ChannelFilter {
    fn allows(self, is_favorite: bool) -> bool {
        match self {
            Self::All => true,
            Self::Favorites => is_favorite,
            Self::NotFavorites => !is_favorite,
        }
    }

    fn next(self) -> Self {
        match self {
            Self::All => Self::Favorites,
            Self::Favorites => Self::NotFavorites,
            Self::NotFavorites => Self::All,
        }
    }
}

/// A right-click toggles a favourite when the button is released on the same
/// channel it was pressed on, regardless of how long it was held.
fn release_favorite_right_click(
    pending: &mut Option<(Page, String)>,
    page: Page,
    url: &str,
) -> Option<String> {
    let (pressed_page, pressed_url) = pending.take()?;
    (pressed_page == page && pressed_url == url).then_some(pressed_url)
}

fn glass_background(alpha: f32) -> cosmic::iced::Background {
    // Flat, neutral glass: let the live picture show through without
    // decorative borders, gradients, or rounded-card styling.
    cosmic::iced::Background::Color(cosmic::iced::Color::from_rgba(
        0.12,
        0.15,
        0.19,
        alpha.clamp(0.0, 1.0),
    ))
}

fn contrasting_text_color(background: cosmic::iced::Color) -> cosmic::iced::Color {
    // Compare WCAG relative luminance so progress text stays legible against
    // whichever accent colour the active COSMIC theme uses for the filled bar.
    let linear = |channel: f32| {
        if channel <= 0.04045 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    };
    let luminance = 0.2126 * linear(background.r)
        + 0.7152 * linear(background.g)
        + 0.0722 * linear(background.b);
    if luminance > 0.179 {
        cosmic::iced::Color::from_rgb(0.05, 0.05, 0.05)
    } else {
        cosmic::iced::Color::from_rgb(1.0, 1.0, 1.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Tv,
    Guide,
    Recordings,
    Teletext,
    Equalizer,
    Settings,
    Log,
}

const RECORDING_PRE_ROLL_SECONDS: i64 = 5 * 60;
const RECORDING_POST_ROLL_SECONDS: i64 = 10 * 60;

pub type ChannelData = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<bool>,
);
type VideoImageAllocation = iced_runtime::core::image::Allocation;
type VideoImageHandle = cosmic::iced::widget::image::Handle;

#[derive(Debug, Clone)]
struct ChannelEntry {
    name: String,
    detail: String,
    url: String,
    logo: Option<String>,
    tvg_id: Option<String>,
    hd_url: Option<String>,
    sd_url: Option<String>,
}

#[derive(Debug, Clone)]
struct SeriesRuleDraft {
    channel_id: String,
    identity_title: String,
    search_title: String,
    weekday: String,
}

fn duration_label(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

fn playbar_tooltip<'a>(
    content: impl Into<Element<'a, Message>>,
    label: &'static str,
) -> Element<'a, Message> {
    widget::tooltip(
        content,
        widget::text::body(label),
        widget::tooltip::Position::Top,
    )
    .into()
}

// Some message variants remain intentionally available for programmatic teletext navigation
// even when the current minimal UI does not construct them directly.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum Message {
    SelectPage(Page),
    ActivatePageTab(cosmic::widget::segmented_button::Entity),
    SelectChannel(usize),
    GuideSelectChannel(usize),
    ReconnectChannel(Page, usize),
    StartChannelDrag(Page, usize),
    DropChannel(Page, usize),
    HoverChannelDrop(Page, usize),
    FavoriteRightPress(Page, String),
    FavoriteRightRelease(Page, String),
    CycleChannelFilter,
    EnterFullscreen,
    ExitFullscreen,
    ToggleFullscreen,
    FullscreenActivity,
    FullscreenIdleTick,
    ImportPlaylist,
    PlaylistLoaded(Result<(Vec<ChannelData>, String), String>),
    FritzBoxAutoSyncLoaded(Result<(Vec<ChannelData>, String), String>),
    LibraryLoaded(Result<Vec<ChannelData>, String>),
    SavedChannelLogosLoaded(Result<(Vec<ChannelData>, usize, usize), String>),
    DownloadAllChannelLogos,
    ChannelLogosDownloaded(Result<(Vec<ChannelData>, usize, usize), String>),
    ChannelLogoProgressTick,
    FrameTick,
    VideoFrameTick,
    TeletextImagePrepared(u64, Option<VideoImageHandle>),
    TeletextImageAllocated(u64, Option<VideoImageAllocation>),
    EpgTick,
    ToggleProgrammeInfo,
    ToggleOverlays,
    TogglePlaybackPause,
    TimeshiftSeekBackward,
    TimeshiftSeekForward,
    TimeshiftGoStart,
    TimeshiftGoLive,
    ToggleChannelQuality,
    ChannelStep(i32),
    ChannelFirst,
    ChannelLast,
    StopPlayback,
    StartRecording,
    StopRecording,
    PlayRecording(String),
    StopRecordingPlayback,
    SeekRecording(i64),
    RecordingGoLive,
    DeleteRecording(String),
    EditRecording(String),
    RecordingEditTitleChanged(String),
    SaveRecordingTitle,
    CancelRecordingEdit,
    ToggleMute,
    VolumeDown,
    VolumeUp,
    ToggleTeletext,
    TeletextPageChanged(String),
    TeletextCommonPageChanged(String),
    TeletextSubpageChanged(String),
    TeletextZoomChanged(f32),
    ToggleTeletextTransparency,
    SetTeletextPage(u16),
    ApplyTeletextSubpage,
    TeletextPreviousPage,
    TeletextNextPage,
    TeletextHome,
    TeletextPreviousSubpage,
    TeletextNextSubpage,
    TeletextAllSubpages,
    SetTeletextEnabled(bool),
    DiscoverFritzBox,
    FritzBoxAddressChanged(String),
    FritzBoxUsernameChanged(String),
    FritzBoxPasswordChanged(String),
    ImportFritzBox,
    ClearChannelImports,
    ClearChannelsOnImportChanged(bool),
    SetStatusBarVisible(bool),
    SetLogTabVisible(bool),
    PlaybackEngineChanged(String),
    GraphicEqEnabledChanged(bool),
    GraphicEqPreampChanged(f32),
    GraphicEqBandChanged(usize, f32),
    VideoBrightnessChanged(f32),
    VideoContrastChanged(f32),
    VideoGammaChanged(f32),
    VideoZoomChanged(f32),
    VideoAutoCropToggled(bool),
    VideoAspectRatioChanged(String),
    TimeshiftDirectoryChanged(String),
    TimeshiftCapacityChanged(String),
    SetTimeshiftRam(bool),
    SetTimeshiftExtendedEnabled(bool),
    SetTimeshiftUnlimited(bool),
    SetTimeshiftReserve(bool),
    ApplyTimeshiftSettings,
    SetAutoDeleteViewed(bool),
    SetAutoDeleteOlder(bool),
    RecordingRetentionDaysChanged(String),
    RecordingBitrateChanged(String),
    SetKeepRecordingsForever(bool),
    RecordingListRetentionDaysChanged(String),
    AddManualFritzBox,
    FritzBoxDiscovered(Result<String, String>),
    FritzBoxDiscoveryTick,
    ImportEpg,
    GuideSearchChanged(String),
    ToggleGuideSearch,
    GuideTimeChanged(i64),
    EpgLoaded(Result<Vec<Programme>, String>),
    EitPersisted(Result<Vec<Programme>, String>),
    SetReminder(usize),
    ScheduleRecording(usize, i64),
    CancelScheduledRecording(String),
    RecordingSchedulerTick,
    AddSeriesRecording(usize),
    EditSeriesRecording(String, String),
    SeriesRuleSearchTitleChanged(String),
    SeriesRuleWeekdayChanged(String),
    SaveSeriesRule,
    CancelSeriesRule,
    RemoveSeriesRecording(String, String),
    ReminderTick,
    CopyStatus,
    CopyLatestPlaybackLog,
    CopyLog,
    LogFilterChanged(String),
    LogFilterPresetSelected(String),
    LogCopyLinesChanged(String),
    LogCopyMinutesChanged(String),
    CopyLogLastLines,
    CopyLogLastMinutes,
    Noop,
    ClearLog,
}

pub struct TvApp {
    core: cosmic::Core,
    page: Page,
    page_tab_model: cosmic::widget::segmented_button::SingleSelectModel,
    selected_channel: Option<usize>,
    selected_channel_page: Option<Page>,
    tv_channels: Vec<ChannelEntry>,
    favorite_urls: HashSet<String>,
    channel_filter: ChannelFilter,
    drag_source: Option<(Page, usize)>,
    drag_target: Option<(Page, usize)>,
    favorite_right_press: Option<(Page, String)>,
    player: Option<Player>,
    timeshift_store: Option<TimeshiftStore>,
    timeshift_cursor: Arc<Mutex<Option<TimeshiftCursor>>>,
    timeshift_directory: String,
    timeshift_capacity_gib: String,
    timeshift_ram: bool,
    timeshift_extended_enabled: bool,
    timeshift_extended_active: bool,
    timeshift_extended_runtime_active: Arc<AtomicBool>,
    timeshift_extended_pending: Option<bool>,
    timeshift_unlimited: bool,
    timeshift_reserve_enabled: bool,
    video_frame: Option<VideoFrame>,
    teletext_frame: Option<VideoFrame>,
    teletext_image: Option<VideoImageAllocation>,
    pending_teletext_frame: Option<VideoFrame>,
    teletext_upload_generation: u64,
    teletext_visible: bool,
    teletext_enabled: bool,
    playback_engine: String,
    graphic_eq: fritz_tv_playback::GraphicEqPlugin,
    video_brightness: f32,
    video_contrast: f32,
    video_gamma: f32,
    video_zoom: f32,
    video_auto_crop: bool,
    video_crop: fritz_tv_playback::CropPixels,
    video_crop_tracker: fritz_tv_playback::BorderTracker,
    video_crop_sampled_at: Option<Instant>,
    first_tune_pending: bool,
    first_tune_timing: Option<FirstTuneTiming>,
    video_aspect_ratio: String,
    teletext_page: String,
    teletext_subpage: String,
    teletext_zoom: f32,
    teletext_transparent: bool,
    volume: f64,
    muted: bool,
    programmes: Vec<Programme>,
    scheduled_recordings: Vec<ScheduledRecording>,
    recording_rules: Vec<RecordingRule>,
    series_rule_draft: Option<SeriesRuleDraft>,
    last_series_schedule_scan: Option<Instant>,
    programme_index: HashMap<String, Vec<usize>>,
    guide_search: String,
    guide_search_visible: bool,
    guide_time_offset_hours: i64,
    eit_queue: Arc<Mutex<Vec<Programme>>>,
    eit_persist_pending: bool,
    playback_active: bool,
    playback_paused: bool,
    prefer_hd: bool,
    fullscreen_video: bool,
    overlays_visible: bool,
    fullscreen_infobar_visible: bool,
    fullscreen_infobar_until: Option<Instant>,
    programme_info_visible: bool,
    programme_info_until: Option<Instant>,
    last_current_programme_id: Option<String>,
    volume_indicator_until: Option<Instant>,
    satip_task: Option<tokio::task::JoinHandle<()>>,
    satip_stop: Option<oneshot::Sender<()>>,
    recording_task: Option<tokio::task::JoinHandle<()>>,
    recording_stop: Option<oneshot::Sender<()>>,
    recording_active: bool,
    recording_status: Arc<Mutex<String>>,
    recording_current_path: Arc<Mutex<Option<PathBuf>>>,
    recording_growing: Arc<AtomicBool>,
    recording_playback_active: bool,
    recording_return_channel: Option<usize>,
    recording_playback_filename: Option<String>,
    recording_playback_cursor: Arc<Mutex<Option<RecordingCursor>>>,
    recording_reader_paused: Arc<AtomicBool>,
    recording_playback_growing: Arc<AtomicBool>,
    recording_editing: Option<String>,
    recording_edit_title: String,
    epg_scan_task: Option<tokio::task::JoinHandle<()>>,
    tuner_pools: Arc<Mutex<HashMap<SocketAddr, TunerPool>>>,
    satip_tuner_ready: Arc<AtomicBool>,
    satip_generation: Arc<AtomicU64>,
    satip_error: Arc<Mutex<Option<String>>>,
    satip_progress: Arc<Mutex<Option<String>>>,
    satip_bitrate: Arc<Mutex<Option<String>>>,
    satip_quality: Arc<Mutex<Option<u8>>>,
    satip_rtp_activity: Arc<Mutex<Option<Instant>>>,
    satip_started_at: Option<Instant>,
    satip_engine_failed: bool,
    signal_bad_since: Option<Instant>,
    signal_good_since: Option<Instant>,
    last_video_frame_at: Option<Instant>,
    last_video_decode_progress_at: Option<Instant>,
    rebuffer_count: u64,
    rebuffering_active: bool,
    last_video_decoded_frames: u64,
    last_recovery_attempt: Option<Instant>,
    playlist_restart_attempts: u8,
    playlist_restart_started_at: Option<Instant>,
    satip_log: Arc<Mutex<Vec<String>>>,
    fritzbox_address: String,
    fritzbox_username: String,
    fritzbox_password: String,
    clear_channels_on_import: bool,
    fritzbox_discovery_progress: Arc<Mutex<Option<String>>>,
    fritzbox_discovery_active: bool,
    status: String,
    status_bar_visible: bool,
    log_tab_visible: bool,
    buffering_animation_frame: usize,
    playback_bitrate: Option<String>,
    auto_delete_viewed: bool,
    auto_delete_older: bool,
    recording_retention_days: String,
    recording_bitrate_mbps: String,
    keep_recordings_forever: bool,
    recording_list_retention_days: String,
    logo_download_active: bool,
    logo_download_progress: Arc<Mutex<(usize, usize)>>,
    log_entries: Vec<String>,
    log_filter: String,
    log_copy_lines: String,
    log_copy_minutes: String,
}

fn keyboard_shortcut(event: cosmic::iced::keyboard::Event) -> Option<Message> {
    use cosmic::iced::keyboard::{Event, Key, key::Named};
    let Event::KeyPressed { key, modifiers, .. } = event else {
        return None;
    };
    let control = modifiers.control();
    let alt = modifiers.alt();
    let shift = modifiers.shift();

    if matches!(&key, Key::Character(character) if character.as_str() == " ") {
        return Some(Message::ToggleOverlays);
    }

    if let Key::Named(named) = key {
        return match named {
            Named::Escape => Some(Message::ExitFullscreen),
            Named::F11 => Some(if shift {
                Message::ExitFullscreen
            } else {
                Message::ToggleFullscreen
            }),
            Named::ArrowUp | Named::PageUp => Some(Message::ChannelStep(-1)),
            Named::ArrowDown | Named::PageDown => Some(Message::ChannelStep(1)),
            Named::Home => Some(Message::ChannelFirst),
            Named::End => Some(Message::ChannelLast),
            Named::ArrowLeft if alt => Some(Message::ChannelStep(-1)),
            Named::ArrowRight if alt => Some(Message::ChannelStep(1)),
            _ => None,
        };
    }

    let Key::Character(character) = key else {
        return None;
    };
    let key = character.to_ascii_lowercase();
    if control {
        return match key.as_str() {
            "1" => Some(Message::SelectPage(Page::Tv)),
            "2" => Some(Message::SelectPage(Page::Guide)),
            "3" => Some(Message::SelectPage(Page::Recordings)),
            "4" => Some(Message::SelectPage(Page::Settings)),
            "5" => Some(Message::SelectPage(Page::Log)),
            "6" => Some(Message::SelectPage(Page::Teletext)),
            _ => None,
        };
    }
    if alt {
        return None;
    }
    match key.as_str() {
        "f" => Some(Message::ToggleFullscreen),
        "i" => Some(Message::ToggleProgrammeInfo),
        "p" => Some(Message::TogglePlaybackPause),
        "s" => Some(Message::StopPlayback),
        "m" => Some(Message::ToggleMute),
        "t" => Some(Message::ToggleTeletext),
        "+" | "=" | "]" => Some(Message::VolumeUp),
        "-" | "[" => Some(Message::VolumeDown),
        _ => None,
    }
}

impl cosmic::Application for TvApp {
    type Executor = cosmic::executor::Default;
    type Flags = ();
    type Message = Message;

    const APP_ID: &'static str = "io.github.gpkvt.cosmic-fritz-tv";

    fn core(&self) -> &cosmic::Core {
        &self.core
    }
    fn core_mut(&mut self) -> &mut cosmic::Core {
        &mut self.core
    }

    fn init(core: cosmic::Core, _flags: ()) -> (Self, Task<cosmic::Action<Message>>) {
        let (player, status) = match Player::new() {
            Ok(player) => (
                Some(player),
                "Playback ready. Import a channel playlist to get started.".to_owned(),
            ),
            Err(error) => (
                None,
                format!(
                    "Playback initialization failed: {error}. Playlist management remains available."
                ),
            ),
        };
        let timeshift_ram = load_timeshift_ram();
        let timeshift_extended_enabled = load_timeshift_extended_enabled();
        // Disk timeshift is explicitly sized by the user; legacy unlimited
        // mode is migrated to a concrete capacity rather than consuming all
        // free space without a user-selected limit.
        let timeshift_unlimited = false;
        let timeshift_reserve_enabled = load_timeshift_reserve_enabled();
        let timeshift_directory = if timeshift_ram {
            "/dev/shm/cosmic-fritz-tv-timeshift".to_owned()
        } else {
            load_timeshift_directory()
        };
        let mut timeshift_capacity_gib = load_timeshift_capacity_gib();
        if timeshift_ram
            && timeshift_capacity_gib
                .parse::<u32>()
                .is_ok_and(|gib| gib > 8)
        {
            timeshift_capacity_gib = "8".into();
        } else if !timeshift_ram
            && timeshift_capacity_gib
                .parse::<u32>()
                .is_ok_and(|gib| gib < 8)
        {
            // Migrate the former 1–16 GiB disk setting to the new 8 GiB
            // minimum without invalidating the mandatory timeshift store.
            timeshift_capacity_gib = "8".into();
        }
        let timeshift_store = if timeshift_extended_enabled {
            open_timeshift_store(
                &timeshift_directory,
                &timeshift_capacity_gib,
                timeshift_unlimited,
                timeshift_ram,
                timeshift_reserve_enabled,
            )
            .ok()
        } else {
            open_mandatory_fallback_timeshift_store().ok()
        };
        let favorite_urls = load_favorite_urls();
        let channel_filter = if favorite_urls.is_empty() {
            ChannelFilter::All
        } else {
            ChannelFilter::Favorites
        };
        let log_tab_visible = load_log_tab_visible();
        let graphic_eq = load_graphic_eq_plugin();
        let page_tab_model = build_page_tab_model(log_tab_visible, graphic_eq.settings().enabled);
        let scheduled_recordings = app_data_dir()
            .ok()
            .and_then(|dir| {
                std::fs::create_dir_all(&dir).ok()?;
                let store = Store::open(dir.join("tv.sqlite3")).ok()?;
                let _ = store.recover_interrupted_recordings();
                store.load_scheduled_recordings().ok()
            })
            .unwrap_or_default();
        let mut app = Self {
            core,
            page: Page::Tv,
            page_tab_model,
            selected_channel: None,
            selected_channel_page: None,
            tv_channels: Vec::new(),
            favorite_urls,
            channel_filter,
            drag_source: None,
            drag_target: None,
            favorite_right_press: None,
            player,
            timeshift_store,
            timeshift_cursor: Arc::new(Mutex::new(None)),
            timeshift_directory,
            timeshift_capacity_gib,
            timeshift_ram,
            timeshift_extended_enabled,
            timeshift_extended_active: timeshift_extended_enabled,
            timeshift_extended_runtime_active: Arc::new(AtomicBool::new(
                timeshift_extended_enabled,
            )),
            timeshift_extended_pending: None,
            timeshift_unlimited,
            timeshift_reserve_enabled,
            video_frame: None,
            teletext_frame: None,
            teletext_image: None,
            pending_teletext_frame: None,
            teletext_upload_generation: 0,
            teletext_visible: false,
            teletext_enabled: load_teletext_enabled(),
            playback_engine: load_playback_engine(),
            graphic_eq,
            video_brightness: load_f32_preference("video-brightness", 0.0, -0.5, 0.5),
            video_contrast: load_f32_preference("video-contrast", 1.0, 0.5, 1.5),
            video_gamma: load_f32_preference("video-gamma", 1.0, 0.5, 2.0),
            video_zoom: load_f32_preference("video-zoom", 1.0, 1.0, 2.0),
            video_auto_crop: load_bool_preference("video-auto-crop", false),
            video_crop: Default::default(),
            video_crop_tracker: Default::default(),
            video_crop_sampled_at: None,
            first_tune_pending: true,
            first_tune_timing: None,
            video_aspect_ratio: load_video_aspect_ratio(),
            teletext_page: "100".into(),
            teletext_subpage: String::new(),
            teletext_zoom: 1.0,
            teletext_transparent: false,
            volume: 1.0,
            muted: false,
            programmes: Vec::new(),
            scheduled_recordings,
            recording_rules: load_recording_rules(),
            series_rule_draft: None,
            last_series_schedule_scan: None,
            programme_index: HashMap::new(),
            guide_search: String::new(),
            guide_search_visible: false,
            guide_time_offset_hours: 0,
            eit_queue: Arc::new(Mutex::new(Vec::new())),
            eit_persist_pending: false,
            playback_active: false,
            playback_paused: false,
            prefer_hd: true,
            fullscreen_video: false,
            overlays_visible: true,
            fullscreen_infobar_visible: true,
            fullscreen_infobar_until: None,
            programme_info_visible: true,
            programme_info_until: None,
            last_current_programme_id: None,
            volume_indicator_until: None,
            satip_task: None,
            satip_stop: None,
            recording_task: None,
            recording_stop: None,
            recording_active: false,
            recording_status: Arc::new(Mutex::new("No active recording".into())),
            recording_current_path: Arc::new(Mutex::new(None)),
            recording_growing: Arc::new(AtomicBool::new(false)),
            recording_playback_active: false,
            recording_return_channel: None,
            recording_playback_filename: None,
            recording_playback_cursor: Arc::new(Mutex::new(None)),
            recording_reader_paused: Arc::new(AtomicBool::new(false)),
            recording_playback_growing: Arc::new(AtomicBool::new(false)),
            recording_editing: None,
            recording_edit_title: String::new(),
            epg_scan_task: None,
            tuner_pools: Arc::new(Mutex::new(HashMap::new())),
            satip_tuner_ready: Arc::new(AtomicBool::new(false)),
            satip_generation: Arc::new(AtomicU64::new(0)),
            satip_error: Arc::new(Mutex::new(None)),
            satip_progress: Arc::new(Mutex::new(None)),
            satip_bitrate: Arc::new(Mutex::new(None)),
            satip_quality: Arc::new(Mutex::new(None)),
            satip_rtp_activity: Arc::new(Mutex::new(None)),
            satip_started_at: None,
            satip_engine_failed: false,
            signal_bad_since: None,
            signal_good_since: None,
            last_video_frame_at: None,
            last_video_decode_progress_at: None,
            rebuffer_count: 0,
            rebuffering_active: false,
            last_video_decoded_frames: 0,
            last_recovery_attempt: None,
            playlist_restart_attempts: 0,
            playlist_restart_started_at: None,
            satip_log: Arc::new(Mutex::new(Vec::new())),
            fritzbox_address: load_fritzbox_address(),
            fritzbox_username: String::new(),
            fritzbox_password: String::new(),
            clear_channels_on_import: false,
            fritzbox_discovery_progress: Arc::new(Mutex::new(None)),
            fritzbox_discovery_active: false,
            logo_download_active: false,
            logo_download_progress: Arc::new(Mutex::new((0, 0))),
            log_entries: vec![format!(
                "{}  {}",
                chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                status
            )],
            log_filter: String::new(),
            log_copy_lines: "100".into(),
            log_copy_minutes: "5".into(),
            status_bar_visible: load_status_bar_visible(),
            log_tab_visible,
            buffering_animation_frame: 0,
            playback_bitrate: None,
            auto_delete_viewed: load_bool_preference("auto-delete-viewed", false),
            auto_delete_older: load_bool_preference("auto-delete-older", false),
            recording_retention_days: load_recording_retention_days(),
            recording_bitrate_mbps: load_recording_bitrate_mbps(),
            keep_recordings_forever: load_bool_preference("keep-recordings-forever", false),
            recording_list_retention_days: load_recording_list_retention_days(),
            status,
        };
        let title_task = app
            .core
            .main_window_id()
            .map(|id| app.set_window_title("COSMIC FRITZ! TV".to_owned(), id))
            .unwrap_or_else(Task::none);
        let maximize_task = app
            .core
            .main_window_id()
            .map(|id| {
                cosmic::iced::window::maximize(id, true)
                    .map(|_: ()| cosmic::Action::App(Message::Noop))
            })
            .unwrap_or_else(Task::none);
        let library_task =
            cosmic::task::future(async { Message::LibraryLoaded(load_saved_channels().await) });
        let logo_task = cosmic::task::future(async {
            Message::SavedChannelLogosLoaded(
                download_all_channel_logos(Arc::new(Mutex::new((0, 0)))).await,
            )
        });
        let epg_task =
            cosmic::task::future(async { Message::EpgLoaded(load_saved_programmes().await) });
        let auto_sync_task = match crate::fritzbox::validate_manual_address(&app.fritzbox_address) {
            Ok(address) => cosmic::task::future(async move {
                Message::FritzBoxAutoSyncLoaded(
                    import_fritzbox_playlist(address, String::new(), String::new(), false).await,
                )
            }),
            Err(_) => Task::none(),
        };
        (
            app,
            Task::batch(vec![
                title_task,
                maximize_task,
                library_task,
                logo_task,
                epg_task,
                auto_sync_task,
            ]),
        )
    }

    fn view(&self) -> Element<'_, Message> {
        if self.fullscreen_video {
            // Native fullscreen video with the EPG panel layered over the
            // picture. The info panel is shown briefly after channel changes,
            // then FrameTick hides it automatically.
            let video: Element<'_, Message> = if let Some(frame) = &self.video_frame {
                video_shader_view(frame, true, self.video_adjustments())
            } else {
                widget::container(widget::text::title2("Waiting for live video…"))
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill)
                    .into()
            };
            let mut fullscreen = cosmic::iced::widget::Stack::new()
                .push(video)
                .width(Length::Fill)
                .height(Length::Fill);
            if self.playback_active
                && self.selected_channel_page == Some(Page::Tv)
                && self.playback_buffering_for(Duration::from_secs(5))
            {
                let channel = self
                    .selected_channel
                    .and_then(|index| self.tv_channels.get(index));
                const BUFFER_SPINNER: [&str; 8] = ["◐", "◓", "◑", "◒", "◐", "◓", "◑", "◒"];
                let mut indicator = widget::column::with_capacity(3)
                    .spacing(8)
                    .align_x(Alignment::Center)
                    .push(widget::text::title1(
                        BUFFER_SPINNER[self.buffering_animation_frame % BUFFER_SPINNER.len()],
                    ))
                    .push(widget::text::title3("Buffering…"));
                if let Some(channel) = channel {
                    indicator = indicator.push(widget::text::title2(&channel.name));
                }
                let logo_panel = widget::container(indicator)
                    .padding([18, 24])
                    .width(Length::Shrink)
                    .style(|_| {
                        widget::container::Style::default()
                            .background(cosmic::iced::Background::Color(
                                cosmic::iced::Color::from_rgba(0.10, 0.12, 0.14, 0.58),
                            ))
                            .border(cosmic::iced::Border {
                                color: cosmic::iced::Color::from_rgba(0.72, 0.78, 0.84, 0.24),
                                width: 1.0,
                                radius: 16.0.into(),
                            })
                    });
                let overlay: Element<'_, Message> = widget::container(logo_panel)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill)
                    .into();
                fullscreen = fullscreen.push(overlay);
            }
            if self
                .volume_indicator_until
                .is_some_and(|deadline| Instant::now() < deadline)
            {
                let percent = (self.volume * 100.0).round() as u32;
                let filled = ((percent as usize * 16) / 100).min(16);
                let meter = format!("{}{}", "▰".repeat(filled), "▱".repeat(16 - filled));
                let indicator: Element<'_, Message> =
                    widget::container(widget::text::title3(format!(
                        "{}  {percent}%  {meter}",
                        if self.muted { "🔇" } else { "🔊" }
                    )))
                    .padding([10, 16])
                    .into();
                let overlay: Element<'_, Message> = widget::container(indicator)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .align_x(Alignment::Center)
                    .align_y(Alignment::Start)
                    .padding(24)
                    .into();
                fullscreen = fullscreen.push(overlay);
            }
            if self.overlays_visible
                && self.fullscreen_infobar_visible
                && self.playback_active
                && self.selected_channel_page == Some(Page::Tv)
            {
                let selected_channel = self
                    .selected_channel
                    .and_then(|index| self.tv_channels.get(index));
                let now = chrono::Utc::now().timestamp();
                let current_show = selected_channel.and_then(|channel| {
                    self.programme_candidates(channel)
                        .into_iter()
                        .filter_map(|index| self.programmes.get(index))
                        .filter(|programme| {
                            programme_matches_channel(programme, channel) && programme.contains(now)
                        })
                        .max_by_key(|programme| {
                            let description =
                                programme.description.as_deref().unwrap_or_default().trim();
                            let subtitle = programme.subtitle.as_deref().unwrap_or_default().trim();
                            (description.len(), subtitle.len())
                        })
                });
                let duration_label = |seconds: i64| {
                    let seconds = seconds.max(0);
                    let hours = seconds / 3600;
                    let minutes = (seconds % 3600) / 60;
                    let secs = seconds % 60;
                    if hours > 0 {
                        format!("{hours}:{minutes:02}:{secs:02}")
                    } else {
                        format!("{minutes}:{secs:02}")
                    }
                };
                let mut programme_bar = widget::column::with_capacity(2).spacing(4);
                if let Some(programme) = current_show {
                    let duration = programme.duration_seconds().max(1);
                    let elapsed = now.saturating_sub(programme.start).clamp(0, duration);
                    let remaining = programme.end.saturating_sub(now).max(0);
                    let progress = (elapsed as f32 / duration as f32).clamp(0.0, 1.0);
                    let accent: cosmic::iced::Color =
                        cosmic::theme::active().cosmic().accent_color().into();
                    let elapsed_label = if progress >= 0.12 {
                        widget::text::caption(duration_label(elapsed)).class(
                            cosmic::theme::Text::from(contrasting_text_color(
                                cosmic::iced::Color::from_rgb(0.08, 0.10, 0.12),
                            )),
                        )
                    } else {
                        widget::text::caption("")
                    };
                    let elapsed_width = if progress >= 1.0 {
                        Length::Fill
                    } else {
                        Length::FillPortion((progress * 10_000.0).round().clamp(1.0, 9_999.0) as u16)
                    };
                    let remaining_label =
                        widget::text::caption(format!("−{}", duration_label(remaining)))
                            .class(cosmic::theme::Text::from(contrasting_text_color(accent)));
                    let time_labels = widget::row::with_capacity(2)
                        .push(
                            widget::container(remaining_label)
                                .width(Length::FillPortion(
                                    ((1.0 - progress) * 10_000.0).round().clamp(1.0, 10_000.0)
                                        as u16,
                                ))
                                .align_x(Alignment::Start)
                                .padding([0, 6]),
                        )
                        .push(
                            widget::container(elapsed_label)
                                .width(elapsed_width)
                                .align_x(Alignment::End)
                                .padding([0, 6]),
                        );
                    let time_labels = time_labels
                        .align_y(Alignment::Center)
                        .width(Length::Fill)
                        .height(Length::Fixed(22.0));
                    let progress_with_times = widget::container(
                        cosmic::iced::widget::Stack::new()
                            .push(
                                widget::container(cosmic::iced::widget::progress_bar(
                                    0.0..=1.0,
                                    progress,
                                ))
                                .width(Length::Fill)
                                .height(Length::Fixed(22.0)),
                            )
                            .push(
                                widget::container(time_labels)
                                    .width(Length::Fill)
                                    .height(Length::Fixed(22.0)),
                            ),
                    )
                    .width(Length::Fill)
                    .height(Length::Fixed(22.0))
                    .style(|_| {
                        widget::container::Style::default()
                            .background(cosmic::iced::Background::Color(
                                cosmic::iced::Color::from_rgba(0.08, 0.10, 0.12, 0.42),
                            ))
                            .border(cosmic::iced::Border {
                                color: cosmic::iced::Color::from_rgba(1.0, 1.0, 1.0, 0.18),
                                width: 1.0,
                                radius: 7.0.into(),
                            })
                    });
                    programme_bar = programme_bar
                        .push(widget::text::body(&programme.title))
                        .push(progress_with_times);
                } else {
                    let idle_progress = cosmic::iced::widget::Stack::new()
                        .push(
                            widget::container(cosmic::iced::widget::progress_bar(0.0..=1.0, 0.0))
                                .width(Length::Fill)
                                .height(Length::Fixed(22.0)),
                        )
                        .push(
                            widget::container(widget::text::caption(
                                "LIVE · programme timing unavailable",
                            ))
                            .width(Length::Fill)
                            .height(Length::Fixed(22.0))
                            .center_x(Length::Fill)
                            .center_y(Length::Fill),
                        )
                        .width(Length::Fill)
                        .height(Length::Fixed(22.0));
                    programme_bar = programme_bar
                        .push(widget::text::body(
                            selected_channel
                                .map(|channel| channel.name.as_str())
                                .unwrap_or("Live TV"),
                        ))
                        .push(idle_progress);
                }
                let timeshift_controls_available = self.timeshift_controls_available();
                let mut left = widget::row::with_capacity(12);
                left = left
                    .push(playbar_tooltip(
                        widget::button::text("⏮").on_press_maybe(
                            timeshift_controls_available.then_some(Message::TimeshiftGoStart),
                        ),
                        "Jump to start of timeshift buffer",
                    ))
                    .push(playbar_tooltip(
                        widget::button::text("⏪").on_press_maybe(
                            timeshift_controls_available.then_some(Message::TimeshiftSeekBackward),
                        ),
                        "Rewind",
                    ))
                    .push(playbar_tooltip(
                        widget::button::text("⏩").on_press_maybe(
                            timeshift_controls_available.then_some(Message::TimeshiftSeekForward),
                        ),
                        "Fast-forward",
                    ))
                    .push(playbar_tooltip(
                        widget::button::text("◉").on_press_maybe(
                            timeshift_controls_available.then_some(Message::TimeshiftGoLive),
                        ),
                        "Return to live TV",
                    ));
                left = left
                    .push(playbar_tooltip(
                        widget::button::text(if self.playback_paused { "▶" } else { "Ⅱ" })
                            .on_press_maybe(
                                (self.recording_playback_active
                                    || self.playback_paused
                                    || self.timeshift_extended_is_active())
                                .then_some(Message::TogglePlaybackPause),
                            ),
                        if self.playback_paused {
                            "Resume playback"
                        } else {
                            "Pause playback"
                        },
                    ))
                    .push(playbar_tooltip(
                        widget::button::text(if self.recording_active { "■" } else { "●" })
                            .on_press(if self.recording_active {
                                Message::StopRecording
                            } else {
                                Message::StartRecording
                            }),
                        if self.recording_active {
                            "Stop recording"
                        } else {
                            "Start recording"
                        },
                    ))
                    .push(playbar_tooltip(
                        widget::button::text("⏹").on_press(Message::StopPlayback),
                        "Stop playback",
                    ))
                    .push(playbar_tooltip(
                        widget::button::text("−").on_press(Message::VolumeDown),
                        "Decrease volume",
                    ))
                    .push(playbar_tooltip(
                        widget::button::text(if self.muted { "🔊" } else { "🔇" })
                            .on_press(Message::ToggleMute),
                        if self.muted { "Unmute" } else { "Mute" },
                    ))
                    .push(playbar_tooltip(
                        widget::button::text("+").on_press(Message::VolumeUp),
                        "Increase volume",
                    ))
                    .spacing(8);
                let left = left.push(playbar_tooltip(
                    widget::button::text("▦").on_press_maybe(
                        (self.teletext_enabled && !self.teletext_visible)
                            .then_some(Message::ToggleTeletext),
                    ),
                    "Open Teletext",
                ));
                let left = left.push(playbar_tooltip(
                    widget::button::text("✂")
                        .on_press(Message::VideoAutoCropToggled(!self.video_auto_crop)),
                    if self.video_auto_crop {
                        "Crop black bars: on (click to turn off)"
                    } else {
                        "Crop black bars: off (click to turn on)"
                    },
                ));
                let left = if let Some(status) = self.timeshift_status_text() {
                    left.push(widget::text::caption(status))
                } else {
                    left
                };
                // Pin the two essential actions at the right edge. Secondary
                // controls remain accessible in a horizontal strip when space is tight.
                // Keep Info and Fullscreen pinned to the right and outside the
                // scrollable secondary controls. They must remain visible even
                // when the playbar is too narrow to show the other buttons.
                let right = widget::row::with_capacity(2)
                    .push(playbar_tooltip(
                        widget::button::text(if self.programme_info_visible {
                            "ⓘ"
                        } else {
                            "ℹ"
                        })
                        .on_press(Message::ToggleProgrammeInfo),
                        "Programme information",
                    ))
                    .push(playbar_tooltip(
                        widget::button::text("⛶").on_press(Message::ExitFullscreen),
                        "Exit fullscreen",
                    ))
                    .spacing(8)
                    .width(Length::Shrink);
                let left = widget::scrollable(left)
                    .direction(cosmic::iced::widget::scrollable::Direction::Horizontal(
                        cosmic::iced::widget::scrollable::Scrollbar::new(),
                    ))
                    .width(Length::Fill);
                let controls = widget::row::with_capacity(2)
                    .push(left)
                    .push(right)
                    .spacing(8)
                    .align_y(Alignment::Center)
                    .width(Length::Fill);
                let mut playbar = widget::column::with_capacity(3)
                    .push(programme_bar)
                    .push(controls)
                    .width(Length::Fill);
                if self.teletext_enabled && self.teletext_visible {
                    playbar = playbar.push(self.teletext_navigation_controls());
                }
                let playbar = playbar.padding([10, 14]).spacing(8);
                let glass_style = |_: &_| {
                    widget::container::Style::default()
                        .background(cosmic::iced::Background::Color(
                            cosmic::iced::Color::from_rgba(0.055, 0.075, 0.095, 0.48),
                        ))
                        .border(cosmic::iced::Border {
                            color: cosmic::iced::Color::from_rgba(1.0, 1.0, 1.0, 0.24),
                            width: 1.0,
                            radius: 14.0.into(),
                        })
                };
                let mut controls = widget::column::with_capacity(2)
                    .spacing(6)
                    .width(Length::Fill);
                controls = controls.push(playbar);
                if self.status_bar_visible {
                    let buffer_state = if !self.playback_active {
                        "Stopped"
                    } else if self.playback_paused {
                        "Paused"
                    } else if self.playback_buffering_for(Duration::from_secs(3)) {
                        "Buffering"
                    } else if self.video_frame.is_none() {
                        "Starting"
                    } else {
                        "Live"
                    };
                    let stats = self.player.as_ref().and_then(Player::playback_stats);
                    let buffer_detail = self
                        .timeshift_status_text()
                        .or_else(|| stats.as_ref().map(format_playback_buffer))
                        .unwrap_or_else(|| "Buffer: n/a".to_owned());
                    let frame_detail = stats
                        .as_ref()
                        .map(|stats| format_playback_frame_stats(stats, self.rebuffer_count))
                        .unwrap_or_else(|| self.fallback_frame_detail());
                    let status_text = self.status.clone();
                    let bitrate = self
                        .playback_bitrate
                        .clone()
                        .unwrap_or_else(|| "Unavailable".to_owned());
                    let buffer_state = buffer_state.to_owned();
                    let frame = self.buffering_animation_frame;
                    let status = widget::container(widget::responsive(move |size| {
                        status_row(
                            &status_text,
                            &buffer_state,
                            frame,
                            &bitrate,
                            &buffer_detail,
                            &frame_detail,
                            size.width,
                        )
                    }))
                    .padding([6, 12])
                    .width(Length::Fill);
                    controls = controls.push(status);
                }
                let bottom = widget::container(controls)
                    .width(Length::Fill)
                    .style(glass_style);
                // Anchor the playback bar to the actual bottom edge of the
                // fullscreen surface. Using a fill-height spacer here can leave
                // the controls floating too high when the overlay is measured
                // against the video surface.
                let overlay: Element<'_, Message> = widget::container(bottom)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .align_y(Alignment::End)
                    .padding([0, 24, 8, 24])
                    .into();
                fullscreen = fullscreen.push(overlay);
            }
            if self.overlays_visible
                && self.fullscreen_infobar_visible
                && self.programme_info_visible
                && self.video_frame.is_some()
                && self
                    .last_video_frame_at
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(3))
            {
                // Hide programme overlays while buffering/reconnecting, but keep
                // the selected channel's EPG information in the header.
                // Keep the information panel at its natural content height.
                let overlay: Element<'_, Message> =
                    widget::container(self.programme_info_overlay())
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .align_y(Alignment::End)
                        .into();
                fullscreen = fullscreen.push(overlay);
            }
            return fullscreen.into();
        }
        // Native COSMIC segmented navigation keeps the tabs visually joined,
        // with a clear active segment and consistent sizing across workspaces.
        let mut toolbar = widget::row::with_capacity(4).push(widget::text::title3("FRITZ! TV"));
        let (filter_icon, filter_tip) = match self.channel_filter {
            ChannelFilter::All => ("view-list-symbolic", "Show favourites only"),
            ChannelFilter::Favorites => {
                ("starred-symbolic", "Show channels that are not favourites")
            }
            ChannelFilter::NotFavorites => ("non-starred-symbolic", "Show all channels"),
        };
        toolbar = toolbar.push(widget::tooltip(
            widget::button::icon(widget::icon::from_name(filter_icon).size(18))
                .on_press(Message::CycleChannelFilter)
                .padding(8),
            widget::text::body(filter_tip),
            widget::tooltip::Position::Bottom,
        ));
        let page_tabs = cosmic::widget::segmented_button::horizontal(&self.page_tab_model)
            .button_height(34)
            .button_padding([12, 8, 12, 8])
            .button_spacing(6)
            .spacing(0)
            .on_activate(Message::ActivatePageTab);
        toolbar = toolbar
            .push(page_tabs)
            .width(Length::Fill)
            .spacing(12)
            .align_y(Alignment::Center);
        let toolbar: Element<'_, Message> = widget::container(
            toolbar
                .height(Length::Fixed(40.0))
                .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .height(Length::Fixed(40.0))
        .align_y(Alignment::Start)
        .into();
        let playbar: Option<Element<'_, Message>> = if self.overlays_visible
            && self.playback_active
            && (self.selected_channel_page == Some(Page::Tv) || self.recording_playback_active)
        {
            let now = chrono::Utc::now().timestamp();
            let selected_channel = self
                .selected_channel
                .and_then(|index| self.tv_channels.get(index));
            let current_show = selected_channel.and_then(|channel| {
                self.programme_candidates(channel)
                    .into_iter()
                    .filter_map(|index| self.programmes.get(index))
                    .filter(|programme| {
                        programme_matches_channel(programme, channel) && programme.contains(now)
                    })
                    .max_by_key(|programme| {
                        let description =
                            programme.description.as_deref().unwrap_or_default().trim();
                        let subtitle = programme.subtitle.as_deref().unwrap_or_default().trim();
                        (description.len(), subtitle.len())
                    })
            });
            let duration_label = |seconds: i64| {
                let seconds = seconds.max(0);
                let hours = seconds / 3600;
                let minutes = (seconds % 3600) / 60;
                let secs = seconds % 60;
                if hours > 0 {
                    format!("{hours}:{minutes:02}:{secs:02}")
                } else {
                    format!("{minutes}:{secs:02}")
                }
            };
            let clock = |timestamp: i64| {
                chrono::DateTime::from_timestamp(timestamp, 0)
                    .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                    .unwrap_or_else(|| "--:--".into())
            };
            let next_show = selected_channel.and_then(|channel| {
                self.programme_candidates(channel)
                    .into_iter()
                    .filter_map(|index| self.programmes.get(index))
                    .filter(|programme| {
                        programme_matches_channel(programme, channel) && programme.start >= now
                    })
                    .min_by_key(|programme| programme.start)
            });
            let mut programme_bar = widget::column::with_capacity(4).spacing(4);
            if let Some(programme) = current_show {
                let duration = programme.duration_seconds().max(1);
                let elapsed = now.saturating_sub(programme.start).clamp(0, duration);
                let remaining = programme.end.saturating_sub(now).max(0);
                let progress = (elapsed as f32 / duration as f32).clamp(0.0, 1.0);
                let accent: cosmic::iced::Color =
                    cosmic::theme::active().cosmic().accent_color().into();
                let elapsed_label = if progress >= 0.12 {
                    widget::text::caption(duration_label(elapsed))
                        .class(cosmic::theme::Text::from(contrasting_text_color(accent)))
                } else {
                    widget::text::caption("")
                };
                let elapsed_width = if progress >= 1.0 {
                    Length::Fill
                } else {
                    Length::FillPortion((progress * 10_000.0).round().clamp(1.0, 9_999.0) as u16)
                };
                let remaining_label =
                    widget::text::caption(format!("−{}", duration_label(remaining)))
                        .class(cosmic::theme::Text::from(contrasting_text_color(accent)));
                let time_labels = widget::row::with_capacity(2)
                    .push(
                        widget::container(remaining_label)
                            .width(Length::FillPortion(
                                ((1.0 - progress) * 10_000.0).round().clamp(1.0, 10_000.0) as u16,
                            ))
                            .align_x(Alignment::Start)
                            .padding([0, 6]),
                    )
                    .push(
                        widget::container(elapsed_label)
                            .width(elapsed_width)
                            .align_x(Alignment::End)
                            .padding([0, 6]),
                    );
                let time_labels = time_labels
                    .align_y(Alignment::Center)
                    .width(Length::Fill)
                    .height(Length::Fixed(22.0));
                let progress_with_times = widget::container(
                    cosmic::iced::widget::Stack::new()
                        .push(
                            widget::container(cosmic::iced::widget::progress_bar(
                                0.0..=1.0,
                                progress,
                            ))
                            .width(Length::Fill)
                            .height(Length::Fixed(22.0)),
                        )
                        .push(
                            widget::container(time_labels)
                                .width(Length::Fill)
                                .height(Length::Fixed(22.0)),
                        ),
                )
                .width(Length::Fill)
                .height(Length::Fixed(22.0))
                .style(|_| {
                    widget::container::Style::default()
                        .background(cosmic::iced::Background::Color(
                            cosmic::iced::Color::from_rgba(0.08, 0.10, 0.12, 0.42),
                        ))
                        .border(cosmic::iced::Border {
                            color: cosmic::iced::Color::from_rgba(1.0, 1.0, 1.0, 0.18),
                            width: 1.0,
                            radius: 7.0.into(),
                        })
                });
                programme_bar = programme_bar
                    .push(widget::text::body(&programme.title))
                    .push(progress_with_times)
                    .push(
                        widget::row::with_capacity(2)
                            .push(widget::text::caption(format!(
                                "Started {} · Ends {}",
                                clock(programme.start),
                                clock(programme.end)
                            )))
                            .push(cosmic::iced::widget::Space::new().width(Length::Fill))
                            .push(widget::text::caption(
                                next_show
                                    .map(|next| {
                                        format!(
                                            "Next: {} · starts {}",
                                            next.title,
                                            clock(next.start)
                                        )
                                    })
                                    .unwrap_or_else(|| "Next: unavailable".into()),
                            ))
                            .align_y(Alignment::Center),
                    );
            } else {
                let idle_progress = cosmic::iced::widget::Stack::new()
                    .push(
                        widget::container(cosmic::iced::widget::progress_bar(0.0..=1.0, 0.0))
                            .width(Length::Fill)
                            .height(Length::Fixed(22.0)),
                    )
                    .push(
                        widget::container(widget::text::caption(
                            "LIVE · programme timing unavailable",
                        ))
                        .width(Length::Fill)
                        .height(Length::Fixed(22.0))
                        .center_x(Length::Fill)
                        .center_y(Length::Fill),
                    )
                    .width(Length::Fill)
                    .height(Length::Fixed(22.0));
                programme_bar = programme_bar
                    .push(widget::text::body(
                        selected_channel
                            .map(|channel| channel.name.as_str())
                            .unwrap_or("Live TV"),
                    ))
                    .push(idle_progress);
                if let Some(next) = next_show {
                    programme_bar = programme_bar.push(widget::text::caption(format!(
                        "Next: {} · starts {}",
                        next.title,
                        clock(next.start)
                    )));
                }
            }
            let timeshift_controls_available = self.timeshift_controls_available();
            let mut controls = widget::row::with_capacity(12);
            controls = controls
                .push(playbar_tooltip(
                    widget::button::text("⏮").on_press_maybe(
                        timeshift_controls_available.then_some(Message::TimeshiftGoStart),
                    ),
                    "Jump to start of timeshift buffer",
                ))
                .push(playbar_tooltip(
                    widget::button::text("⏪").on_press_maybe(
                        timeshift_controls_available.then_some(Message::TimeshiftSeekBackward),
                    ),
                    "Rewind",
                ))
                .push(playbar_tooltip(
                    widget::button::text("⏩").on_press_maybe(
                        timeshift_controls_available.then_some(Message::TimeshiftSeekForward),
                    ),
                    "Fast-forward",
                ))
                .push(playbar_tooltip(
                    widget::button::text("◉").on_press_maybe(
                        timeshift_controls_available.then_some(Message::TimeshiftGoLive),
                    ),
                    "Return to live TV",
                ));
            controls = controls
                .push(playbar_tooltip(
                    widget::button::text(if self.playback_paused { "▶" } else { "Ⅱ" })
                        .on_press_maybe(
                            (self.recording_playback_active
                                || self.playback_paused
                                || self.timeshift_extended_is_active())
                            .then_some(Message::TogglePlaybackPause),
                        ),
                    if self.playback_paused {
                        "Resume playback"
                    } else {
                        "Pause playback"
                    },
                ))
                .push(playbar_tooltip(
                    widget::button::text(if self.recording_active { "■" } else { "●" }).on_press(
                        if self.recording_active {
                            Message::StopRecording
                        } else {
                            Message::StartRecording
                        },
                    ),
                    if self.recording_active {
                        "Stop recording"
                    } else {
                        "Start recording"
                    },
                ))
                .push(playbar_tooltip(
                    widget::button::text("⏹").on_press(Message::StopPlayback),
                    "Stop playback",
                ))
                .push(playbar_tooltip(
                    widget::button::text("−").on_press(Message::VolumeDown),
                    "Decrease volume",
                ))
                .push(playbar_tooltip(
                    widget::button::text(if self.muted { "🔊" } else { "🔇" })
                        .on_press(Message::ToggleMute),
                    if self.muted { "Unmute" } else { "Mute" },
                ))
                .push(playbar_tooltip(
                    widget::button::text("+").on_press(Message::VolumeUp),
                    "Increase volume",
                ));
            controls = controls.push(playbar_tooltip(
                widget::button::text("▦").on_press_maybe(
                    (self.teletext_enabled && !self.teletext_visible)
                        .then_some(Message::ToggleTeletext),
                ),
                "Open Teletext",
            ));
            controls = controls.push(playbar_tooltip(
                widget::button::text("✂")
                    .on_press(Message::VideoAutoCropToggled(!self.video_auto_crop)),
                if self.video_auto_crop {
                    "Crop black bars: on (click to turn off)"
                } else {
                    "Crop black bars: off (click to turn on)"
                },
            ));
            if let Some(status) = self.timeshift_status_text() {
                controls = controls.push(widget::text::caption(status));
            }
            // Info and fullscreen stay pinned at the right edge, in the same
            // place as in fullscreen; the other controls scroll on the left.
            let info_button = playbar_tooltip(
                widget::button::text(if self.programme_info_visible {
                    "ⓘ"
                } else {
                    "ℹ"
                })
                .on_press(Message::ToggleProgrammeInfo),
                "Programme information",
            );
            let fullscreen_button = playbar_tooltip(
                widget::button::text("⛶").on_press(Message::EnterFullscreen),
                "Enter fullscreen",
            );
            let right = widget::row::with_capacity(2)
                .push(info_button)
                .push(fullscreen_button)
                .spacing(8)
                .width(Length::Shrink);
            let left = widget::scrollable(
                controls
                    .spacing(6)
                    .align_y(Alignment::Center)
                    .width(Length::Fill),
            )
            .direction(cosmic::iced::widget::scrollable::Direction::Horizontal(
                cosmic::iced::widget::scrollable::Scrollbar::new(),
            ))
            .width(Length::Fill);
            let controls = widget::row::with_capacity(2)
                .push(left)
                .push(right)
                .spacing(8)
                .align_y(Alignment::Center)
                .width(Length::Fill);
            let channel_logo: Element<'_, Message> = selected_channel
                .and_then(|channel| channel.logo.as_ref())
                .map(|path| {
                    let handle = cosmic::iced::widget::image::Handle::from_path(path.clone());
                    widget::image(handle)
                        .width(Length::Fixed(64.0))
                        .height(Length::Fixed(64.0))
                        .into()
                })
                .unwrap_or_else(|| {
                    // Reserve the logo slot while channel artwork is loading,
                    // without showing a temporary "TV" badge or changing layout.
                    widget::container(cosmic::iced::widget::Space::new())
                        .width(Length::Fixed(64.0))
                        .height(Length::Fixed(64.0))
                        .into()
                });
            let programme_section = widget::row::with_capacity(2)
                .push(channel_logo)
                .push(widget::container(programme_bar).width(Length::Fill))
                .spacing(12)
                .align_y(Alignment::Center);
            let mut playbar = widget::column::with_capacity(3)
                .push(programme_section)
                .push(controls)
                .width(Length::Fill);
            if self.teletext_enabled && self.teletext_visible {
                playbar = playbar.push(self.teletext_navigation_controls());
            }
            let playbar = playbar.padding([8, 12]).spacing(8);
            Some(
                widget::container(playbar)
                    .width(Length::Fill)
                    .style(|_| {
                        widget::container::Style::default().background(
                            cosmic::iced::Background::Color(cosmic::iced::Color::from_rgba(
                                0.10, 0.12, 0.14, 0.62,
                            )),
                        )
                    })
                    .into(),
            )
        } else {
            None
        };
        let status: Option<Element<'_, Message>> =
            if self.overlays_visible && self.status_bar_visible {
                let buffer_state = if !self.playback_active {
                    "Stopped"
                } else if self.playback_paused {
                    "Paused"
                } else if self.playback_buffering_for(Duration::from_secs(3)) {
                    "Buffering"
                } else if self.video_frame.is_none() {
                    "Starting"
                } else {
                    "Live"
                };
                let active_player = self.player.as_ref();
                let stats = active_player.and_then(Player::playback_stats);
                // In disk-timeshift mode the useful buffer is the retained
                // transport-stream window, not the normally shallow GStreamer queues.
                let buffer_detail = self
                    .timeshift_status_text()
                    .or_else(|| stats.as_ref().map(format_playback_buffer))
                    .unwrap_or_else(|| "Buffer: n/a".to_owned());
                let frame_detail = stats
                    .as_ref()
                    .map(|stats| format_playback_frame_stats(stats, self.rebuffer_count))
                    .unwrap_or_else(|| self.fallback_frame_detail());
                let status_text = self.status.clone();
                let bitrate = self
                    .playback_bitrate
                    .clone()
                    .unwrap_or_else(|| "Unavailable".to_owned());
                let buffer_state = buffer_state.to_owned();
                let frame = self.buffering_animation_frame;
                Some(
                    widget::container(widget::responsive(move |size| {
                        status_row(
                            &status_text,
                            &buffer_state,
                            frame,
                            &bitrate,
                            &buffer_detail,
                            &frame_detail,
                            size.width,
                        )
                    }))
                    .height(Length::Shrink)
                    .padding([6, 12])
                    .width(Length::Fill)
                    .into(),
                )
            } else {
                None
            };

        let content: Element<'_, Message> = if self.page == Page::Tv {
            self.channel_page(&self.tv_channels, toolbar, playbar, status)
        } else {
            let main: Element<'_, Message> = match self.page {
                Page::Tv => unreachable!(),
                Page::Guide => self.guide_page(),
                Page::Recordings => self.recordings_page(),
                Page::Teletext => self.teletext_page(),
                Page::Equalizer => self.graphic_eq_page(),
                Page::Settings => self.settings_page(),
                Page::Log => self.log_page(),
            };
            // Keep the non-TV workspace's video surface in the same right-hand
            // viewport as Live TV: below the toolbar and beside the channel rail.
            // The current decoder frame is reused; switching tabs never restarts it.
            let video_background: Element<'_, Message> = if self.playback_active
                && (self.selected_channel_page == Some(Page::Tv) || self.recording_playback_active)
            {
                if let Some(frame) = &self.video_frame {
                    video_shader_view(frame, false, self.video_adjustments())
                } else {
                    widget::container(cosmic::iced::widget::Space::new())
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .into()
                }
            } else {
                widget::container(cosmic::iced::widget::Space::new())
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .style(|_| {
                        widget::container::Style::default().background(
                            cosmic::iced::Background::Color(cosmic::iced::Color::from_rgb(
                                0.035, 0.045, 0.055,
                            )),
                        )
                    })
                    .into()
            };
            // Keep the live picture attached to the complete tab workspace,
            // including the tab bar. Switching tabs changes only the glass
            // content above this persistent video surface.
            let right_content = widget::column::with_capacity(2)
                .push(toolbar)
                .push(
                    widget::container(main)
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .padding(12)
                        .style(|_| {
                            widget::container::Style::default().background(glass_background(0.32))
                        })
                        .align_y(Alignment::Start),
                )
                .spacing(0)
                .height(Length::Fill);
            let right_surface = cosmic::iced::widget::Stack::new()
                .push(video_background)
                .push(right_content)
                .width(Length::Fill)
                .height(Length::Fill);
            let workspace: Element<'_, Message> = widget::row::with_capacity(2)
                .push(
                    widget::container(self.channel_list(&self.tv_channels, Page::Tv))
                        .width(Length::Fixed(196.0))
                        .height(Length::Fill),
                )
                .push(
                    widget::container(right_surface)
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .padding([0, 0, 0, 12]),
                )
                .spacing(0)
                .height(Length::Fill)
                .into();
            // The common outer view container already supplies the 10px
            // page inset. Do not add a second inset here: Live TV uses that
            // same outer spacing, so every tab aligns to the same viewport.
            widget::container(workspace)
                .width(Length::Fill)
                .height(Length::Fill)
                .style(|_| widget::container::Style::default().background(glass_background(0.32)))
                .into()
        };
        let content: Element<'_, Message> = widget::container(content)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_y(Alignment::Start)
            .into();
        widget::container(content)
            .padding(10)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_y(Alignment::Start)
            .into()
    }

    fn subscription(&self) -> Subscription<Self::Message> {
        let mut subscriptions = vec![
            cosmic::iced::time::every(Duration::from_secs(30)).map(|_| Message::ReminderTick),
            cosmic::iced::time::every(Duration::from_secs(5))
                .map(|_| Message::RecordingSchedulerTick),
            cosmic::iced::time::every(Duration::from_secs(5)).map(|_| Message::EpgTick),
            cosmic::iced::keyboard::listen().filter_map(keyboard_shortcut),
        ];
        if self.playback_active && self.selected_channel_page == Some(Page::Tv) {
            subscriptions.push(cosmic::iced::event::listen_with(
                |event, _status, _window| match event {
                    cosmic::iced::Event::Mouse(
                        cosmic::iced::mouse::Event::CursorMoved { .. }
                        | cosmic::iced::mouse::Event::ButtonPressed(_)
                        | cosmic::iced::mouse::Event::WheelScrolled { .. },
                    ) => Some(Message::FullscreenActivity),
                    cosmic::iced::Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed {
                        key: cosmic::iced::keyboard::Key::Character(character),
                        ..
                    }) if character.as_str() == " " => None,
                    cosmic::iced::Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed {
                        ..
                    }) => Some(Message::FullscreenActivity),
                    _ => None,
                },
            ));
            subscriptions.push(
                cosmic::iced::time::every(Duration::from_millis(250))
                    .map(|_| Message::FullscreenIdleTick),
            );
        }
        if self.fritzbox_discovery_active {
            subscriptions.push(
                cosmic::iced::time::every(Duration::from_millis(250))
                    .map(|_| Message::FritzBoxDiscoveryTick),
            );
        }
        if self.logo_download_active {
            subscriptions.push(
                cosmic::iced::time::every(Duration::from_millis(250))
                    .map(|_| Message::ChannelLogoProgressTick),
            );
        }
        if self.playback_active && !self.playback_paused {
            // Present at the source cadence up to 30 fps. Higher-rate DVB
            // output is decoded continuously, but the UI only needs >24 fps;
            // publishing at 50/60 Hz needlessly repeats texture uploads and
            // GPU composition work without improving the specified playback.
            // The latest-frame slot naturally discards intermediate stale frames.
            let frame_interval = self
                .player
                .as_ref()
                .and_then(Player::latest_frame)
                .filter(|frame| frame.fps_n > 0 && frame.fps_d > 0)
                .map(|frame| {
                    Duration::from_nanos(
                        (1_000_000_000u64.saturating_mul(frame.fps_d as u64) / frame.fps_n as u64)
                            .clamp(33_333_333, 100_000_000),
                    )
                })
                .unwrap_or(Duration::from_millis(40));
            subscriptions
                .push(cosmic::iced::time::every(frame_interval).map(|_| Message::VideoFrameTick));
        }
        if self.playback_active || self.recording_active {
            // Housekeeping stays bounded and independent of video presentation.
            subscriptions.push(
                cosmic::iced::time::every(Duration::from_secs(1)).map(|_| Message::FrameTick),
            );
        }
        Subscription::batch(subscriptions)
    }

    fn update(&mut self, message: Message) -> Task<cosmic::Action<Message>> {
        let previous_status = self.status.clone();
        match message {
            Message::CopyStatus => {
                // Copy both visible status-bar rows in their displayed order.
                let buffer_state = if !self.playback_active {
                    "Stopped"
                } else if self.playback_paused {
                    "Paused"
                } else if self.playback_buffering_for(Duration::from_secs(3)) {
                    "Buffering"
                } else if self.video_frame.is_none() {
                    "Starting"
                } else {
                    "Live"
                };
                let stats = self.player.as_ref().and_then(Player::playback_stats);
                let buffer_detail = self
                    .timeshift_status_text()
                    .or_else(|| stats.as_ref().map(format_playback_buffer))
                    .unwrap_or_else(|| "Buffer: n/a".to_owned());
                let frame_detail = stats
                    .as_ref()
                    .map(|stats| format_playback_frame_stats(stats, self.rebuffer_count))
                    .unwrap_or_else(|| self.fallback_frame_detail());
                let bitrate = self.playback_bitrate.as_deref().unwrap_or("Unavailable");
                let contents = format!(
                    "{}  |  {}\\n{}  |  {}  |  {}",
                    self.status, bitrate, buffer_state, buffer_detail, frame_detail
                );
                return cosmic::iced::clipboard::write(contents)
                    .map(|_: ()| cosmic::Action::App(Message::Noop));
            }
            Message::CopyLatestPlaybackLog => {
                // Include every visible status-bar field plus the playback
                // events for this channel session (including rebuffer events).
                let buffer_state = if !self.playback_active {
                    "Stopped"
                } else if self.playback_paused {
                    "Paused"
                } else if self.playback_buffering_for(Duration::from_secs(3)) {
                    "Buffering"
                } else if self.video_frame.is_none() {
                    "Starting"
                } else {
                    "Live"
                };
                let stats = self.player.as_ref().and_then(Player::playback_stats);
                let buffer_detail = self
                    .timeshift_status_text()
                    .or_else(|| stats.as_ref().map(format_playback_buffer))
                    .unwrap_or_else(|| "Buffer: n/a".to_owned());
                let frame_detail = stats
                    .as_ref()
                    .map(|stats| format_playback_frame_stats(stats, self.rebuffer_count))
                    .unwrap_or_else(|| self.fallback_frame_detail());
                let bitrate = self.playback_bitrate.as_deref().unwrap_or("Unavailable");
                let start = self
                    .log_entries
                    .iter()
                    .rposition(|entry| entry.contains("Channel started:"))
                    .unwrap_or(0);
                let session_log = self.log_entries[start..].join("\n");
                let contents = format!(
                    "STATUS BAR\nStatus: {}\nState: {}\nBitrate: {}\n{}\n{}\n\nPLAYBACK LOG\n{}",
                    self.status,
                    buffer_state,
                    bitrate,
                    buffer_detail,
                    frame_detail,
                    if session_log.is_empty() {
                        "No channel log entries available."
                    } else {
                        &session_log
                    }
                );
                return cosmic::iced::clipboard::write(contents)
                    .map(|_: ()| cosmic::Action::App(Message::Noop));
            }
            Message::CopyLog => {
                let contents = self.log_entries.join("\n");
                return cosmic::iced::clipboard::write(contents)
                    .map(|_: ()| cosmic::Action::App(Message::Noop));
            }
            Message::LogFilterChanged(value) => self.log_filter = value,
            Message::LogFilterPresetSelected(value) => {
                self.log_filter = match value.as_str() {
                    "All entries" => String::new(),
                    "Playback recovery" => "Recovery|video stalled|RTP stopped|no RTP".into(),
                    "RTP and transport" => "RTP|continuity|transport|no RTP".into(),
                    "Video and decoder" => "video stalled|Watching tuner|GStreamer|decoder".into(),
                    "Errors and warnings" => "error|failed|failure|warning|timeout".into(),
                    _ => self.log_filter.clone(),
                };
            }
            Message::LogCopyLinesChanged(value) => self.log_copy_lines = value,
            Message::LogCopyMinutesChanged(value) => self.log_copy_minutes = value,
            Message::CopyLogLastLines => {
                let count = self
                    .log_copy_lines
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|count| (1..=500).contains(count));
                let Some(count) = count else {
                    self.status = "Choose between 1 and 500 log lines to copy.".into();
                    return Task::none();
                };
                let contents = log_entries_last_lines(&self.log_entries, count);
                return cosmic::iced::clipboard::write(contents)
                    .map(|_: ()| cosmic::Action::App(Message::Noop));
            }
            Message::CopyLogLastMinutes => {
                let minutes = self
                    .log_copy_minutes
                    .trim()
                    .parse::<i64>()
                    .ok()
                    .filter(|minutes| (1..=1440).contains(minutes));
                let Some(minutes) = minutes else {
                    self.status = "Choose between 1 and 1440 minutes to copy.".into();
                    return Task::none();
                };
                let cutoff = (chrono::Local::now() - chrono::Duration::minutes(minutes))
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string();
                let contents = log_entries_since(&self.log_entries, &cutoff);
                return cosmic::iced::clipboard::write(contents)
                    .map(|_: ()| cosmic::Action::App(Message::Noop));
            }
            Message::Noop => {}
            Message::ToggleOverlays => {
                self.overlays_visible = !self.overlays_visible;
                self.fullscreen_infobar_visible = self.overlays_visible;
                self.fullscreen_infobar_until = None;
                self.programme_info_visible = self.overlays_visible;
                self.programme_info_until = None;
            }
            Message::FullscreenActivity => {
                if self.overlays_visible
                    && self.playback_active
                    && self.selected_channel_page == Some(Page::Tv)
                {
                    self.fullscreen_infobar_visible = true;
                    self.fullscreen_infobar_until = Some(Instant::now() + Duration::from_secs(5));
                }
            }
            Message::FullscreenIdleTick => {
                if self.playback_active
                    && self.selected_channel_page == Some(Page::Tv)
                    && self
                        .fullscreen_infobar_until
                        .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    self.fullscreen_infobar_visible = false;
                    self.fullscreen_infobar_until = None;
                }
            }
            Message::EnterFullscreen => {
                if !self.fullscreen_video {
                    self.fullscreen_video = true;
                    self.fullscreen_infobar_visible = true;
                    self.fullscreen_infobar_until = Some(Instant::now() + Duration::from_secs(5));
                    if let Some(id) = self.core.main_window_id() {
                        return Task::batch([
                            cosmic::iced::window::set_mode(
                                id,
                                cosmic::iced::window::Mode::Fullscreen,
                            )
                            .map(|_: ()| cosmic::Action::App(Message::Noop)),
                            cosmic::iced::window::toggle_decorations(id)
                                .map(|_: ()| cosmic::Action::App(Message::Noop)),
                        ]);
                    }
                }
                return Task::none();
            }
            Message::ExitFullscreen => {
                if self.fullscreen_video {
                    self.fullscreen_video = false;
                    self.fullscreen_infobar_until = None;
                    self.fullscreen_infobar_visible = true;
                    if let Some(id) = self.core.main_window_id() {
                        return Task::batch([
                            cosmic::iced::window::set_mode(
                                id,
                                cosmic::iced::window::Mode::Windowed,
                            )
                            .map(|_: ()| cosmic::Action::App(Message::Noop)),
                            cosmic::iced::window::toggle_decorations(id)
                                .map(|_: ()| cosmic::Action::App(Message::Noop)),
                        ]);
                    }
                }
                return Task::none();
            }
            Message::ToggleFullscreen => {
                return self.update(if self.fullscreen_video {
                    Message::ExitFullscreen
                } else {
                    Message::EnterFullscreen
                });
            }
            Message::TimeshiftSeekBackward => self.seek_timeshift(-30),
            Message::TimeshiftSeekForward => self.seek_timeshift(30),
            Message::TimeshiftGoStart => self.seek_timeshift_start(),
            Message::TimeshiftGoLive => self.seek_timeshift_live(),
            Message::TogglePlaybackPause => {
                if self.playback_active
                    && !self.recording_playback_active
                    && !self.playback_paused
                    && !self.timeshift_extended_is_active()
                {
                    self.status = "Pause and rewind require extended timeshift retention. The mandatory 3-second live delay remains active.".into();
                } else if self.playback_active {
                    self.playback_paused = !self.playback_paused;
                    let pause_result = self
                        .player
                        .as_ref()
                        .map(|player| player.set_paused(self.playback_paused));
                    if let Some(Err(error)) = pause_result {
                        self.status = format!("Playback pause failed: {error}");
                        self.playback_paused = !self.playback_paused;
                    } else {
                        if self.recording_playback_active {
                            self.recording_reader_paused
                                .store(self.playback_paused, Ordering::Release);
                        }
                        self.status = if self.playback_paused {
                            if self.recording_playback_active {
                                "Recording playback paused.".into()
                            } else {
                                "Live TV paused; timeshift recording continues.".into()
                            }
                        } else if self.recording_playback_active {
                            "Recording playback resumed.".into()
                        } else if self.timeshift_extended_is_active() {
                            "Timeshift playback resumed.".into()
                        } else {
                            "Live TV resumed.".into()
                        };
                    }
                }
            }
            Message::ToggleChannelQuality => {
                if let Some(index) = self.selected_channel {
                    let channels = &self.tv_channels;
                    if channels
                        .get(index)
                        .is_some_and(|channel| channel.hd_url.is_some() && channel.sd_url.is_some())
                    {
                        self.prefer_hd = !self.prefer_hd;
                        self.status = format!(
                            "Switching to {} quality…",
                            if self.prefer_hd { "HD" } else { "SD" }
                        );
                        return self.update(Message::SelectChannel(index));
                    }
                }
            }
            Message::ToggleProgrammeInfo => {
                self.programme_info_visible = !self.programme_info_visible;
                // An explicit user request stays visible until the user hides it
                // or changes channel. Only the automatic channel-change overlay
                // uses a timeout.
                self.programme_info_until = None;
            }
            Message::ChannelStep(delta) => {
                let page = Page::Tv;
                self.page = page;
                let channels = &self.tv_channels;
                let visible: Vec<usize> = channels
                    .iter()
                    .enumerate()
                    .filter(|(_, channel)| self.channel_visible(&channel.url))
                    .map(|(index, _)| index)
                    .collect();
                if !visible.is_empty() {
                    let current = if self.selected_channel_page == Some(page) {
                        self.selected_channel
                    } else {
                        None
                    };
                    let position = current.and_then(|index| {
                        visible
                            .iter()
                            .position(|visible_index| *visible_index == index)
                    });
                    let next_position = position.map_or_else(
                        || if delta < 0 { visible.len() - 1 } else { 0 },
                        |position| {
                            (position as i32 + delta).rem_euclid(visible.len() as i32) as usize
                        },
                    );
                    return self.update(Message::SelectChannel(visible[next_position]));
                }
            }
            Message::ChannelFirst => {
                let page = Page::Tv;
                self.page = page;
                let channels = &self.tv_channels;
                if let Some(index) = channels
                    .iter()
                    .position(|channel| self.channel_visible(&channel.url))
                {
                    return self.update(Message::SelectChannel(index));
                }
            }
            Message::ChannelLast => {
                let page = Page::Tv;
                self.page = page;
                let channels = &self.tv_channels;
                if let Some(index) = channels
                    .iter()
                    .rposition(|channel| self.channel_visible(&channel.url))
                {
                    return self.update(Message::SelectChannel(index));
                }
            }
            Message::TeletextImagePrepared(sequence, handle) => {
                if self.teletext_upload_generation == sequence
                    && self.pending_teletext_frame.is_some()
                {
                    if let Some(handle) = handle {
                        return iced_runtime::image::allocate(handle).map(move |result| {
                            cosmic::Action::App(Message::TeletextImageAllocated(
                                sequence,
                                result.ok(),
                            ))
                        });
                    }
                    self.pending_teletext_frame = None;
                }
            }
            Message::TeletextImageAllocated(sequence, allocation) => {
                if self.teletext_upload_generation == sequence
                    && self.pending_teletext_frame.is_some()
                {
                    match allocation {
                        Some(allocation) => {
                            self.teletext_image = Some(allocation);
                            self.teletext_frame = self.pending_teletext_frame.take();
                        }
                        None => {
                            self.pending_teletext_frame = None;
                        }
                    }
                }
            }
            Message::ClearLog => self.log_entries.clear(),
            Message::SetAutoDeleteViewed(enabled) => {
                self.auto_delete_viewed = enabled;
                if let Err(error) = save_bool_preference("auto-delete-viewed", enabled) {
                    self.status =
                        format!("Could not save watched-recording cleanup preference: {error}");
                } else {
                    self.status = if enabled {
                        "Watched-recording cleanup preference saved; automatic deletion is not active yet.".into()
                    } else {
                        "Automatic deletion of watched recordings is disabled.".into()
                    };
                }
            }
            Message::SetAutoDeleteOlder(enabled) => {
                self.auto_delete_older = enabled;
                if let Err(error) = save_bool_preference("auto-delete-older", enabled) {
                    self.status = format!("Could not save recording retention preference: {error}");
                } else {
                    self.status = if enabled {
                        format!(
                            "Age-based cleanup preference saved ({} days); automatic deletion is not active yet.",
                            self.recording_retention_days
                        )
                    } else {
                        "Age-based automatic recording deletion is disabled.".into()
                    };
                }
            }
            Message::RecordingRetentionDaysChanged(value) => {
                if value.is_empty() || value.chars().all(|character| character.is_ascii_digit()) {
                    self.recording_retention_days = value.clone();
                    if let Ok(days) = value.parse::<u32>()
                        && (1..=3650).contains(&days)
                        && let Err(error) = save_recording_retention_days(days)
                    {
                        self.status = format!("Could not save recording retention period: {error}");
                    }
                }
            }
            Message::RecordingBitrateChanged(value) => {
                if value.is_empty()
                    || value
                        .chars()
                        .all(|character| character.is_ascii_digit() || character == '.')
                {
                    self.recording_bitrate_mbps = value.clone();
                    if let Ok(rate) = value.parse::<f64>()
                        && (0.5..=100.0).contains(&rate)
                        && let Err(error) = save_recording_bitrate_mbps(rate)
                    {
                        self.status =
                            format!("Could not save estimated recording bitrate: {error}");
                    }
                }
            }
            Message::SetKeepRecordingsForever(enabled) => {
                self.keep_recordings_forever = enabled;
                if let Err(error) = save_bool_preference("keep-recordings-forever", enabled) {
                    self.status =
                        format!("Could not save recording-list retention preference: {error}");
                } else {
                    self.status = if enabled {
                        "Completed recording files remain on disk until manually deleted.".into()
                    } else {
                        format!(
                            "The {}-day list-retention preference is saved; file cleanup is not active yet.",
                            self.recording_list_retention_days
                        )
                    };
                }
            }
            Message::RecordingListRetentionDaysChanged(value) => {
                if value.is_empty() || value.chars().all(|character| character.is_ascii_digit()) {
                    self.recording_list_retention_days = value.clone();
                    if let Ok(days) = value.parse::<u32>()
                        && (1..=3650).contains(&days)
                        && let Err(error) = save_recording_list_retention_days(days)
                    {
                        self.status =
                            format!("Could not save recordings-list retention period: {error}");
                    }
                }
            }
            Message::GraphicEqEnabledChanged(enabled) => {
                self.graphic_eq.set_enabled(enabled);
                self.page_tab_model = build_page_tab_model(self.log_tab_visible, enabled);
                if !enabled && self.page == Page::Equalizer {
                    self.page = Page::Tv;
                }
                let active_entity = self
                    .page_tab_model
                    .iter()
                    .find(|entity| self.page_tab_model.data::<Page>(*entity) == Some(&self.page));
                if let Some(active_entity) = active_entity {
                    self.page_tab_model.activate(active_entity);
                }
                if let Err(error) = save_graphic_eq_enabled(enabled) {
                    self.status = format!("Could not save equalizer state: {error}");
                }
                let result = self
                    .player
                    .as_ref()
                    .filter(|player| player.is_plugin_active())
                    .map(|player| self.graphic_eq.apply_to_player(player));
                if let Some(Err(error)) = result {
                    self.status = format!("Could not apply graphic equalizer: {error}");
                }
            }
            Message::GraphicEqPreampChanged(value) => {
                self.graphic_eq.set_preamp(value);
                if let Err(error) =
                    save_f32_preference("graphic-eq-preamp", value.clamp(-20.0, 20.0))
                {
                    self.status = format!("Could not save equalizer preamp: {error}");
                }
                let result = self
                    .player
                    .as_ref()
                    .filter(|player| player.is_plugin_active())
                    .map(|player| self.graphic_eq.apply_to_player(player));
                if let Some(Err(error)) = result {
                    self.status = format!("Could not apply graphic equalizer: {error}");
                }
            }
            Message::GraphicEqBandChanged(index, value) => {
                self.graphic_eq.set_band(index, value);
                if let Err(error) = save_f32_preference(
                    &format!("graphic-eq-band-{index}"),
                    value.clamp(-20.0, 20.0),
                ) {
                    self.status = format!("Could not save equalizer band: {error}");
                }
                let result = self
                    .player
                    .as_ref()
                    .filter(|player| player.is_plugin_active())
                    .map(|player| self.graphic_eq.apply_to_player(player));
                if let Some(Err(error)) = result {
                    self.status = format!("Could not apply graphic equalizer: {error}");
                }
            }
            Message::PlaybackEngineChanged(engine) => {
                if matches!(engine.as_str(), "GStreamer" | "VLC" | "Automatic") {
                    self.playback_engine = engine.clone();
                    if let Err(error) = save_playback_engine(&engine) {
                        self.status = format!("Could not save playback engine: {error}");
                    } else {
                        self.status = format!(
                            "Playback engine set to {engine}; it applies to the next channel or recording."
                        );
                    }
                }
            }
            Message::VideoBrightnessChanged(value) => {
                self.video_brightness = clamp_video_brightness(value);
                if let Err(error) = save_f32_preference("video-brightness", self.video_brightness) {
                    self.status = format!("Could not save brightness: {error}");
                }
            }
            Message::VideoContrastChanged(value) => {
                self.video_contrast = clamp_video_contrast(value);
                if let Err(error) = save_f32_preference("video-contrast", self.video_contrast) {
                    self.status = format!("Could not save contrast: {error}");
                }
            }
            Message::VideoGammaChanged(value) => {
                self.video_gamma = clamp_video_gamma(value);
                if let Err(error) = save_f32_preference("video-gamma", self.video_gamma) {
                    self.status = format!("Could not save gamma: {error}");
                }
            }
            Message::VideoAutoCropToggled(enabled) => {
                self.video_auto_crop = enabled;
                self.video_crop = Default::default();
                self.video_crop_tracker.reset();
                self.video_crop_sampled_at = None;
                if let Err(error) = save_bool_preference("video-auto-crop", enabled) {
                    self.status = format!("Could not save auto-crop setting: {error}");
                }
            }
            Message::VideoZoomChanged(value) => {
                self.video_zoom = clamp_video_zoom(value);
                if let Err(error) = save_f32_preference("video-zoom", self.video_zoom) {
                    self.status = format!("Could not save zoom: {error}");
                }
            }
            Message::VideoAspectRatioChanged(value) => {
                if matches!(value.as_str(), "Auto" | "4:3" | "16:9" | "Stretch") {
                    self.video_aspect_ratio = value;
                    if let Err(error) = save_video_aspect_ratio(&self.video_aspect_ratio) {
                        self.status = format!("Could not save aspect ratio: {error}");
                    }
                }
            }
            Message::TimeshiftDirectoryChanged(value) => {
                self.timeshift_directory = value;
            }
            Message::TimeshiftCapacityChanged(value) => {
                if value.is_empty() || value.chars().all(|character| character.is_ascii_digit()) {
                    self.timeshift_capacity_gib = value;
                }
            }
            Message::SetTimeshiftExtendedEnabled(enabled) => {
                self.timeshift_extended_enabled = enabled;
            }
            Message::SetTimeshiftRam(ram) => {
                self.timeshift_ram = ram;
                if ram {
                    self.timeshift_unlimited = false;
                    if self
                        .timeshift_capacity_gib
                        .parse::<u32>()
                        .is_ok_and(|gib| gib > 8)
                    {
                        self.timeshift_capacity_gib = "8".into();
                    }
                }
                self.timeshift_directory = if ram {
                    "/dev/shm/cosmic-fritz-tv-timeshift".into()
                } else {
                    load_timeshift_directory()
                };
            }
            Message::SetTimeshiftUnlimited(enabled) => {
                self.timeshift_unlimited = enabled && !self.timeshift_ram;
            }
            Message::SetTimeshiftReserve(enabled) => {
                self.timeshift_reserve_enabled = enabled;
            }
            Message::ApplyTimeshiftSettings => {
                let capacity = if self.timeshift_extended_enabled {
                    match parse_timeshift_capacity_gib(
                        &self.timeshift_capacity_gib,
                        self.timeshift_ram,
                    ) {
                        Ok(capacity) => Some(capacity),
                        Err(error) => {
                            self.status = error;
                            return Task::none();
                        }
                    }
                } else {
                    None
                };
                if let Some(capacity) = capacity
                    && !self.timeshift_ram
                    && let Err(error) = validate_timeshift_disk_capacity(
                        Path::new(self.timeshift_directory.trim()),
                        capacity,
                        self.timeshift_reserve_enabled,
                    )
                {
                    self.status = format!("Could not apply extended timeshift: {error}");
                    return Task::none();
                }

                let saved = save_timeshift_extended_enabled(self.timeshift_extended_enabled)
                    .and_then(|_| save_timeshift_ram(self.timeshift_ram))
                    .and_then(|_| save_timeshift_unlimited(false))
                    .and_then(|_| save_timeshift_reserve_enabled(self.timeshift_reserve_enabled))
                    .and_then(|_| {
                        if self.timeshift_ram {
                            Ok(())
                        } else {
                            save_timeshift_directory(&self.timeshift_directory)
                        }
                    })
                    .and_then(|_| {
                        if let Some(capacity) = capacity {
                            save_timeshift_capacity_gib(capacity)
                        } else {
                            Ok(())
                        }
                    });
                match saved {
                    Err(error) => {
                        self.status = format!("Could not save timeshift settings: {error}");
                    }
                    Ok(()) if self.playback_active => {
                        self.timeshift_extended_pending = Some(self.timeshift_extended_enabled);
                        self.status = "Timeshift settings saved. Changes will be applied safely on the next channel tune.".to_string();
                    }
                    Ok(()) => {
                        self.timeshift_extended_active = self.timeshift_extended_enabled;
                        self.timeshift_extended_runtime_active
                            .store(self.timeshift_extended_enabled, Ordering::Release);
                        self.timeshift_extended_pending = None;
                        if self.timeshift_extended_active {
                            match configure_timeshift_store(
                                &mut self.timeshift_store,
                                &self.timeshift_directory,
                                &self.timeshift_capacity_gib,
                                false,
                                self.timeshift_ram,
                                self.timeshift_reserve_enabled,
                            ) {
                                Ok(()) => {
                                    self.status = format!(
                                        "Mandatory 3-second delay and extended {} timeshift retention of {} GiB are enabled.",
                                        if self.timeshift_ram { "RAM" } else { "disk" },
                                        self.timeshift_capacity_gib
                                    );
                                }
                                Err(error) => {
                                    self.timeshift_extended_active = false;
                                    self.timeshift_extended_runtime_active
                                        .store(false, Ordering::Release);
                                    self.timeshift_extended_pending = Some(true);
                                    self.status =
                                        format!("Could not apply extended timeshift: {error}");
                                }
                            }
                        } else {
                            match configure_mandatory_fallback_timeshift_store(
                                &mut self.timeshift_store,
                            ) {
                                Ok(()) => {
                                    self.status = "Extended timeshift is disabled. Mandatory 3-second delayed playback remains active with a small bounded RAM buffer.".into();
                                }
                                Err(error) => {
                                    self.status = format!(
                                        "Could not initialise mandatory timeshift: {error}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
            Message::SetStatusBarVisible(visible) => {
                self.status_bar_visible = visible;
                if let Err(error) = save_status_bar_visible(visible) {
                    self.status = format!("Could not save status bar preference: {error}");
                }
            }
            Message::SetLogTabVisible(visible) => {
                self.log_tab_visible = visible;
                self.page_tab_model =
                    build_page_tab_model(visible, self.graphic_eq.settings().enabled);
                if !visible && self.page == Page::Log {
                    self.page = Page::Settings;
                }
                let active_entity = {
                    self.page_tab_model.iter().find(|entity| {
                        self.page_tab_model.data::<Page>(*entity) == Some(&self.page)
                    })
                };
                if let Some(entity) = active_entity {
                    self.page_tab_model.activate(entity);
                }
                if let Err(error) = save_log_tab_visible(visible) {
                    self.status = format!("Could not save Log-tab preference: {error}");
                }
            }
            Message::ActivatePageTab(entity) => {
                let Some(page) = self.page_tab_model.data::<Page>(entity).copied() else {
                    return Task::none();
                };
                self.page_tab_model.activate(entity);
                return self.update(Message::SelectPage(page));
            }
            Message::GuideSelectChannel(index) => {
                let active_entity = {
                    self.page_tab_model
                        .iter()
                        .find(|entity| self.page_tab_model.data::<Page>(*entity) == Some(&Page::Tv))
                };
                if let Some(entity) = active_entity {
                    self.page_tab_model.activate(entity);
                }
                self.page = Page::Tv;
                return self.update(Message::SelectChannel(index));
            }
            Message::SelectPage(page) => {
                let was_teletext = self.page == Page::Teletext;
                let active_entity = {
                    self.page_tab_model
                        .iter()
                        .find(|entity| self.page_tab_model.data::<Page>(*entity) == Some(&page))
                };
                if let Some(entity) = active_entity {
                    self.page_tab_model.activate(entity);
                }
                self.page = page;
                if page == Page::Teletext {
                    if !self.teletext_visible {
                        return self.update(Message::ToggleTeletext);
                    }
                } else if was_teletext && self.teletext_visible {
                    self.teletext_visible = false;
                    self.teletext_upload_generation =
                        self.teletext_upload_generation.wrapping_add(1);
                    self.teletext_frame = None;
                    self.teletext_image = None;
                    self.pending_teletext_frame = None;
                }
            }
            Message::CycleChannelFilter => {
                self.channel_filter = self.channel_filter.next();
            }
            Message::StartChannelDrag(page, index) => {
                self.drag_source = Some((page, index));
                self.drag_target = Some((page, index));
            }
            Message::HoverChannelDrop(page, index) => {
                if self
                    .drag_source
                    .is_some_and(|(source_page, _)| source_page == page)
                {
                    self.drag_target = Some((page, index));
                }
            }
            Message::DropChannel(page, target) => {
                self.drag_target = None;
                if let Some((source_page, source)) = self.drag_source.take()
                    && source_page == page
                {
                    if source == target {
                        self.page = page;
                        return Task::done(cosmic::Action::App(Message::SelectChannel(target)));
                    }
                    self.move_channel_to(page, source, target);
                }
            }
            Message::FavoriteRightPress(page, url) => {
                self.favorite_right_press = Some((page, url));
            }
            Message::FavoriteRightRelease(page, url) => {
                if let Some(url) =
                    release_favorite_right_click(&mut self.favorite_right_press, page, &url)
                {
                    self.toggle_favorite_url(&url);
                }
            }
            Message::FritzBoxAddressChanged(address) => {
                self.fritzbox_address = address;
            }
            Message::FritzBoxUsernameChanged(username) => {
                self.fritzbox_username = username;
            }
            Message::FritzBoxPasswordChanged(password) => {
                self.fritzbox_password = password;
            }
            Message::ImportFritzBox => {
                let address = self.fritzbox_address.clone();
                let username = self.fritzbox_username.clone();
                let password = self.fritzbox_password.clone();
                let clear_existing = self.clear_channels_on_import;
                self.fritzbox_password.clear();
                self.status =
                    "Connecting to FRITZ!Box and downloading HD and SD channel lists…".into();
                self.record_status();
                return cosmic::task::future(async move {
                    Message::PlaylistLoaded(
                        import_fritzbox_playlist(address, username, password, clear_existing).await,
                    )
                });
            }
            Message::ClearChannelsOnImportChanged(enabled) => {
                self.clear_channels_on_import = enabled;
                self.status = if enabled {
                    "Existing channel imports will be replaced when the next playlist import succeeds.".into()
                } else {
                    "New playlist imports will be added alongside existing channel imports.".into()
                };
            }
            Message::ClearChannelImports => {
                match clear_saved_channel_imports() {
                    Ok(()) => {
                        self.satip_tuner_ready.store(false, Ordering::Release);
                        self.satip_generation.fetch_add(1, Ordering::AcqRel);
                        if let Some(stop) = self.satip_stop.take() {
                            let _ = stop.send(());
                        }
                        if let Some(task) = self.epg_scan_task.take() {
                            task.abort();
                        }
                        if let Some(player) = &mut self.player {
                            let _ = player.stop();
                        }
                        self.tv_channels.clear();
                        self.selected_channel = None;
                        self.selected_channel_page = None;
                        self.playback_active = false;
                        self.playback_paused = false;
                        self.video_frame = None;
                        self.teletext_frame = None;
                        self.teletext_image = None;
                        self.pending_teletext_frame = None;
                        self.teletext_upload_generation =
                            self.teletext_upload_generation.wrapping_add(1);
                        self.teletext_visible = false;
                        self.programme_info_visible = false;
                        self.programme_info_until = None;
                        self.status =
                            "All imported channel sources and channels have been cleared.".into();
                    }
                    Err(error) => self.status = format!("Could not clear channel imports: {error}"),
                }
                self.record_status();
            }
            Message::AddManualFritzBox => {
                match crate::fritzbox::validate_manual_address(&self.fritzbox_address) {
                    Ok(address) => match save_fritzbox_address(&address) {
                        Ok(()) => {
                            self.fritzbox_address = address.clone();
                            self.status = format!(
                                "Saved FRITZ!Box DVB-C tuner at {address}. Import its exported M3U channel list to add channels."
                            );
                        }
                        Err(error) => {
                            self.status = format!("Could not save FRITZ!Box address: {error}")
                        }
                    },
                    Err(error) => self.status = error,
                }
            }
            Message::DiscoverFritzBox => {
                self.fritzbox_discovery_active = true;
                if let Ok(mut progress) = self.fritzbox_discovery_progress.lock() {
                    *progress = Some("Preparing SSDP multicast discovery…".into());
                }
                self.status = "Searching the LAN for a FRITZ!Box DVB-C tuner…".into();
                self.record_status();
                let progress = self.fritzbox_discovery_progress.clone();
                return cosmic::task::future(async move {
                    Message::FritzBoxDiscovered(
                        crate::fritzbox::discover_server_with_progress(progress).await,
                    )
                });
            }
            Message::FritzBoxDiscoveryTick => {
                if self.fritzbox_discovery_active
                    && let Ok(progress) = self.fritzbox_discovery_progress.lock()
                    && let Some(message) = progress.as_ref()
                {
                    self.status = message.clone();
                }
            }
            Message::FritzBoxDiscovered(result) => {
                self.fritzbox_discovery_active = false;
                if let Ok(mut progress) = self.fritzbox_discovery_progress.lock() {
                    *progress = None;
                }
                match result {
                    Ok(address) => {
                        match crate::fritzbox::validate_manual_address(&address) {
                            Ok(address) => {
                                // Update the controlled Settings field immediately and persist
                                // the discovered address for the next application launch.
                                self.fritzbox_address = address.clone();
                                let _ = save_fritzbox_address(&address);
                                self.status = format!(
                                    "Found FRITZ!Box at {address}. The Settings address field is now populated; use “Import channels + logos from FRITZ!Box” to load the channel lists."
                                );
                            }
                            Err(_) => {
                                self.status = format!(
                                    "Discovery returned {address}, but it is not a usable private LAN IPv4 address. Enter it manually below."
                                )
                            }
                        }
                    }
                    Err(error) => self.status = format!("FRITZ!Box discovery failed: {error}"),
                }
            }
            Message::ImportPlaylist => {
                let clear_existing = self.clear_channels_on_import;
                return cosmic::task::future(async move {
                    Message::PlaylistLoaded(import_playlist(clear_existing).await)
                });
            }
            Message::GuideSearchChanged(query) => {
                self.guide_search = query;
                self.guide_time_offset_hours = 0;
            }
            Message::ToggleGuideSearch => {
                self.guide_search_visible = !self.guide_search_visible;
                if !self.guide_search_visible {
                    self.guide_search.clear();
                    self.guide_time_offset_hours = 0;
                }
            }
            Message::GuideTimeChanged(offset) => {
                self.guide_time_offset_hours = offset;
            }
            Message::ImportEpg => {
                self.status = "Importing XMLTV programme guide…".into();
                self.record_status();
                return cosmic::task::future(async { Message::EpgLoaded(import_xmltv().await) });
            }
            Message::EpgLoaded(result) => match result {
                Ok(programmes) => {
                    self.programmes = programmes;
                    self.rebuild_programme_index();
                    self.status = format!(
                        "Loaded {} programme entries into the guide.",
                        self.programmes.len()
                    );
                }
                Err(error) if error == "EPG import cancelled" => {}
                Err(error) => self.status = format!("EPG import failed: {error}"),
            },
            Message::AddSeriesRecording(index) => {
                if let Some(programme) = self.programmes.get(index).cloned() {
                    self.series_rule_draft = Some(SeriesRuleDraft {
                        channel_id: programme.channel_id,
                        identity_title: programme.title.clone(),
                        search_title: programme.title,
                        weekday: "Every day".into(),
                    });
                    return self.update(Message::SelectPage(Page::Recordings));
                }
            }
            Message::EditSeriesRecording(channel_id, identity_title) => {
                if let Some(rule) = self
                    .recording_rules
                    .iter()
                    .find(|rule| rule.channel_id == channel_id && rule.title == identity_title)
                {
                    self.series_rule_draft = Some(SeriesRuleDraft {
                        channel_id: rule.channel_id.clone(),
                        identity_title: rule.title.clone(),
                        search_title: rule.search_title.clone(),
                        weekday: rule
                            .weekday
                            .map(weekday_name)
                            .unwrap_or("Every day")
                            .to_owned(),
                    });
                }
            }
            Message::SeriesRuleSearchTitleChanged(value) => {
                if let Some(draft) = self.series_rule_draft.as_mut() {
                    draft.search_title = value;
                }
            }
            Message::SeriesRuleWeekdayChanged(value) => {
                if let Some(draft) = self.series_rule_draft.as_mut() {
                    draft.weekday = value;
                }
            }
            Message::SaveSeriesRule => {
                let Some(draft) = self.series_rule_draft.clone() else {
                    return Task::none();
                };
                if draft.search_title.trim().is_empty() {
                    self.status = "Enter a search title before saving the series rule.".into();
                    return Task::none();
                }
                let weekday = weekday_from_label(&draft.weekday);
                let exists = self.recording_rules.iter().any(|rule| {
                    rule.channel_id == draft.channel_id && rule.title == draft.identity_title
                });
                let result = app_data_dir().and_then(|dir| {
                    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
                    let store =
                        Store::open(dir.join("tv.sqlite3")).map_err(|error| error.to_string())?;
                    if exists {
                        store
                            .clear_pending_series_occurrences(
                                &draft.channel_id,
                                &draft.identity_title,
                            )
                            .map_err(|error| error.to_string())?;
                        store.update_recording_rule(
                            &draft.channel_id,
                            &draft.identity_title,
                            &draft.search_title,
                            weekday,
                        )
                    } else {
                        store.add_recording_rule_with_options(
                            &draft.channel_id,
                            &draft.identity_title,
                            &draft.search_title,
                            weekday,
                        )
                    }
                    .map_err(|error| error.to_string())?;
                    store
                        .load_recording_rules()
                        .map_err(|error| error.to_string())
                });
                match result {
                    Ok(rules) => {
                        self.recording_rules = rules;
                        self.series_rule_draft = None;
                        self.last_series_schedule_scan = None;
                        self.status = format!(
                            "Series rule saved: “{}” · {}.",
                            draft.search_title.trim(),
                            draft.weekday
                        );
                    }
                    Err(error) => self.status = format!("Could not save series rule: {error}"),
                }
            }
            Message::CancelSeriesRule => self.series_rule_draft = None,
            Message::RemoveSeriesRecording(channel_id, title) => {
                let result = app_data_dir().and_then(|dir| {
                    let store =
                        Store::open(dir.join("tv.sqlite3")).map_err(|error| error.to_string())?;
                    store
                        .clear_pending_series_occurrences(&channel_id, &title)
                        .map_err(|error| error.to_string())?;
                    store
                        .remove_recording_rule(&channel_id, &title)
                        .map_err(|error| error.to_string())?;
                    store
                        .load_recording_rules()
                        .map_err(|error| error.to_string())
                });
                match result {
                    Ok(rules) => {
                        self.recording_rules = rules;
                        self.last_series_schedule_scan = None;
                        self.status = format!("Removed series rule for “{title}”.");
                    }
                    Err(error) => self.status = format!("Could not remove series rule: {error}"),
                }
            }
            Message::SetReminder(index) => {
                if let Some(programme) = self.programmes.get(index).cloned() {
                    let notify_at = programme.start.saturating_sub(300);
                    match app_data_dir().and_then(|dir| {
                        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                        let store =
                            Store::open(dir.join("tv.sqlite3")).map_err(|e| e.to_string())?;
                        store
                            .set_reminder(&programme.id, &programme.channel_id, notify_at)
                            .map_err(|e| e.to_string())
                    }) {
                        Ok(()) => {
                            self.status = format!(
                                "Reminder set for {} (5 minutes before start).",
                                programme.title
                            )
                        }
                        Err(error) => self.status = format!("Could not save reminder: {error}"),
                    }
                }
            }
            Message::EpgTick => {
                if self.playback_active
                    && self.selected_channel_page == Some(Page::Tv)
                    && self.video_frame.is_some()
                    && self
                        .last_video_frame_at
                        .is_some_and(|at| at.elapsed() < Duration::from_secs(3))
                    && let Some(channel) = self
                        .selected_channel
                        .and_then(|index| self.tv_channels.get(index))
                {
                    let now = chrono::Utc::now().timestamp();
                    let current_id = self
                        .programme_candidates(channel)
                        .iter()
                        .filter_map(|index| self.programmes.get(*index))
                        .find(|programme| {
                            programme_matches_channel(programme, channel) && programme.contains(now)
                        })
                        .map(|programme| programme.id.clone());
                    if let Some(current_id) = current_id {
                        if self
                            .last_current_programme_id
                            .as_ref()
                            .is_some_and(|previous| previous != &current_id)
                        {
                            self.programme_info_visible = true;
                            self.programme_info_until =
                                Some(Instant::now() + Duration::from_secs(15));
                        }
                        self.last_current_programme_id = Some(current_id);
                    }
                }
                if let Some(task) = self.persist_incoming_eit() {
                    return task;
                }
            }
            Message::EitPersisted(result) => {
                self.eit_persist_pending = false;
                match result {
                    Ok(programmes) => {
                        self.programmes = programmes;
                        self.rebuild_programme_index();
                    }
                    Err(error) => self.status = format!("Could not update DVB EPG data: {error}"),
                }
            }
            Message::ScheduleRecording(index, pre_roll_seconds) => {
                if pre_roll_seconds != RECORDING_PRE_ROLL_SECONDS {
                    self.status =
                        "Scheduled recordings use a 5-minute pre-roll and 10-minute post-roll."
                            .into();
                } else if let Some(programme) = self.programmes.get(index).cloned() {
                    let now = chrono::Utc::now().timestamp();
                    if programme.end <= now {
                        self.status = "This programme has already ended.".into();
                    } else if let Some(channel) = self
                        .tv_channels
                        .iter()
                        .find(|channel| programme_matches_channel(&programme, channel))
                    {
                        let raw_url = if self.prefer_hd {
                            channel.hd_url.as_deref().unwrap_or(&channel.url)
                        } else {
                            channel.sd_url.as_deref().unwrap_or(&channel.url)
                        }
                        .to_owned();
                        let supported = Url::parse(&raw_url)
                            .ok()
                            .and_then(|url| DvbCParams::from_satip_url(&url).ok().flatten())
                            .is_some();
                        if !supported {
                            self.status =
                                "Scheduled recording currently requires a DVB-C channel.".into();
                            return Task::none();
                        }
                        let job = ScheduledRecording {
                            programme_id: programme.id.clone(),
                            channel_id: programme.channel_id.clone(),
                            title: programme.title.clone(),
                            raw_url,
                            starts_at: programme.start,
                            ends_at: programme.end,
                            pre_roll_seconds: RECORDING_PRE_ROLL_SECONDS,
                            post_roll_seconds: RECORDING_POST_ROLL_SECONDS,
                            status: "pending".into(),
                            recording_path: None,
                            error: None,
                        };
                        let result = app_data_dir().and_then(|dir| {
                            std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
                            let store = Store::open(dir.join("tv.sqlite3"))
                                .map_err(|error| error.to_string())?;
                            let inserted = store
                                .schedule_recording_if_absent(&job)
                                .map_err(|error| error.to_string())?;
                            store
                                .load_scheduled_recordings()
                                .map(|jobs| (inserted, jobs))
                                .map_err(|error| error.to_string())
                        });
                        match result {
                            Ok((true, jobs)) => {
                                self.scheduled_recordings = jobs;
                                self.status = format!(
                                    "Scheduled “{}” with {}-minute pre-roll and {}-minute post-roll.",
                                    programme.title,
                                    RECORDING_PRE_ROLL_SECONDS / 60,
                                    RECORDING_POST_ROLL_SECONDS / 60
                                );
                            }
                            Ok((false, _)) => {
                                self.status = "This programme is already scheduled.".into()
                            }
                            Err(error) => {
                                self.status = format!("Could not schedule recording: {error}")
                            }
                        }
                    } else {
                        self.status =
                            "Could not match this programme to an imported channel.".into();
                    }
                }
            }
            Message::CancelScheduledRecording(programme_id) => {
                let result = app_data_dir().and_then(|dir| {
                    let store =
                        Store::open(dir.join("tv.sqlite3")).map_err(|error| error.to_string())?;
                    let cancelled = store
                        .cancel_scheduled_recording(&programme_id)
                        .map_err(|error| error.to_string())?;
                    store
                        .load_scheduled_recordings()
                        .map(|jobs| (cancelled, jobs))
                        .map_err(|error| error.to_string())
                });
                match result {
                    Ok((true, jobs)) => {
                        self.scheduled_recordings = jobs;
                        self.status = "Scheduled recording cancelled.".into();
                    }
                    Ok((false, _)) => {
                        self.status = "Only pending recordings can be cancelled.".into()
                    }
                    Err(error) => {
                        self.status = format!("Could not cancel scheduled recording: {error}")
                    }
                }
            }
            Message::RecordingSchedulerTick => {
                let now = chrono::Utc::now().timestamp();
                if let Ok(dir) = app_data_dir() {
                    let database = dir.join("tv.sqlite3");
                    if let Ok(store) = Store::open(&database) {
                        let scan_series = self
                            .last_series_schedule_scan
                            .is_none_or(|last| last.elapsed() >= Duration::from_secs(60));
                        if scan_series {
                            self.last_series_schedule_scan = Some(Instant::now());
                            let rules = store.load_recording_rules().unwrap_or_default();
                            let mut added = 0usize;
                            for programme in self
                                .programmes
                                .iter()
                                .filter(|programme| programme.end > now)
                            {
                                let Some(rule) = rules.iter().find(|rule| {
                                    recording_title_matches(&rule.search_title, &programme.title)
                                        && rule
                                            .weekday
                                            .is_none_or(|day| local_weekday(programme.start) == day)
                                        && normalize_epg_channel_name(&rule.channel_id)
                                            == normalize_epg_channel_name(&programme.channel_id)
                                }) else {
                                    continue;
                                };
                                let Some(channel) = self
                                    .tv_channels
                                    .iter()
                                    .find(|channel| programme_matches_channel(programme, channel))
                                else {
                                    continue;
                                };
                                let raw_url = if self.prefer_hd {
                                    channel.hd_url.as_deref().unwrap_or(&channel.url)
                                } else {
                                    channel.sd_url.as_deref().unwrap_or(&channel.url)
                                }
                                .to_owned();
                                let supported = Url::parse(&raw_url)
                                    .ok()
                                    .and_then(|url| DvbCParams::from_satip_url(&url).ok().flatten())
                                    .is_some();
                                if !supported {
                                    continue;
                                }
                                let job = ScheduledRecording {
                                    programme_id: programme.id.clone(),
                                    channel_id: programme.channel_id.clone(),
                                    title: programme.title.clone(),
                                    raw_url,
                                    starts_at: programme.start,
                                    ends_at: programme.end,
                                    pre_roll_seconds: RECORDING_PRE_ROLL_SECONDS,
                                    post_roll_seconds: RECORDING_POST_ROLL_SECONDS,
                                    status: "pending".into(),
                                    recording_path: None,
                                    error: None,
                                };
                                match store.schedule_series_recording_if_absent(
                                    &job,
                                    &rule.channel_id,
                                    &rule.title,
                                ) {
                                    Ok(true) => added += 1,
                                    Ok(false) => {}
                                    Err(error) => {
                                        self.status = format!(
                                            "Could not schedule series occurrence: {error}"
                                        );
                                        break;
                                    }
                                }
                            }
                            if added > 0 {
                                self.status =
                                    format!("Series rules scheduled {added} new recording(s).");
                                let _ = notify_rust::Notification::new()
                                    .summary("Series recordings scheduled")
                                    .body(&format!("{added} future programme occurrence(s) added to the recording schedule."))
                                    .appname("COSMIC FRITZ! TV").show();
                            }
                        }
                        if let Err(error) = crate::recording_scheduler::start_due(
                            database.clone(),
                            self.tuner_pools.clone(),
                            now,
                        ) {
                            self.status = format!("Recording scheduler error: {error}");
                        }
                        self.scheduled_recordings =
                            store.load_scheduled_recordings().unwrap_or_default();
                    } else if let Err(error) = Store::open(database) {
                        self.status = format!("Could not open recording schedule: {error}");
                    }
                }
            }
            Message::ReminderTick => {
                let now = chrono::Utc::now().timestamp();
                if let Ok(dir) = app_data_dir()
                    && let Ok(store) = Store::open(dir.join("tv.sqlite3"))
                    && let Ok(due) = store.due_reminders(now)
                {
                    for programme in due {
                        let summary = format!("Programme starting soon: {}", programme.title);
                        let start = chrono::DateTime::from_timestamp(programme.start, 0)
                            .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                            .unwrap_or_else(|| "soon".into());
                        let body = format!(
                            "{} · starts at {} · {}",
                            programme.channel_id,
                            start,
                            programme
                                .description
                                .as_deref()
                                .unwrap_or("Programme reminder")
                        );
                        if notify_rust::Notification::new()
                            .summary(&summary)
                            .body(&body)
                            .appname("COSMIC FRITZ! TV")
                            .show()
                            .is_ok()
                        {
                            let _ = store.mark_reminder_notified(&programme.id, now);
                        }
                    }
                }
            }
            Message::DownloadAllChannelLogos => {
                if self.logo_download_active {
                    return Task::none();
                }
                self.logo_download_active = true;
                if let Ok(mut progress) = self.logo_download_progress.lock() {
                    *progress = (0, 0);
                }
                self.status = "Preparing channel logo download…".into();
                self.record_status();
                let progress = self.logo_download_progress.clone();
                return cosmic::task::future(async move {
                    Message::ChannelLogosDownloaded(download_all_channel_logos(progress).await)
                });
            }
            Message::ChannelLogoProgressTick => {
                if let Ok(progress) = self.logo_download_progress.lock() {
                    let (done, total) = *progress;
                    self.status = format!(
                        "Downloading channel logos… {done}/{total} channels checked ({}%).",
                        done.saturating_mul(100).checked_div(total).unwrap_or(0)
                    );
                }
            }
            Message::ChannelLogosDownloaded(result) => {
                self.logo_download_active = false;
                match result {
                    Ok((tv, downloaded, total)) => {
                        let missing_logos: Vec<_> = tv
                            .iter()
                            .filter(|channel| channel.3.is_none())
                            .take(40)
                            .map(|channel| channel.0.as_str())
                            .collect();
                        if !missing_logos.is_empty() {
                            self.log_entries.push(format!(
                                "{}  FRITZ!Box logo lookup misses (first {}): {}",
                                chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                                missing_logos.len(),
                                missing_logos.join(", ")
                            ));
                        }
                        self.tv_channels = tv
                            .into_iter()
                            .map(
                                |(
                                    name,
                                    detail,
                                    url,
                                    logo,
                                    tvg_id,
                                    hd_url,
                                    sd_url,
                                    _variant_hint,
                                )| ChannelEntry {
                                    name,
                                    detail,
                                    url,
                                    logo,
                                    tvg_id,
                                    hd_url,
                                    sd_url,
                                },
                            )
                            .collect();
                        self.apply_saved_channel_order();
                        self.status = format!(
                            "Channel logo download finished: {downloaded} of {total} logos available."
                        );
                        self.record_status();
                    }
                    Err(error) => {
                        self.status = format!("Could not download channel logos: {error}")
                    }
                }
            }
            Message::SavedChannelLogosLoaded(result) => match result {
                Ok((tv, downloaded, total)) => {
                    let tv_by_url: HashMap<String, Option<String>> =
                        tv.into_iter().map(|entry| (entry.2, entry.3)).collect();
                    // Background resolution must never replace artwork already
                    // displayed from the local cache, nor clear it on a miss.
                    for channel in &mut self.tv_channels {
                        if channel.logo.is_none()
                            && let Some(Some(logo)) = tv_by_url.get(&channel.url)
                        {
                            channel.logo = Some(logo.clone());
                        }
                    }
                    if total > 0 {
                        self.status = format!(
                            "Loaded cached channel list; resolved logos for {downloaded} of {total} channels."
                        );
                    }
                }
                Err(error) => {
                    self.status = format!(
                        "Loaded cached channel list; background logo refresh failed: {error}"
                    )
                }
            },
            Message::LibraryLoaded(result) => match result {
                Ok(tv) => {
                    self.tv_channels = tv
                        .into_iter()
                        .map(
                            |(name, detail, url, logo, tvg_id, hd_url, sd_url, _variant_hint)| {
                                ChannelEntry {
                                    name,
                                    detail,
                                    url,
                                    logo,
                                    tvg_id,
                                    hd_url,
                                    sd_url,
                                }
                            },
                        )
                        .collect();
                    self.apply_saved_channel_order();
                    self.start_background_epg_scan();
                    if !self.tv_channels.is_empty() {
                        self.status = format!(
                            "Loaded {} TV channels from the local library.",
                            self.tv_channels.len()
                        );
                    }
                    return self.restore_last_channel();
                }
                Err(error) => self.status = format!("Could not load the local library: {error}"),
            },
            Message::FritzBoxAutoSyncLoaded(result) => match result {
                Ok((tv, source)) => {
                    self.tv_channels = tv
                        .into_iter()
                        .map(
                            |(name, detail, url, logo, tvg_id, hd_url, sd_url, _variant_hint)| {
                                ChannelEntry {
                                    name,
                                    detail,
                                    url,
                                    logo,
                                    tvg_id,
                                    hd_url,
                                    sd_url,
                                }
                            },
                        )
                        .collect();
                    self.apply_saved_channel_order();
                    self.start_background_epg_scan();
                    self.status = format!(
                        "Automatically synchronized {} TV channels from {}.",
                        self.tv_channels.len(),
                        source
                    );
                    self.record_status();
                    return self.restore_last_channel();
                }
                Err(error) => {
                    // Keep the last known local channel library when the box is
                    // offline or its firmware does not expose the playlist URL.
                    self.status = format!(
                        "FRITZ!Box automatic channel sync unavailable; using saved channels. {error}"
                    );
                    self.record_status();
                }
            },
            Message::PlaylistLoaded(result) => match result {
                Ok((tv, source)) => {
                    if self.clear_channels_on_import {
                        if let Some(stop) = self.satip_stop.take() {
                            let _ = stop.send(());
                        }
                        if let Some(task) = self.epg_scan_task.take() {
                            task.abort();
                        }
                        if let Some(player) = &mut self.player {
                            let _ = player.stop();
                        }
                        self.selected_channel = None;
                        self.selected_channel_page = None;
                        self.playback_active = false;
                        self.video_frame = None;
                        self.teletext_frame = None;
                        self.teletext_image = None;
                        self.teletext_visible = false;
                        self.programme_info_visible = false;
                        self.programme_info_until = None;
                    }
                    self.tv_channels = tv
                        .into_iter()
                        .map(
                            |(name, detail, url, logo, tvg_id, hd_url, sd_url, _variant_hint)| {
                                ChannelEntry {
                                    name,
                                    detail,
                                    url,
                                    logo,
                                    tvg_id,
                                    hd_url,
                                    sd_url,
                                }
                            },
                        )
                        .collect();
                    self.apply_saved_channel_order();
                    self.start_background_epg_scan();
                    self.status = format!(
                        "Imported {} TV channels from {}",
                        self.tv_channels.len(),
                        source
                    );
                }
                Err(error) if error == "Import cancelled" => {}
                Err(error) => self.status = format!("Playlist import failed: {error}"),
            },
            Message::SelectChannel(index) | Message::ReconnectChannel(_, index) => {
                if let Ok(mut cursor) = self.timeshift_cursor.lock() {
                    *cursor = None;
                }
                let reconnecting = matches!(&message, Message::ReconnectChannel(_, _));
                let teletext_was_visible = reconnecting && self.teletext_visible;
                let retained_teletext_page = self.teletext_page.clone();
                let retained_teletext_subpage = self.teletext_subpage.clone();
                let target_page = match &message {
                    Message::ReconnectChannel(page, _) => *page,
                    _ => self.page,
                };
                let remembered_url = (target_page == Page::Tv)
                    .then(|| {
                        self.tv_channels
                            .get(index)
                            .map(|channel| channel.url.as_str())
                    })
                    .flatten();
                if let Some(url) = remembered_url
                    && let Err(error) = save_last_channel(target_page, url)
                {
                    self.status = format!("Could not remember the last channel: {error}");
                }
                let selected = if target_page == Page::Tv {
                    self.tv_channels.get(index).cloned()
                } else {
                    None
                };
                if let Some(mut channel) = selected {
                    if target_page == Page::Tv && !reconnecting {
                        self.fullscreen_infobar_visible = true;
                        self.fullscreen_infobar_until =
                            Some(Instant::now() + Duration::from_secs(5));
                    }
                    if self.prefer_hd {
                        if let Some(url) = &channel.hd_url {
                            channel.url = url.clone();
                        }
                    } else if let Some(url) = &channel.sd_url {
                        channel.url = url.clone();
                    }
                    // Signal the old receiver to tear down, but do not wait for
                    // its RTSP acknowledgement before preparing the next service.
                    // A second idle tuner can carry the new stream while the old
                    // lease is released in the background. If all tuner slots are
                    // occupied, TunerPool::tune naturally waits for a slot.
                    self.satip_tuner_ready.store(false, Ordering::Release);
                    let watch_generation = self.satip_generation.fetch_add(1, Ordering::AcqRel) + 1;
                    if self.satip_task.take().is_some()
                        && let Some(stop) = self.satip_stop.take()
                    {
                        let _ = stop.send(());
                    }
                    self.selected_channel = Some(index);
                    if !reconnecting {
                        self.log_entries.push(format!(
                            "{}  Channel started: {}",
                            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                            channel.name
                        ));
                        if self.log_entries.len() > 500 {
                            self.log_entries.drain(..self.log_entries.len() - 500);
                        }
                    }
                    if !reconnecting && self.first_tune_pending {
                        self.first_tune_pending = false;
                        self.first_tune_timing = Some(FirstTuneTiming {
                            started: Instant::now(),
                            ready_at: None,
                            live_at_ready: None,
                            rtp: None,
                            timeshift: None,
                            frame: None,
                        });
                        self.log_entries.push(format!(
                            "{}  First tune: timing started for {}",
                            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                            channel.name
                        ));
                    }
                    self.playback_bitrate = None;
                    self.selected_channel_page = Some(target_page);
                    let now = chrono::Utc::now().timestamp();
                    self.last_current_programme_id = self
                        .programmes
                        .iter()
                        .find(|programme| {
                            programme_matches_channel(programme, &channel)
                                && programme.contains(now)
                        })
                        .map(|programme| programme.id.clone());
                    self.signal_bad_since = None;
                    self.signal_good_since = None;
                    self.last_video_frame_at = Some(Instant::now());
                    self.last_video_decode_progress_at = Some(Instant::now());
                    if !reconnecting {
                        self.rebuffer_count = 0;
                    }
                    self.rebuffering_active = false;
                    self.last_video_decoded_frames = 0;
                    self.last_recovery_attempt = None;
                    if !reconnecting {
                        self.playlist_restart_attempts = 0;
                        self.playlist_restart_started_at = None;
                    }
                    if let Ok(mut quality) = self.satip_quality.lock() {
                        *quality = None;
                    }
                    // Reconnects after a live-stream hiccup must not resurrect
                    // the programme-info overlay that FrameTick dismissed.
                    self.programme_info_visible = !reconnecting;
                    self.programme_info_until = if reconnecting {
                        None
                    } else {
                        Some(Instant::now() + Duration::from_secs(10))
                    };
                    // Keep the last published live-TV frame during same-channel
                    // recovery. The renderer can continue showing it while the
                    // pipeline reacquires video, avoiding a blank flash. Normal
                    // channel changes still clear the old channel's picture.
                    if !reconnecting {
                        self.video_frame = None;
                    }
                    self.teletext_frame = None;
                    self.teletext_image = None;
                    self.pending_teletext_frame = None;
                    self.teletext_visible = teletext_was_visible;
                    self.teletext_page = if reconnecting {
                        retained_teletext_page.clone()
                    } else {
                        "100".into()
                    };
                    self.teletext_subpage = if reconnecting {
                        retained_teletext_subpage.clone()
                    } else {
                        String::new()
                    };
                    self.status = format!("Opening {}…", channel.name);
                    if let Ok(url) = Url::parse(&channel.url)
                        && url.scheme().eq_ignore_ascii_case("rtsp")
                    {
                        self.log_entries.push(format!(
                            "{}  RTSP request: {}",
                            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                            url
                        ));
                        if self.log_entries.len() > 500 {
                            self.log_entries.drain(..self.log_entries.len() - 500);
                        }
                    }
                    if let Ok(mut slot) = self.satip_progress.lock() {
                        *slot = None;
                    }
                    if let Ok(mut slot) = self.satip_bitrate.lock() {
                        *slot = None;
                    }
                    self.playback_bitrate = None;
                    if let Ok(mut slot) = self.satip_error.lock() {
                        *slot = None;
                    }
                    let parsed_url = Url::parse(&channel.url).ok();
                    self.satip_engine_failed = false;
                    self.satip_started_at = parsed_url
                        .as_ref()
                        .filter(|url| url.scheme().eq_ignore_ascii_case("rtsp"))
                        .map(|_| Instant::now());
                    let satip_params = parsed_url
                        .as_ref()
                        .map(DvbCParams::from_satip_url)
                        .transpose();
                    let timeshift_bitrate = self.current_timeshift_bitrate();
                    let timeshift_bitrate_bps = Arc::new(AtomicU64::new(timeshift_bitrate));
                    if let Some(player) = &mut self.player {
                        // A fresh SETUP/PLAY pair is deliberately used for every
                        // service change. Reusing an RTSP session while replacing
                        // the MPEG-TS decoder graph caused intermittent stale-stream
                        // frames and failed channel changes on the FRITZ!Box.
                        match satip_params {
                            Ok(Some(Some(params))) => {
                                // Every tune owns a distinct RTSP session and
                                // releases it cleanly before the next service starts.
                                if !reconnecting
                                    && let Some(enabled) = self.timeshift_extended_pending.take()
                                {
                                    self.timeshift_extended_active = enabled;
                                    self.timeshift_extended_runtime_active
                                        .store(enabled, Ordering::Release);
                                }
                                let timeshift_configuration =
                                    if reconnecting && self.timeshift_store.is_some() {
                                        // A transport reconnect is not a new channel
                                        // tune. Preserve the active store and its history,
                                        // even if the user has staged new settings.
                                        Ok(())
                                    } else if self.timeshift_extended_active {
                                        configure_timeshift_store(
                                            &mut self.timeshift_store,
                                            &self.timeshift_directory,
                                            &self.timeshift_capacity_gib,
                                            false,
                                            self.timeshift_ram,
                                            self.timeshift_reserve_enabled,
                                        )
                                    } else {
                                        configure_mandatory_fallback_timeshift_store(
                                            &mut self.timeshift_store,
                                        )
                                    };
                                if let Err(error) = timeshift_configuration {
                                    // The configured capacity is optional extended
                                    // retention. Never let its free-space validation
                                    // disable the mandatory delayed-playback path.
                                    self.timeshift_extended_active = false;
                                    self.timeshift_extended_runtime_active
                                        .store(false, Ordering::Release);
                                    self.timeshift_extended_pending = Some(true);
                                    self.status = format!(
                                        "Extended timeshift capacity unavailable ({error}); using the bounded mandatory buffer in RAM."
                                    );
                                    if (self.timeshift_store.is_none() || !reconnecting)
                                        && let Err(fallback_error) =
                                            configure_mandatory_fallback_timeshift_store(
                                                &mut self.timeshift_store,
                                            )
                                    {
                                        self.timeshift_store = None;
                                        self.status = format!(
                                            "Mandatory timeshift fallback unavailable: {fallback_error}"
                                        );
                                    }
                                } else if !reconnecting {
                                    self.timeshift_extended_runtime_active
                                        .store(self.timeshift_extended_active, Ordering::Release);
                                }
                                let mut timeshift_store = self.timeshift_store.clone();
                                let mut writer_error = None;
                                let mut timeshift_writer =
                                    timeshift_store.as_ref().and_then(|store| {
                                        let writer = if reconnecting {
                                            TimeshiftWriter::spawn_preserving_history(
                                                store.clone(),
                                                8192,
                                            )
                                        } else {
                                            TimeshiftWriter::spawn(store.clone(), 8192)
                                        };
                                        match writer {
                                            Ok(writer) => Some(writer),
                                            Err(error) => {
                                                writer_error = Some(error.to_string());
                                                None
                                            }
                                        }
                                    });
                                if timeshift_writer.is_none() && self.timeshift_extended_active {
                                    // Extended retention is optional. If its writer
                                    // cannot start, retry the mandatory delayed path
                                    // with the small bounded RAM store.
                                    self.timeshift_extended_active = false;
                                    self.timeshift_extended_runtime_active
                                        .store(false, Ordering::Release);
                                    self.timeshift_extended_pending = Some(true);
                                    match configure_mandatory_fallback_timeshift_store(
                                        &mut self.timeshift_store,
                                    ) {
                                        Ok(()) => {
                                            timeshift_store = self.timeshift_store.clone();
                                            let fallback_store = timeshift_store.clone();
                                            let writer_result = fallback_store
                                                .as_ref()
                                                .ok_or_else(|| {
                                                    "mandatory fallback store is missing".to_owned()
                                                })
                                                .and_then(|store| {
                                                    TimeshiftWriter::spawn(store.clone(), 8192)
                                                        .map_err(|error| error.to_string())
                                                });
                                            match writer_result {
                                                Ok(writer) => {
                                                    timeshift_writer = Some(writer);
                                                    self.timeshift_extended_runtime_active
                                                        .store(false, Ordering::Release);
                                                    self.status = format!(
                                                        "Extended timeshift writer unavailable ({}); continuing with mandatory delayed playback in RAM.",
                                                        writer_error
                                                            .as_deref()
                                                            .unwrap_or("unknown error")
                                                    );
                                                }
                                                Err(error) => {
                                                    self.status = format!(
                                                        "Extended timeshift writer unavailable ({}); mandatory RAM writer also failed: {error}",
                                                        writer_error
                                                            .as_deref()
                                                            .unwrap_or("unknown error")
                                                    );
                                                }
                                            }
                                        }
                                        Err(error) => {
                                            self.timeshift_store = None;
                                            timeshift_store = None;
                                            self.status = format!(
                                                "Extended timeshift writer unavailable ({}); mandatory RAM buffer could not be configured: {error}",
                                                writer_error.as_deref().unwrap_or("unknown error")
                                            );
                                        }
                                    }
                                } else if timeshift_writer.is_none() {
                                    self.status = format!(
                                        "Mandatory timeshift writer unavailable; DVB-C playback cannot start: {}",
                                        writer_error.as_deref().unwrap_or("unknown error")
                                    );
                                }
                                // DVB-C always uses the delayed MPEG-TS timeshift path.
                                // Never silently fall back to direct RTP playback.
                                if timeshift_store.is_none() || timeshift_writer.is_none() {
                                    self.playback_active = false;
                                    self.status = "Mandatory timeshift is unavailable; direct live playback is disabled.".into();
                                } else {
                                    let start_result = if self.playback_engine == "VLC" {
                                        match timeshift_store.as_ref() {
                                            Some(store) => {
                                                TimeshiftCursor::at_oldest(store.clone())
                                                    .map_err(|error| {
                                                        fritz_tv_playback::PlaybackError::Stream(
                                                            error.to_string(),
                                                        )
                                                    })
                                                    .and_then(|cursor| {
                                                        player.play_timeshift_vlc(
                                                            cursor,
                                                            timeshift_bitrate_bps.clone(),
                                                        )
                                                    })
                                            }
                                            None => Err(fritz_tv_playback::PlaybackError::Stream(
                                                "Mandatory timeshift store is unavailable.".into(),
                                            )),
                                        }
                                    } else {
                                        match timeshift_store.as_ref() {
                                            Some(store) => {
                                                TimeshiftCursor::at_oldest(store.clone())
                                                    .map_err(|error| {
                                                        fritz_tv_playback::PlaybackError::Stream(
                                                            error.to_string(),
                                                        )
                                                    })
                                                    .and_then(|cursor| {
                                                        player.play_timeshift_gstreamer(
                                                            cursor,
                                                            timeshift_bitrate_bps.clone(),
                                                        )
                                                    })
                                            }
                                            None => Err(fritz_tv_playback::PlaybackError::Stream(
                                                "Mandatory timeshift store is unavailable.".into(),
                                            )),
                                        }
                                    };
                                    match start_result {
                                        Ok(())
                                            if timeshift_store.is_some()
                                                && timeshift_writer.is_some() =>
                                        {
                                            player.set_volume(self.volume);
                                            if player.is_plugin_active() {
                                                let _ = self.graphic_eq.apply_to_player(player);
                                            }
                                            player.set_muted(self.muted);
                                            if self.teletext_visible {
                                                player.set_teletext_page(
                                                    self.teletext_page
                                                        .parse::<u16>()
                                                        .unwrap_or(100),
                                                );
                                                player.set_teletext_subpage(
                                                    self.teletext_subpage
                                                        .trim()
                                                        .parse::<i32>()
                                                        .unwrap_or(-1),
                                                );
                                                player.set_teletext_transparent(
                                                    self.teletext_transparent,
                                                );
                                            }
                                            let url = parsed_url.expect("parsed SAT>IP URL exists");
                                            let host =
                                                url.host_str().unwrap_or_default().to_owned();
                                            let port = url.port().unwrap_or(554);
                                            let error_slot = self.satip_error.clone();
                                            let progress = self.satip_progress.clone();
                                            let bitrate = self.satip_bitrate.clone();
                                            let signal_quality = self.satip_quality.clone();
                                            let rtp_activity = self.satip_rtp_activity.clone();
                                            let watch_ready = self.satip_tuner_ready.clone();
                                            let generation_counter = self.satip_generation.clone();
                                            if let Ok(mut activity) = rtp_activity.lock() {
                                                *activity = None;
                                            }
                                            let satip_log = self.satip_log.clone();
                                            let eit_queue = self.eit_queue.clone();
                                            let tuner_pools = self.tuner_pools.clone();
                                            let channel_names: HashMap<String, String> =
                                                unique_epg_channel_names(&self.tv_channels);
                                            if let Ok(mut slot) = progress.lock() {
                                                *slot = Some("Connecting to DVB-C tuner…".into());
                                            }
                                            let (stop_sender, stop_receiver) = oneshot::channel();
                                            self.satip_stop = Some(stop_sender);
                                            let timeshift_cursor = self.timeshift_cursor.clone();
                                            let timeshift_extended_runtime_active =
                                                self.timeshift_extended_runtime_active.clone();
                                            let timeshift_bitrate_bps =
                                                timeshift_bitrate_bps.clone();
                                            self.satip_task = Some(tokio::spawn(async move {
                                                let result = run_satip_stream(
                                                    host,
                                                    port,
                                                    params,
                                                    stop_receiver,
                                                    channel_names,
                                                    eit_queue,
                                                    progress,
                                                    bitrate,
                                                    timeshift_bitrate_bps,
                                                    satip_log,
                                                    tuner_pools,
                                                    signal_quality,
                                                    rtp_activity,
                                                    watch_ready,
                                                    generation_counter,
                                                    watch_generation,
                                                    timeshift_writer,
                                                    timeshift_store,
                                                    timeshift_cursor,
                                                    timeshift_extended_runtime_active,
                                                )
                                                .await;
                                                if let Err(error) = result
                                                    && let Ok(mut slot) = error_slot.lock()
                                                {
                                                    *slot = Some(error);
                                                }
                                            }));
                                            self.playback_active = true;
                                        }
                                        Ok(_) => {
                                            self.playback_active = false;
                                            self.status = "Mandatory timeshift is unavailable; direct live playback is disabled.".into();
                                        }
                                        Err(error) => {
                                            // Keep the SAT>IP watchdog running even when the
                                            // playback engine fails before the RTP receiver is
                                            // started. Otherwise playback_active=false suppresses
                                            // FrameTick and this channel can never recover itself.
                                            let is_satip = parsed_url.as_ref().is_some_and(|url| {
                                                url.scheme().eq_ignore_ascii_case("rtsp")
                                            });
                                            self.playback_active = is_satip;
                                            self.status =
                                                format!("Could not start DVB-C playback: {error}");
                                            if is_satip {
                                                self.last_video_decode_progress_at =
                                                    Some(Instant::now() - Duration::from_secs(8));
                                                self.log_entries.push(format!(
                                                "{}  DVB-C playback startup failed; automatic recovery is pending.",
                                                chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                                            ));
                                            }
                                        }
                                    }
                                }
                            }
                            Ok(Some(None)) | Ok(None) => {
                                let mut use_vlc =
                                    matches!(self.playback_engine.as_str(), "VLC" | "Automatic");
                                let mut result = if use_vlc {
                                    player.play_uri_vlc(&channel.url)
                                } else {
                                    player.play_uri(&channel.url)
                                };
                                // Automatic means the best available engine, not
                                // a hard dependency on libVLC being installed.
                                if result.is_err() && self.playback_engine == "Automatic" {
                                    use_vlc = false;
                                    result = player.play_uri(&channel.url);
                                }
                                match result {
                                    Ok(()) => {
                                        player.set_volume(self.volume);
                                        if use_vlc {
                                            let _ = self.graphic_eq.apply_to_player(player);
                                        }
                                        player.set_muted(self.muted);
                                        self.playback_active = true;
                                        self.playlist_restart_started_at =
                                            reconnecting.then(Instant::now);
                                        self.status = format!(
                                            "{} playback started with {}.",
                                            channel.name,
                                            if use_vlc { "VLC" } else { "GStreamer" }
                                        );
                                    }
                                    Err(error) => {
                                        let is_satip = parsed_url.as_ref().is_some_and(|url| {
                                            url.scheme().eq_ignore_ascii_case("rtsp")
                                        });
                                        let recoverable_playlist =
                                            target_page == Page::Tv && !is_satip;
                                        self.playback_active = recoverable_playlist;
                                        if recoverable_playlist {
                                            self.last_recovery_attempt = Some(Instant::now());
                                        }
                                        self.playlist_restart_started_at = None;
                                        self.status =
                                            format!("Could not play {}: {error}", channel.name);
                                    }
                                }
                            }
                            Err(error) => {
                                self.playback_active = false;
                                self.status = format!("Invalid DVB-C tuning URL: {error}");
                            }
                        }
                    } else {
                        self.playback_active = false;
                        self.status = "GStreamer is unavailable. Install the GStreamer runtime packages to play streams.".into();
                    }
                }
            }
            Message::StartRecording => {
                if self.recording_active {
                    self.status = "A recording is already active.".into();
                } else if !self.satip_tuner_ready.load(Ordering::Acquire) {
                    self.status =
                        "Wait until the live DVB-C stream has acquired its tuner before recording."
                            .into();
                } else if let (Some(index), Some(Page::Tv)) =
                    (self.selected_channel, self.selected_channel_page)
                {
                    if let Some(channel) = self.tv_channels.get(index) {
                        let raw_url = if self.prefer_hd {
                            channel.hd_url.as_deref().unwrap_or(&channel.url)
                        } else {
                            channel.sd_url.as_deref().unwrap_or(&channel.url)
                        }
                        .to_owned();
                        let title = channel.name.clone();
                        let (stop, receiver) = oneshot::channel();
                        let pools = self.tuner_pools.clone();
                        let status = self.recording_status.clone();
                        let current_path = self.recording_current_path.clone();
                        let growing = self.recording_growing.clone();
                        if let Ok(mut value) = status.lock() {
                            *value = format!("Starting recording: {title}");
                        }
                        if let Ok(mut path) = current_path.lock() {
                            *path = None;
                        }
                        growing.store(false, Ordering::Release);
                        self.recording_stop = Some(stop);
                        self.recording_active = true;
                        self.recording_task = Some(tokio::spawn(async move {
                            let result = crate::recording::record(
                                raw_url,
                                title,
                                pools,
                                receiver,
                                status.clone(),
                                current_path,
                                growing.clone(),
                            )
                            .await;
                            growing.store(false, Ordering::Release);
                            if let Ok(mut value) = status.lock() {
                                *value = match result {
                                    Ok(path) => format!("Recording saved: {}", path.display()),
                                    Err(error) => format!("Recording stopped: {error}"),
                                };
                            }
                        }));
                        self.status = "Recording started on a separate DVB-C tuner.".into();
                    } else {
                        self.status = "Select a TV channel before recording.".into();
                    }
                } else {
                    self.status = "Select a DVB-C TV channel before recording.".into();
                }
            }
            Message::PlayRecording(filename) => {
                if self.playback_active && !self.recording_playback_active {
                    let resume_channel = if self.selected_channel_page == Some(Page::Tv) {
                        self.selected_channel
                    } else {
                        None
                    };
                    let _ = self.update(Message::StopPlayback);
                    self.recording_return_channel = resume_channel;
                } else if self.recording_playback_active {
                    self.stop_recording_playback();
                }
                let path = match crate::recording::recording_path(&filename) {
                    Ok(path) => path,
                    Err(error) => {
                        self.status = format!("Could not open recording: {error}");
                        return Task::none();
                    }
                };
                let bitrate = self
                    .recording_bitrate_mbps
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|rate| (0.5..=100.0).contains(rate))
                    .map(|rate| (rate * 1_000_000.0) as u64)
                    .unwrap_or(8_000_000);
                let cursor = match RecordingCursor::open(&path, bitrate) {
                    Ok(cursor) => cursor,
                    Err(error) => {
                        self.status = format!("Could not read recording: {error}");
                        return Task::none();
                    }
                };
                let is_active_capture = self
                    .recording_current_path
                    .lock()
                    .ok()
                    .and_then(|path| {
                        path.as_ref()
                            .and_then(|path| path.file_name())
                            .and_then(|name| name.to_str())
                            .map(|name| name == filename.as_str())
                    })
                    .unwrap_or(false)
                    && self.recording_growing.load(Ordering::Acquire);
                if self.player.is_none() {
                    self.player = Player::new().ok();
                }
                let Some(player) = self.player.as_mut() else {
                    self.status = "Could not initialise the playback facade.".into();
                    return Task::none();
                };
                let player_cursor = match cursor.try_clone() {
                    Ok(cursor) => cursor,
                    Err(error) => {
                        self.status = format!("Could not clone recording cursor: {error}");
                        return Task::none();
                    }
                };
                let growing = if is_active_capture {
                    self.recording_growing.clone()
                } else {
                    Arc::new(AtomicBool::new(false))
                };
                let paused = Arc::new(AtomicBool::new(false));
                let start_result = if self.playback_engine == "VLC" {
                    player.play_recording_vlc(player_cursor, growing.clone(), paused.clone())
                } else {
                    player.play_recording_gstreamer(player_cursor, growing.clone(), paused.clone())
                };
                if let Err(error) = start_result {
                    self.status = format!("Could not start recording playback: {error}");
                    return Task::none();
                }
                player.set_volume(self.volume);
                if player.is_plugin_active() {
                    let _ = self.graphic_eq.apply_to_player(player);
                }
                player.set_muted(self.muted);
                self.recording_playback_cursor = Arc::new(Mutex::new(Some(cursor)));
                self.recording_playback_growing = growing;
                self.recording_reader_paused = paused;
                self.recording_playback_filename = Some(filename.clone());
                self.recording_playback_active = true;
                self.playback_active = true;
                self.playback_paused = false;
                self.selected_channel = None;
                self.selected_channel_page = None;
                self.video_frame = None;
                self.last_video_frame_at = None;
                self.last_video_decode_progress_at = None;
                self.last_video_decoded_frames = 0;
                self.teletext_frame = None;
                self.teletext_visible = false;
                self.page = Page::Recordings;
                self.status = format!(
                    "Playing recording with {}: {filename}",
                    if self.playback_engine == "VLC" {
                        "VLC"
                    } else {
                        "GStreamer"
                    }
                );
            }
            Message::StopRecordingPlayback => {
                let resume_channel = self.recording_return_channel.take();
                self.stop_recording_playback();
                if let Some(index) = resume_channel.filter(|index| *index < self.tv_channels.len())
                {
                    self.page = Page::Tv;
                    return self.update(Message::SelectChannel(index));
                }
                self.status = "Recording playback stopped.".into();
            }
            Message::SeekRecording(seconds) => self.seek_recording(seconds),
            Message::RecordingGoLive => self.recording_go_live(),
            Message::DeleteRecording(filename) => {
                let active_capture = self.recording_active
                    && self
                        .recording_current_path
                        .lock()
                        .ok()
                        .and_then(|path| {
                            path.as_ref()
                                .and_then(|path| path.file_name())
                                .and_then(|name| name.to_str())
                                .map(|name| name == filename.as_str())
                        })
                        .unwrap_or(false);
                if active_capture {
                    self.status = "An active recording cannot be deleted.".into();
                } else {
                    let was_playing =
                        self.recording_playback_filename.as_deref() == Some(filename.as_str());
                    let resume_channel = if was_playing {
                        self.recording_return_channel.take()
                    } else {
                        None
                    };
                    if was_playing {
                        self.stop_recording_playback();
                    }
                    match crate::recording::delete_recording(&filename) {
                        Ok(()) => {
                            if self.recording_editing.as_deref() == Some(filename.as_str()) {
                                self.recording_editing = None;
                                self.recording_edit_title.clear();
                            }
                            self.status = format!("Deleted recording {filename}.");
                        }
                        Err(error) => self.status = format!("Could not delete recording: {error}"),
                    }
                    if let Some(index) =
                        resume_channel.filter(|index| *index < self.tv_channels.len())
                    {
                        self.page = Page::Tv;
                        return self.update(Message::SelectChannel(index));
                    }
                }
            }
            Message::EditRecording(filename) => {
                self.recording_edit_title =
                    filename.strip_suffix(".ts").unwrap_or(&filename).to_owned();
                self.recording_editing = Some(filename);
            }
            Message::RecordingEditTitleChanged(value) => self.recording_edit_title = value,
            Message::CancelRecordingEdit => {
                self.recording_editing = None;
                self.recording_edit_title.clear();
            }
            Message::SaveRecordingTitle => {
                if let Some(filename) = self.recording_editing.clone() {
                    match crate::recording::rename_recording(&filename, &self.recording_edit_title)
                    {
                        Ok(new_filename) => {
                            self.recording_editing = None;
                            self.recording_edit_title.clear();
                            self.status = format!("Recording renamed to {new_filename}.");
                        }
                        Err(error) => self.status = format!("Could not rename recording: {error}"),
                    }
                }
            }
            Message::StopRecording => {
                if let Some(stop) = self.recording_stop.take() {
                    let _ = stop.send(());
                    self.status =
                        "Stopping recording and finalizing the transport-stream file…".into();
                    if let Ok(mut value) = self.recording_status.lock() {
                        *value = "Stopping and finalizing recording…".into();
                    }
                }
            }
            Message::StopPlayback => {
                self.recording_return_channel = None;
                self.stop_recording_playback();
                if let Ok(mut cursor) = self.timeshift_cursor.lock() {
                    *cursor = None;
                }
                self.satip_tuner_ready.store(false, Ordering::Release);
                self.satip_generation.fetch_add(1, Ordering::AcqRel);
                self.signal_bad_since = None;
                self.signal_good_since = None;
                if let Ok(mut quality) = self.satip_quality.lock() {
                    *quality = None;
                }
                if let Ok(mut slot) = self.satip_progress.lock() {
                    *slot = None;
                }
                if let Ok(mut slot) = self.satip_bitrate.lock() {
                    *slot = None;
                }
                if let Ok(mut slot) = self.satip_error.lock() {
                    *slot = None;
                }
                if let Some(stop) = self.satip_stop.take() {
                    let _ = stop.send(());
                }
                if let Some(player) = &mut self.player {
                    let _ = player.stop();
                }
                self.selected_channel = None;
                self.selected_channel_page = None;
                self.playback_active = false;
                self.playback_bitrate = None;
                self.video_frame = None;
                self.teletext_frame = None;
                self.teletext_image = None;
                self.pending_teletext_frame = None;
                self.teletext_visible = false;
                self.status = "Playback stopped.".into();
            }
            Message::ToggleMute => {
                self.muted = !self.muted;
                if let Some(player) = &self.player {
                    player.set_muted(self.muted);
                }
                self.status = if self.muted {
                    "Audio muted.".into()
                } else {
                    "Audio unmuted.".into()
                };
            }
            Message::VolumeDown => {
                self.volume = (self.volume - 0.05).max(0.0);
                if let Some(player) = &self.player {
                    player.set_volume(self.volume);
                }
                self.volume_indicator_until = Some(Instant::now() + Duration::from_secs(2));
                self.status = format!("Volume: {}%", (self.volume * 100.0).round() as u32);
            }
            Message::VolumeUp => {
                self.volume = (self.volume + 0.05).min(1.0);
                if let Some(player) = &self.player {
                    player.set_volume(self.volume);
                }
                self.volume_indicator_until = Some(Instant::now() + Duration::from_secs(2));
                self.status = format!("Volume: {}%", (self.volume * 100.0).round() as u32);
            }
            Message::SetTeletextEnabled(enabled) => {
                self.teletext_enabled = enabled;
                if !enabled {
                    self.teletext_visible = false;
                }
                if let Err(error) = save_teletext_enabled(enabled) {
                    self.status = format!("Could not save Teletext preference: {error}");
                } else {
                    self.status = if enabled {
                        "Teletext controls enabled.".into()
                    } else {
                        "Teletext controls hidden.".into()
                    };
                }
            }
            Message::ToggleTeletext => {
                if !self.teletext_enabled {
                    return Task::none();
                }
                let is_satip = self
                    .selected_channel
                    .and_then(|index| self.tv_channels.get(index))
                    .and_then(|channel| Url::parse(&channel.url).ok())
                    .is_some_and(|url| url.scheme().eq_ignore_ascii_case("rtsp"));
                if !is_satip {
                    self.status = "DVB Teletext is available on DVB-C channels.".into();
                } else {
                    self.teletext_visible = !self.teletext_visible;
                    if let Some(player) = &self.player
                        && self.teletext_visible
                    {
                        player.set_teletext_page(self.teletext_page.parse::<u16>().unwrap_or(100));
                        let subpage = self.teletext_subpage.trim().parse::<i32>().unwrap_or(-1);
                        player.set_teletext_subpage(subpage);
                        player.set_teletext_transparent(self.teletext_transparent);
                    }
                    self.status = if self.teletext_visible {
                        if self.player.as_ref().is_some_and(Player::is_plugin_active) {
                            "Teletext view enabled. Use the page navigation controls.".into()
                        } else {
                            "Teletext view enabled. Waiting for the broadcast page; use page and subpage controls to navigate.".into()
                        }
                    } else {
                        "Live TV view restored.".into()
                    };
                }
            }
            Message::TeletextPageChanged(page) => self.teletext_page = page,
            Message::TeletextCommonPageChanged(label) => {
                let page = label
                    .rsplit_once(' ')
                    .and_then(|(_, number)| number.parse::<u16>().ok());
                if let Some(page) = page.filter(|page| (100..=899).contains(page)) {
                    self.teletext_page = page.to_string();
                    if let Some(player) = &self.player {
                        player.set_teletext_page(page);
                    }
                    self.status = format!("Teletext page {page:03}.");
                }
            }
            Message::TeletextSubpageChanged(subpage) => self.teletext_subpage = subpage,
            Message::TeletextZoomChanged(zoom) => {
                self.teletext_zoom = zoom.clamp(1.0, 2.0);
                self.teletext_upload_generation = self.teletext_upload_generation.wrapping_add(1);
                self.teletext_frame = None;
                self.teletext_image = None;
                self.pending_teletext_frame = None;
            }
            Message::ToggleTeletextTransparency => {
                self.teletext_transparent = !self.teletext_transparent;
                if self.teletext_visible
                    && let Some(player) = &self.player
                {
                    player.set_teletext_transparent(self.teletext_transparent);
                }
                self.teletext_upload_generation = self.teletext_upload_generation.wrapping_add(1);
                self.teletext_frame = None;
                self.teletext_image = None;
                self.pending_teletext_frame = None;
                self.status = if self.teletext_transparent {
                    "Teletext black background made transparent.".into()
                } else {
                    "Teletext background restored.".into()
                };
            }
            Message::SetTeletextPage(page) => {
                if (100..=899).contains(&page) {
                    self.teletext_page = page.to_string();
                    if let Some(player) = &self.player {
                        player.set_teletext_page(page);
                    }
                    self.status = format!("Teletext page {page:03}.");
                } else {
                    self.status = "Teletext page must be between 100 and 899.".into();
                }
            }
            Message::ApplyTeletextSubpage => {
                let subpage = if self.teletext_subpage.trim().is_empty() {
                    Some(-1)
                } else {
                    self.teletext_subpage
                        .trim()
                        .parse::<i32>()
                        .ok()
                        .filter(|value| (0..=9999).contains(value))
                };
                if let Some(subpage) = subpage {
                    if let Some(player) = &self.player {
                        player.set_teletext_subpage(subpage);
                    }
                    self.status = if subpage < 0 {
                        "Showing all available Teletext subpages.".into()
                    } else {
                        format!("Teletext subpage {subpage:04}.")
                    };
                } else {
                    self.status =
                        "Enter a Teletext subpage from 0000 to 9999, or leave it blank for all."
                            .into();
                }
            }
            Message::TeletextPreviousPage => {
                let page = self
                    .teletext_page
                    .parse::<u16>()
                    .unwrap_or(100)
                    .saturating_sub(1)
                    .max(100);
                self.teletext_page = page.to_string();
                if let Some(player) = &self.player {
                    player.set_teletext_page(page);
                }
                self.status = format!("Teletext page {page:03}.");
            }
            Message::TeletextNextPage => {
                let page = self
                    .teletext_page
                    .parse::<u16>()
                    .unwrap_or(100)
                    .saturating_add(1)
                    .min(899);
                self.teletext_page = page.to_string();
                if let Some(player) = &self.player {
                    player.set_teletext_page(page);
                }
                self.status = format!("Teletext page {page:03}.");
            }
            Message::TeletextHome => {
                self.teletext_page = "100".into();
                if let Some(player) = &self.player {
                    player.set_teletext_page(100);
                }
                self.status = "Teletext page 100.".into();
            }
            Message::TeletextPreviousSubpage => {
                let current = self.teletext_subpage.trim().parse::<i32>().unwrap_or(0);
                let subpage = current.saturating_sub(1).max(0);
                self.teletext_subpage = format!("{subpage:04}");
                if let Some(player) = &self.player {
                    player.set_teletext_subpage(subpage);
                }
                self.status = format!("Teletext subpage {subpage:04}.");
            }
            Message::TeletextNextSubpage => {
                let current = self.teletext_subpage.trim().parse::<i32>().unwrap_or(-1);
                let subpage = current.saturating_add(1).clamp(0, 9999);
                self.teletext_subpage = format!("{subpage:04}");
                if let Some(player) = &self.player {
                    player.set_teletext_subpage(subpage);
                }
                self.status = format!("Teletext subpage {subpage:04}.");
            }
            Message::TeletextAllSubpages => {
                self.teletext_subpage.clear();
                if let Some(player) = &self.player {
                    player.set_teletext_subpage(-1);
                }
                self.status = "Showing all available Teletext subpages.".into();
            }
            Message::VideoFrameTick => {
                self.poll_first_tune_timing();
                // Publish only the newest decoded frame. This path runs at
                // presentation cadence even when the TV workspace is hidden.
                if self.playback_active
                    && !self.playback_paused
                    && let Some(frame) = self.player.as_ref().and_then(Player::latest_frame)
                {
                    let is_new = self.video_frame.as_ref().map(|current| current.sequence)
                        != Some(frame.sequence);
                    // The player deliberately retains only the newest frame.
                    // Gating it by PTS can starve presentation when live transport
                    // timestamps remain ahead of pipeline running-time: each future
                    // frame replaces the previous one before it becomes due. Audio
                    // remains clock-synchronised by its sink; publish the newest
                    // decoded frame at the UI cadence instead of holding stale video.
                    if is_new {
                        let first_frame = self.video_frame.is_none();
                        self.video_frame = Some(frame);
                        self.last_video_frame_at = Some(Instant::now());
                        self.rebuffering_active = false;
                        if first_frame {
                            // A new picture may have different bars, so forget the old crop.
                            self.video_crop = Default::default();
                            self.video_crop_tracker.reset();
                            self.video_crop_sampled_at = None;
                            self.status = "Live video received and decoded.".into();
                            self.record_status();
                        }
                        self.update_video_crop();
                    }
                }
            }
            Message::FrameTick => {
                let mut frame_tasks = Vec::new();

                if self.playback_active
                    && self.player.as_ref().is_some_and(Player::is_plugin_active)
                    && let Some(error) = self.player.as_ref().and_then(Player::poll_error)
                {
                    let satip_selected = self.selected_channel_page == Some(Page::Tv)
                        && self
                            .selected_channel
                            .and_then(|index| self.tv_channels.get(index))
                            .and_then(|channel| Url::parse(&channel.url).ok())
                            .is_some_and(|url| url.scheme().eq_ignore_ascii_case("rtsp"));
                    // Keep the one-second housekeeping subscription alive for
                    // SAT>IP. Otherwise an engine error disables the very tick
                    // that must schedule reconnection.
                    let recording_failed = self.recording_playback_active;
                    let playlist_selected = !recording_failed
                        && self.selected_channel_page == Some(Page::Tv)
                        && self.selected_channel.is_some()
                        && !satip_selected;
                    self.playback_active = satip_selected || playlist_selected;
                    self.satip_engine_failed = satip_selected;
                    self.recording_playback_active = false;
                    if playlist_selected {
                        self.last_recovery_attempt = Some(Instant::now());
                    }
                    if satip_selected {
                        self.last_video_decode_progress_at =
                            Some(Instant::now() - Duration::from_secs(8));
                    }
                    self.status = format!("Playback interrupted: {error}");
                    self.log_entries.push(format!(
                        "{}  Playback engine error: {error}",
                        chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                    ));
                    if self.log_entries.len() > 500 {
                        self.log_entries.drain(..self.log_entries.len() - 500);
                    }
                    if let Some(player) = self.player.as_mut() {
                        let _ = player.stop();
                    }
                    if playlist_selected && self.playlist_restart_attempts >= 3 {
                        self.playback_active = false;
                        self.status =
                            "Automatic playback restart limit reached; select the channel again to retry."
                                .into();
                    }
                }
                if self
                    .recording_task
                    .as_ref()
                    .is_some_and(|task| task.is_finished())
                {
                    self.recording_task.take();
                    self.recording_stop = None;
                    self.recording_active = false;
                    self.recording_growing.store(false, Ordering::Release);
                    if let Ok(path) = self.recording_current_path.lock()
                        && let Some(name) = path
                            .as_ref()
                            .and_then(|path| path.file_name())
                            .and_then(|name| name.to_str())
                        && self
                            .recording_playback_filename
                            .as_deref()
                            .is_some_and(|playing| playing.ends_with(".part"))
                    {
                        self.recording_playback_filename = Some(name.to_owned());
                    }
                    if let Ok(value) = self.recording_status.lock() {
                        self.status = value.clone();
                    }
                }

                if self.playback_active && !self.playback_paused {
                    // Prefer decoder counters when the engine exposes them;
                    // otherwise use the plugin's monotonic decoded-frame age.
                    let plugin_active = self.player.as_ref().is_some_and(Player::is_plugin_active);
                    let plugin_video_age = if plugin_active {
                        self.player.as_ref().and_then(Player::appsink_age)
                    } else {
                        None
                    };
                    if let Some(stats) = self.player.as_ref().and_then(Player::playback_stats)
                        && stats.decoded_video > self.last_video_decoded_frames
                    {
                        self.last_video_decoded_frames = stats.decoded_video;
                        self.last_video_decode_progress_at = Some(Instant::now());
                    } else if plugin_active
                        && plugin_video_age.is_some_and(|age| age < Duration::from_secs(3))
                    {
                        self.last_video_decode_progress_at = Some(Instant::now());
                    }
                    let rebuffering = if plugin_active {
                        plugin_video_age.is_none_or(|age| age >= Duration::from_secs(3))
                    } else {
                        self.last_video_decode_progress_at
                            .is_none_or(|at| at.elapsed() >= Duration::from_secs(3))
                    };
                    if rebuffering && self.video_frame.is_some() && !self.rebuffering_active {
                        self.rebuffer_count = self.rebuffer_count.saturating_add(1);
                        self.rebuffering_active = true;
                        self.log_entries.push(format!(
                            "{}  Playback rebuffered (count {}).",
                            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                            self.rebuffer_count
                        ));
                        if self.log_entries.len() > 500 {
                            self.log_entries.drain(..self.log_entries.len() - 500);
                        }
                    }
                    if rebuffering && self.selected_channel_page == Some(Page::Tv) {
                        // Do not resurrect a stale EPG overlay when video returns.
                        // A rebuffer/reconnect ends the current automatic overlay;
                        // the user can still open programme details explicitly.
                        self.programme_info_visible = false;
                        self.programme_info_until = None;
                        self.buffering_animation_frame = (self.buffering_animation_frame + 1) % 8;
                    }
                }
                if self.playback_active
                    && self.selected_channel_page == Some(Page::Tv)
                    && self
                        .fullscreen_infobar_until
                        .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    self.fullscreen_infobar_visible = false;
                    self.fullscreen_infobar_until = None;
                }
                if self
                    .programme_info_until
                    .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    self.programme_info_visible = false;
                    self.programme_info_until = None;
                }
                if self
                    .volume_indicator_until
                    .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    self.volume_indicator_until = None;
                }
                let diagnostic_entries = self
                    .satip_log
                    .lock()
                    .map(|mut queue| std::mem::take(&mut *queue))
                    .unwrap_or_default();
                for entry in diagnostic_entries {
                    self.log_entries.push(format!(
                        "{}  {}",
                        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                        entry
                    ));
                }
                if self.log_entries.len() > 500 {
                    let excess = self.log_entries.len() - 500;
                    self.log_entries.drain(..excess);
                }
                if let Ok(slot) = self.satip_progress.lock()
                    && let Some(progress) = slot.as_ref()
                {
                    self.status = progress.clone();
                }
                if let Ok(slot) = self.satip_bitrate.lock() {
                    self.playback_bitrate = slot.clone();
                }
                if let Ok(mut slot) = self.satip_error.lock()
                    && let Some(error) = slot.take()
                {
                    self.status = format!("DVB-C playback interrupted: {error}");
                    let is_satip = self
                        .selected_channel
                        .and_then(|index| self.tv_channels.get(index))
                        .is_some_and(|channel| {
                            Url::parse(&channel.url)
                                .is_ok_and(|url| url.scheme().eq_ignore_ascii_case("rtsp"))
                        });
                    self.playback_active = is_satip;
                    if is_satip {
                        // An explicit receiver/RTSP error means this session is
                        // no longer trustworthy. Make the watchdog eligible to
                        // reconnect as soon as transport activity is also gone.
                        // The receiver has already confirmed a media-plane
                        // failure. Make recovery eligible immediately on the next
                        // UI tick instead of waiting for another stale-frame window.
                        let stalled_since = Instant::now() - Duration::from_secs(8);
                        self.last_video_frame_at = Some(stalled_since);
                        self.last_video_decode_progress_at = Some(stalled_since);
                        self.log_entries.push(format!(
                            "{}  DVB-C stream interrupted; automatic reconnect is pending.",
                            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                        ));
                    }
                }
                // Recover the channel actually playing on the selected tuner.
                // The primary channel selection is independent of secondary tabs.
                let active_channel = self.selected_channel;
                let recovery_channel = active_channel.and_then(|index| {
                    if self.selected_channel_page != Some(Page::Tv) || !self.playback_active {
                        return None;
                    }
                    let channel = self.tv_channels.get(index)?;
                    if !Url::parse(&channel.url)
                        .is_ok_and(|url| url.scheme().eq_ignore_ascii_case("rtsp"))
                    {
                        return None;
                    }
                    // Prefer the appsink pad's own monotonic timestamp. This is
                    // updated on the streaming thread and cannot be delayed by UI ticks.
                    let first_frame_pending = self.video_frame.is_none();
                    let video_age = if self.satip_engine_failed {
                        // A terminal playback-engine error is stronger evidence
                        // than a stale/zero VLC callback clock.
                        Duration::from_secs(8)
                    } else {
                        self.player
                            .as_ref()
                            .and_then(Player::appsink_age)
                            .or_else(|| {
                                self.last_video_decode_progress_at
                                    .or(self.last_video_frame_at)
                                    .map(|at| at.elapsed())
                            })
                            .unwrap_or_default()
                    };
                    let last_rtp_activity = self
                        .satip_rtp_activity
                        .lock()
                        .ok()
                        .and_then(|activity| *activity);
                    let last_rtp_age = last_rtp_activity.map(|at| at.elapsed());
                    let session_age = self.satip_started_at.map(|at| at.elapsed());
                    let cooldown_age = self.last_recovery_attempt.map(|at| at.elapsed());
                    stream_recovery_decision(video_age, last_rtp_age, session_age, cooldown_age)
                        .filter(|(cause, _)| {
                            !startup_video_grace_active(*cause, first_frame_pending, session_age)
                        })
                        .map(|(cause, threshold)| {
                            (
                                index,
                                cause,
                                threshold,
                                video_age,
                                last_rtp_age,
                                session_age,
                            )
                        })
                });
                if let Some((index, cause, threshold, video_age, rtp_age, session_age)) =
                    recovery_channel
                {
                    // Reconnect the selected TV service in the background without
                    // changing the page the user is currently viewing (for example Guide).
                    let page = self.selected_channel_page.unwrap_or(Page::Tv);
                    let recovery_reason = match cause {
                        StreamRecoveryCause::RtpStopped => "RTP stopped",
                        StreamRecoveryCause::NoRtpObserved => "no RTP",
                        StreamRecoveryCause::VideoStopped => "video stalled",
                    };
                    self.status = match cause {
                        StreamRecoveryCause::RtpStopped | StreamRecoveryCause::NoRtpObserved => {
                            "DVB-C stream stopped; reconnecting automatically…".into()
                        }
                        StreamRecoveryCause::VideoStopped => {
                            "Video pipeline stalled; restarting the channel…".into()
                        }
                    };
                    self.log_entries.push(format!(
                        "{}  Recovery: {recovery_reason} (video {:.1}s, RTP {}, session {}, limit {}s).",
                        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                        video_age.as_secs_f64(),
                        rtp_age.map_or_else(
                            || "n/a".to_owned(),
                            |age| format!("{:.1}s", age.as_secs_f64()),
                        ),
                        session_age.map_or_else(
                            || "n/a".to_owned(),
                            |age| format!("{:.1}s", age.as_secs_f64()),
                        ),
                        threshold.as_secs()
                    ));
                    let task = self.update(Message::ReconnectChannel(page, index));
                    // SelectChannel resets channel-local state. Set the cooldown
                    // afterwards so a failed reconnect cannot trigger a tight loop.
                    self.last_recovery_attempt = Some(Instant::now());
                    return task;
                }

                if playlist_restart_budget_expired(
                    self.playlist_restart_attempts,
                    self.playlist_restart_started_at
                        .map(|started| started.elapsed()),
                ) {
                    self.playlist_restart_attempts = 0;
                    self.playlist_restart_started_at = None;
                    self.log_entries.push(format!(
                        "{}  Playlist playback remained stable for 60 seconds; automatic restart budget reset.",
                        chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                    ));
                }

                let playlist_restart = self.selected_channel.and_then(|index| {
                    let eligible = self.playback_active
                        && !self.playback_paused
                        && !self.recording_playback_active
                        && !self.satip_engine_failed
                        && self.selected_channel_page == Some(Page::Tv)
                        && self
                            .player
                            .as_ref()
                            .is_some_and(|player| !player.is_plugin_active())
                        && playlist_restart_cooldown_ready(
                            self.playlist_restart_attempts,
                            self.last_recovery_attempt.map(|at| at.elapsed()),
                        );
                    eligible.then_some(index)
                });
                if let Some(index) = playlist_restart {
                    if self.playlist_restart_attempts >= 3 {
                        self.playback_active = false;
                        self.status = "Automatic playback restart limit reached; select the channel again to retry.".into();
                    } else {
                        self.playlist_restart_attempts =
                            self.playlist_restart_attempts.saturating_add(1);
                        let attempt = self.playlist_restart_attempts;
                        let channel_name = self
                            .tv_channels
                            .get(index)
                            .map(|channel| channel.name.as_str())
                            .unwrap_or("selected channel");
                        self.status = format!(
                            "Playlist playback stopped; restarting {channel_name} (attempt {attempt}/3)…"
                        );
                        self.log_entries.push(format!(
                            "{}  Playlist playback restart {attempt}/3 for channel {channel_name}.",
                            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                        ));
                        let task = self.update(Message::ReconnectChannel(Page::Tv, index));
                        self.last_recovery_attempt = Some(Instant::now());
                        return task;
                    }
                }

                if let Some(player) = &self.player {
                    for entry in player.take_diagnostics() {
                        self.log_entries.push(format!(
                            "{}  Watching tuner: {}",
                            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                            entry
                        ));
                    }
                    if self.log_entries.len() > 500 {
                        self.log_entries.drain(..self.log_entries.len() - 500);
                    }
                    if let Some(error) = player.poll_error() {
                        self.status = format!("Playback error: {error}");
                        self.log_entries.push(format!(
                            "{}  Playback engine error: {error}",
                            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                        ));
                    }
                    if let Some(frame) = player.latest_teletext_frame() {
                        let is_new = self.teletext_frame.as_ref().map(|current| current.sequence)
                            != Some(frame.sequence);
                        if is_new && self.pending_teletext_frame.is_none() {
                            self.teletext_upload_generation =
                                self.teletext_upload_generation.wrapping_add(1);
                            let sequence = self.teletext_upload_generation;
                            self.pending_teletext_frame = Some(frame.clone());
                            let teletext_zoom = self.teletext_zoom;
                            let teletext_transparent = self.teletext_transparent;
                            frame_tasks.push(Task::perform(
                                async move {
                                    tokio::task::spawn_blocking(move || {
                                        video_image_handle(
                                            &frame,
                                            teletext_zoom,
                                            teletext_transparent,
                                        )
                                    })
                                    .await
                                    .ok()
                                    .flatten()
                                },
                                move |handle| {
                                    cosmic::Action::App(Message::TeletextImagePrepared(
                                        sequence, handle,
                                    ))
                                },
                            ));
                        }
                    }
                }
                if self.log_entries.len() > 500 {
                    let excess = self.log_entries.len() - 500;
                    self.log_entries.drain(..excess);
                }
                if self.status != previous_status {
                    self.record_status();
                }
                // Teletext still uses Iced image allocations; live TV video is
                // uploaded directly into its persistent WGPU texture.
                return Task::batch(frame_tasks);
            }
        }
        if self.status != previous_status {
            self.record_status();
        }
        Task::none()
    }
}

impl TvApp {
    /// Use the active engine's decoded-frame clock for rebuffer detection.
    /// VLC has no GStreamer appsink counters, so relying only on
    /// last_video_decode_progress_at leaves its initial buffering state
    /// invisible to the UI.
    /// Frame-counter readout when the engine reports no GStreamer-style stats.
    fn fallback_frame_detail(&self) -> String {
        match self.player.as_ref().and_then(Player::frame_summary) {
            Some(summary) => format!("{summary} · rebuffers {}", self.rebuffer_count),
            None => format!("Rebuffers {}", self.rebuffer_count),
        }
    }

    fn playback_buffering_for(&self, threshold: Duration) -> bool {
        if !self.playback_active || self.playback_paused {
            return false;
        }
        if self.player.as_ref().is_some_and(Player::is_plugin_active) {
            self.player
                .as_ref()
                .and_then(Player::appsink_age)
                .is_none_or(|age| age >= threshold)
        } else {
            self.last_video_decode_progress_at
                .is_some_and(|at| at.elapsed() >= threshold)
        }
    }

    fn current_timeshift_bitrate(&self) -> u64 {
        self.satip_bitrate
            .lock()
            .ok()
            .and_then(|slot| {
                slot.as_ref().and_then(|value| {
                    let number = value.split_whitespace().next()?.parse::<f64>().ok()?;
                    if value.contains("Mbit/s") {
                        Some((number * 1_000_000.0) as u64)
                    } else if value.contains("kbit/s") {
                        Some((number * 1_000.0) as u64)
                    } else {
                        None
                    }
                })
            })
            .filter(|rate| *rate > 0)
            .unwrap_or(8_000_000)
    }

    fn timeshift_extended_is_active(&self) -> bool {
        self.timeshift_extended_active
            && self
                .timeshift_extended_runtime_active
                .load(Ordering::Acquire)
    }

    fn timeshift_controls_available(&self) -> bool {
        if !self.timeshift_extended_is_active()
            || !self.playback_active
            || self.recording_playback_active
        {
            return false;
        }
        if let Some((offset, oldest, live, bitrate)) =
            self.player.as_ref().and_then(Player::timeshift_progress)
        {
            return offset > oldest && live.saturating_sub(oldest) > bitrate.saturating_mul(3) / 8;
        }
        let bitrate = self.current_timeshift_bitrate();
        self.timeshift_cursor
            .lock()
            .ok()
            .and_then(|slot| {
                slot.as_ref().and_then(|cursor| {
                    cursor.window().ok().map(|window| {
                        cursor.offset() > window.oldest_offset
                            && window.live_offset.saturating_sub(window.oldest_offset)
                                > bitrate.saturating_mul(3) / 8
                    })
                })
            })
            .unwrap_or(false)
    }

    fn timeshift_is_active(&self) -> bool {
        // Mandatory delayed playback is always a timeshift source, even when
        // optional rewind retention is disabled. Only the seek/pause controls
        // are gated by extended storage availability.
        if !self.playback_active || self.recording_playback_active {
            return false;
        }
        if self
            .player
            .as_ref()
            .and_then(Player::timeshift_progress)
            .is_some()
        {
            return true;
        }
        // The mandatory live delay is three seconds. Do not hide the
        // buffer/position indicators merely because playback is still
        // close to live; their presence describes the timeshift source,
        // not whether the viewer has rewound by an arbitrary threshold.
        self.timeshift_cursor
            .lock()
            .ok()
            .is_some_and(|slot| slot.is_some())
    }

    fn timeshift_status_text(&self) -> Option<String> {
        if !self.timeshift_is_active() {
            return None;
        }
        if let Some((offset, oldest, live, bitrate)) =
            self.player.as_ref().and_then(Player::timeshift_progress)
        {
            let buffered = live.saturating_sub(oldest).saturating_mul(8) / bitrate.max(1);
            let behind = live.saturating_sub(offset).saturating_mul(8) / bitrate.max(1);
            return Some(timeshift_position_label(buffered, behind));
        }
        let bitrate = self.current_timeshift_bitrate();
        self.timeshift_cursor.lock().ok().and_then(|slot| {
            slot.as_ref().map(|cursor| {
                let buffered = cursor.buffered_seconds(bitrate);
                let behind = cursor.behind_live_seconds(bitrate);
                timeshift_position_label(buffered, behind)
            })
        })
    }

    fn stop_recording_playback(&mut self) {
        self.recording_playback_growing = Arc::new(AtomicBool::new(false));
        self.recording_reader_paused.store(false, Ordering::Release);
        if let Ok(mut cursor) = self.recording_playback_cursor.lock() {
            *cursor = None;
        }
        if self.recording_playback_active {
            if let Some(player) = &mut self.player {
                let _ = player.stop();
            }
            self.recording_playback_active = false;
            self.recording_playback_filename = None;
            self.playback_active = false;
            self.playback_paused = false;
            self.video_frame = None;
            self.last_video_frame_at = None;
            self.last_video_decode_progress_at = None;
            self.last_video_decoded_frames = 0;
        }
    }

    fn seek_recording(&mut self, seconds: i64) {
        if !self.recording_playback_active {
            return;
        }
        if self.player.as_ref().is_some_and(Player::is_plugin_active) {
            self.recording_reader_paused.store(true, Ordering::Release);
            let current_offset = self
                .player
                .as_ref()
                .and_then(Player::recording_progress)
                .map(|(offset, _, _)| offset);
            let result = self
                .recording_playback_cursor
                .lock()
                .ok()
                .and_then(|mut slot| {
                    slot.as_mut().map(|cursor| {
                        if let Some(offset) = current_offset {
                            cursor.seek_to(offset).map_err(|error| error.to_string())?;
                        }
                        cursor
                            .seek_seconds(seconds)
                            .map_err(|error| error.to_string())
                    })
                });
            match result {
                Some(Ok(offset)) => {
                    let seek_result = self
                        .player
                        .as_ref()
                        .ok_or_else(|| "VLC player is unavailable".to_owned())
                        .and_then(|player| {
                            player
                                .seek_recording_bytes(offset)
                                .map_err(|error| error.to_string())
                        });
                    match seek_result {
                        Ok(actual) => {
                            if let Ok(mut slot) = self.recording_playback_cursor.lock()
                                && let Some(cursor) = slot.as_mut()
                            {
                                let _ = cursor.seek_to(actual);
                            }
                            self.status =
                                format!("VLC recording seek · {}", format_storage_size(actual));
                        }
                        Err(error) => self.status = format!("VLC recording seek failed: {error}"),
                    }
                }
                Some(Err(error)) => self.status = format!("VLC recording seek failed: {error}"),
                None => self.status = "Recording playback cursor is unavailable.".into(),
            }
            self.recording_reader_paused
                .store(self.playback_paused, Ordering::Release);
            return;
        }
        self.recording_reader_paused.store(true, Ordering::Release);
        // Flush the bounded appsrc handoff before locking the cursor. This
        // releases a reader blocked on downstream back-pressure and prevents
        // stale pre-seek chunks from being published after the seek.
        if let Some(player) = &self.player
            && let Err(error) = player.restart_timeshift_source(self.playback_paused)
        {
            self.status = format!("Could not prepare recording seek: {error}");
            self.recording_reader_paused
                .store(self.playback_paused, Ordering::Release);
            return;
        }
        let result = self
            .recording_playback_cursor
            .lock()
            .ok()
            .and_then(|mut slot| {
                let cursor = slot.as_mut()?;
                Some(cursor.seek_seconds(seconds).map(|offset| {
                    let behind = cursor.behind_live_seconds().unwrap_or(0);
                    (offset, behind)
                }))
            });
        match result {
            Some(Ok((offset, behind))) => {
                self.status = format!(
                    "Recording seek complete · position {} · {} seconds behind file end.",
                    format_storage_size(offset),
                    behind
                );
            }
            Some(Err(error)) => self.status = format!("Recording seek failed: {error}"),
            None => self.status = "Recording playback cursor is unavailable.".into(),
        }
        self.recording_reader_paused
            .store(self.playback_paused, Ordering::Release);
    }

    fn recording_go_live(&mut self) {
        if !self.recording_playback_active {
            return;
        }
        self.recording_reader_paused.store(true, Ordering::Release);
        if let Some(player) = &self.player
            && let Err(error) = player.restart_timeshift_source(self.playback_paused)
        {
            self.status = format!("Could not prepare recording live-edge seek: {error}");
            self.recording_reader_paused
                .store(self.playback_paused, Ordering::Release);
            return;
        }
        let result = self
            .recording_playback_cursor
            .lock()
            .ok()
            .and_then(|mut slot| {
                slot.as_mut().map(|cursor| {
                    cursor
                        .go_live()
                        .map(|offset| (offset, cursor.recorded_bytes().unwrap_or(offset)))
                })
            });
        match result {
            Some(Ok((offset, length))) => {
                if let Some(player) = self
                    .player
                    .as_ref()
                    .filter(|player| player.is_plugin_active())
                    && let Err(error) = player.seek_recording_bytes(offset)
                {
                    self.status = format!("Could not move VLC to the recording live edge: {error}");
                    self.recording_reader_paused
                        .store(self.playback_paused, Ordering::Release);
                    return;
                }
                self.status = format!(
                    "Moved to the latest recorded data · {} of {}.",
                    format_storage_size(offset),
                    format_storage_size(length)
                );
            }
            Some(Err(error)) => {
                self.status = format!("Could not jump to the recording's live edge: {error}")
            }
            None => self.status = "Recording playback cursor is unavailable.".into(),
        }
        self.recording_reader_paused
            .store(self.playback_paused, Ordering::Release);
    }

    fn seek_timeshift(&mut self, seconds: i64) {
        if !self.timeshift_extended_is_active() {
            return;
        }
        let bitrate = self.current_timeshift_bitrate();
        let minimum_live_delay = bitrate.saturating_mul(3) / 8;
        // Serialize the flush + reposition with the reader so no old bytes
        // enter appsrc between the flush and the new cursor position.
        let result = self.timeshift_cursor.lock().ok().and_then(|mut slot| {
            let cursor = slot.as_mut()?;
            if let Some(player) = &self.player
                && let Err(error) = player.restart_timeshift_source(self.playback_paused)
            {
                return Some(Err(error.to_string()));
            }
            Some((|| {
                let position = if let Some(player) = &self.player
                    && player.is_plugin_active()
                {
                    player
                        .seek_timeshift_relative(seconds)
                        .map_err(|error| error.to_string())?
                } else {
                    let window = cursor.window().map_err(|error| error.to_string())?;
                    let delta = (bitrate / 8).saturating_mul(seconds.unsigned_abs());
                    let requested = if seconds < 0 {
                        cursor.offset().saturating_sub(delta)
                    } else {
                        cursor.offset().saturating_add(delta)
                    };
                    cursor
                        .seek_to(
                            requested.min(window.live_offset.saturating_sub(minimum_live_delay)),
                        )
                        .map_err(|error| error.to_string())?
                };
                cursor
                    .seek_to(position)
                    .map_err(|error| error.to_string())?;
                Ok::<u64, String>(cursor.behind_live_seconds(bitrate))
            })())
        });
        match result {
            Some(Ok(behind)) => {
                self.status = format!(
                    "Timeshift seek complete; approximately {behind} seconds behind live. Playback resumes at the next decodable frame."
                );
            }
            Some(Err(error)) => self.status = format!("Could not seek timeshift playback: {error}"),
            None => self.status = "Timeshift is not active for this channel.".into(),
        }
    }

    fn seek_timeshift_start(&mut self) {
        if !self.timeshift_extended_is_active() {
            return;
        }
        let result = self.timeshift_cursor.lock().ok().and_then(|mut slot| {
            let cursor = slot.as_mut()?;
            if let Some(player) = &self.player
                && let Err(error) = player.restart_timeshift_source(self.playback_paused)
            {
                return Some(Err(error.to_string()));
            }
            Some((|| {
                let window = cursor.window().map_err(|error| error.to_string())?;
                let position = cursor
                    .seek_to(window.oldest_offset)
                    .map_err(|error| error.to_string())?;
                if let Some(player) = &self.player
                    && player.is_plugin_active()
                {
                    let actual = player
                        .seek_timeshift_bytes(position)
                        .map_err(|error| error.to_string())?;
                    cursor.seek_to(actual).map_err(|error| error.to_string())?;
                }
                Ok::<u64, String>(cursor.behind_live_seconds(self.current_timeshift_bitrate()))
            })())
        });
        match result {
            Some(Ok(behind)) => {
                self.status = format!(
                    "Timeshift: moved to oldest retained point ({}) behind live.",
                    duration_label(behind.min(i64::MAX as u64) as i64)
                )
            }
            Some(Err(error)) => self.status = format!("Timeshift start seek failed: {error}"),
            None => self.status = "Timeshift is not active for this channel.".into(),
        }
    }

    fn seek_timeshift_live(&mut self) {
        if !self.timeshift_extended_is_active() {
            return;
        }
        let bitrate = self.current_timeshift_bitrate();
        let live_delay_bytes = bitrate.saturating_mul(3) / 8;
        let result = self.timeshift_cursor.lock().ok().and_then(|mut slot| {
            let cursor = slot.as_mut()?;
            if let Some(player) = &self.player
                && let Err(error) = player.restart_timeshift_source(false)
            {
                return Some(Err(error.to_string()));
            }
            Some((|| {
                let window = cursor.window().map_err(|error| error.to_string())?;
                let position = cursor
                    .seek_to(window.live_offset.saturating_sub(live_delay_bytes))
                    .map_err(|error| error.to_string())?;
                if let Some(player) = &self.player
                    && player.is_plugin_active()
                {
                    let actual = player
                        .seek_timeshift_bytes(position)
                        .map_err(|error| error.to_string())?;
                    cursor.seek_to(actual).map_err(|error| error.to_string())?;
                }
                Ok::<u64, String>(position)
            })())
        });
        match result {
            Some(Ok(_)) => {
                self.playback_paused = false;
                if let Some(player) = &self.player {
                    let _ = player.set_paused(false);
                }
                self.status = "Returned to live TV.".into();
            }
            Some(Err(error)) => self.status = format!("Could not return to live playback: {error}"),
            None => self.status = "Timeshift is not active for this channel.".into(),
        }
    }

    fn restore_last_channel(&mut self) -> Task<cosmic::Action<Message>> {
        if self.playback_active || self.selected_channel.is_some() {
            return Task::none();
        }
        let Some((page, url)) = load_last_channel() else {
            return Task::none();
        };
        if page != Page::Tv {
            return Task::none();
        }
        let channels = &self.tv_channels;
        let Some(index) = channels.iter().position(|channel| channel.url == url) else {
            return Task::none();
        };
        self.page = page;
        <Self as cosmic::Application>::update(self, Message::SelectChannel(index))
    }

    fn start_background_epg_scan(&mut self) {
        if let Some(task) = self.epg_scan_task.take() {
            task.abort();
        }
        let mut channels = Vec::<String>::new();
        let channel_names: HashMap<String, String> = self
            .tv_channels
            .iter()
            .map(|channel| {
                (
                    normalize_epg_channel_name(&channel.name),
                    channel.name.clone(),
                )
            })
            .collect();
        for channel in &self.tv_channels {
            for url in std::iter::once(channel.url.clone())
                .chain(channel.hd_url.iter().cloned())
                .chain(channel.sd_url.iter().cloned())
            {
                if !channels.contains(&url) {
                    channels.push(url);
                }
            }
        }
        if channels.is_empty() {
            return;
        }
        let pools = self.tuner_pools.clone();
        let queue = self.eit_queue.clone();
        self.epg_scan_task = Some(tokio::spawn(async move {
            run_background_epg_scan(channels, channel_names, pools, queue).await;
        }));
    }

    fn persist_incoming_eit(&mut self) -> Option<Task<cosmic::Action<Message>>> {
        if self.eit_persist_pending {
            return None;
        }
        let incoming = self
            .eit_queue
            .lock()
            .map(|mut queue| std::mem::take(&mut *queue))
            .unwrap_or_default();
        if incoming.is_empty() {
            return None;
        }
        self.eit_persist_pending = true;
        Some(Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    (|| -> Result<Vec<Programme>, String> {
                        let dir = app_data_dir().map_err(|error| error.to_string())?;
                        let store = Store::open(dir.join("tv.sqlite3"))
                            .map_err(|error| error.to_string())?;
                        for programme in &incoming {
                            store
                                .upsert_programme(programme)
                                .map_err(|error| error.to_string())?;
                        }
                        store.load_programmes().map_err(|error| error.to_string())
                    })()
                })
                .await
                .map_err(|error| format!("EPG database worker failed: {error}"))?
            },
            |result| cosmic::Action::App(Message::EitPersisted(result)),
        ))
    }

    fn rebuild_programme_index(&mut self) {
        let mut index: HashMap<String, Vec<usize>> = HashMap::new();
        for (programme_index, programme) in self.programmes.iter().enumerate() {
            // Keep exact identifiers, but also index the canonical channel
            // identity so HD/SD suffixes do not hide the current programme.
            let raw = programme.channel_id.to_ascii_lowercase();
            let normalized = normalized_channel_identity(&programme.channel_id);
            let canonical = normalize_epg_channel_name(&programme.channel_id);
            for key in [raw, normalized, canonical] {
                if !key.is_empty() {
                    let entries = index.entry(key).or_default();
                    if entries.last().copied() != Some(programme_index) {
                        entries.push(programme_index);
                    }
                }
            }
        }
        self.programme_index = index;
    }

    fn programme_candidates(&self, channel: &ChannelEntry) -> Vec<usize> {
        let mut candidates = Vec::new();
        let name = channel.name.to_ascii_lowercase();
        let normalized_name = normalized_channel_identity(&channel.name);
        let canonical_name = normalize_epg_channel_name(&channel.name);
        for key in [name, normalized_name, canonical_name] {
            if let Some(indices) = self.programme_index.get(&key) {
                candidates.extend(indices.iter().copied());
            }
        }
        if let Some(tvg_id) = channel.tvg_id.as_deref() {
            let raw = tvg_id.to_ascii_lowercase();
            let normalized = normalized_channel_identity(tvg_id);
            let canonical = normalize_epg_channel_name(tvg_id);
            for key in [raw, normalized, canonical] {
                if let Some(indices) = self.programme_index.get(&key) {
                    candidates.extend(indices.iter().copied());
                }
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        candidates
    }

    fn record_status(&mut self) {
        if self.status.starts_with("SAT>IP:") || self.status.starts_with("DVB-C tuner ") {
            return;
        }
        let entry = format!(
            "{}  {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            self.status
        );
        if self.log_entries.last() != Some(&entry) {
            self.log_entries.push(entry);
            if self.log_entries.len() > 500 {
                self.log_entries.drain(..self.log_entries.len() - 500);
            }
        }
    }

    fn programme_info_overlay(&self) -> Element<'_, Message> {
        let now = chrono::Utc::now().timestamp();
        let accent: cosmic::iced::Color = cosmic::theme::active().cosmic().accent_color().into();
        let channel = self
            .selected_channel
            .and_then(|index| self.tv_channels.get(index));
        let candidates = channel
            .map(|channel| self.programme_candidates(channel))
            .unwrap_or_default();
        // Multiple EPG sources can provide overlapping entries for the same
        // broadcast. Prefer the matching entry with the richest synopsis rather
        // than whichever source happened to be indexed first.
        let current = candidates
            .iter()
            .filter_map(|index| self.programmes.get(*index))
            .filter(|programme| {
                channel.is_some_and(|channel| programme_matches_channel(programme, channel))
                    && programme.contains(now)
            })
            .max_by_key(|programme| {
                let description = programme.description.as_deref().unwrap_or_default().trim();
                let subtitle = programme.subtitle.as_deref().unwrap_or_default().trim();
                (
                    !description.is_empty(),
                    description.len(),
                    !subtitle.is_empty(),
                    subtitle.len(),
                )
            });
        let next = candidates
            .iter()
            .filter_map(|index| self.programmes.get(*index))
            .filter(|programme| {
                channel.is_some_and(|channel| programme_matches_channel(programme, channel))
                    && programme.start >= now
            })
            .min_by_key(|programme| programme.start);
        let clock = |timestamp: i64| {
            chrono::DateTime::from_timestamp(timestamp, 0)
                .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                .unwrap_or_else(|| "--:--".into())
        };
        let channel_name = channel
            .map(|entry| entry.name.as_str())
            .unwrap_or("No channel selected");
        let current_title = current
            .map(|p| p.title.as_str())
            .unwrap_or("Programme information unavailable");
        let current_time = current
            .map(|p| format!("{} – {}", clock(p.start), clock(p.end)))
            .unwrap_or_else(|| "Import an XMLTV guide or wait for DVB EIT data".into());
        // Preserve the complete EPG synopsis when the channel-change
        // information overlay is shown. Keep subtitle and description separate
        // so neither field silently replaces the other.
        let subtitle = current
            .and_then(|p| p.subtitle.as_deref())
            .unwrap_or_default()
            .trim();
        let description = current
            .and_then(|p| p.description.as_deref())
            .unwrap_or_default()
            .trim();
        // Some guide providers put the synopsis in subtitle instead of desc.
        let synopsis = if !description.is_empty() {
            description
        } else {
            subtitle
        };
        let next_title = next
            .map(|p| p.title.as_str())
            .unwrap_or("No further programme information");
        let next_time = next.map(|p| clock(p.start)).unwrap_or_default();

        // Show the complete schedule available for this channel before the
        // current-programme details. Keep the list independently scrollable
        // so a long EPG never pushes the live picture out of the window.
        let mut schedule_items: Vec<&Programme> = candidates
            .iter()
            .filter_map(|index| self.programmes.get(*index))
            .filter(|programme| {
                channel.is_some_and(|channel| programme_matches_channel(programme, channel))
            })
            .collect();
        schedule_items
            .sort_by_key(|programme| (programme.start, programme.end, programme.id.as_str()));

        // Keep the most recently ended programme as context, but do not let
        // several hours of stale EPG history crowd out the live and upcoming
        // schedule. Current and future programmes remain visible.
        let latest_missed = schedule_items
            .iter()
            .enumerate()
            .filter(|(_, programme)| programme.end <= now)
            .max_by_key(|(_, programme)| (programme.end, programme.start))
            .map(|(index, _)| index);
        schedule_items = schedule_items
            .into_iter()
            .enumerate()
            .filter_map(|(index, programme)| {
                (programme.end > now || Some(index) == latest_missed).then_some(programme)
            })
            .collect();

        let schedule_count = schedule_items.len();
        let mut schedule = widget::column::with_capacity(schedule_count.max(1))
            .spacing(4)
            .width(Length::Fill);
        if schedule_items.is_empty() {
            schedule = schedule.push(widget::text::caption(
                "No programme schedule available for this channel yet.",
            ));
        } else {
            for programme in schedule_items {
                let is_current = programme.contains(now);
                let time_range = format!("{} – {}", clock(programme.start), clock(programme.end));
                let row = widget::row::with_capacity(3)
                    .push(
                        widget::text::caption(if is_current { "NOW" } else { "" })
                            .width(Length::Fixed(38.0)),
                    )
                    .push(widget::text::caption(time_range).width(Length::Fixed(112.0)))
                    .push(widget::text::body(&programme.title).width(Length::Fill))
                    .spacing(8)
                    .align_y(Alignment::Center);
                schedule = schedule.push(
                    widget::container(row)
                        .padding([5, 8])
                        .width(Length::Fill)
                        .style(move |_| {
                            // Use light-touch translucent charcoal surfaces so
                            // the EPG remains readable without becoming a solid
                            // black block over the video.
                            let background = if is_current {
                                accent.scale_alpha(0.24)
                            } else {
                                cosmic::iced::Color::from_rgba(0.12, 0.14, 0.16, 0.34)
                            };
                            widget::container::Style::default()
                                .background(cosmic::iced::Background::Color(background))
                                .border(cosmic::iced::Border {
                                    color: accent.scale_alpha(if is_current { 0.52 } else { 0.20 }),
                                    width: 1.0,
                                    radius: 8.0.into(),
                                })
                        }),
                );
            }
        }
        let schedule_section = widget::column::with_capacity(2)
            .push(
                widget::row::with_capacity(2)
                    .push(widget::text::caption("FULL PROGRAMME GUIDE"))
                    .push(cosmic::iced::widget::Space::new().width(Length::Fill))
                    .push(widget::text::caption(format!(
                        "{} programmes",
                        schedule_count
                    )))
                    .align_y(Alignment::Center),
            )
            .push(widget::scrollable(schedule).height(Length::Fixed(210.0)))
            .spacing(6)
            .width(Length::Fill);

        let live_header = widget::row::with_capacity(3)
            .push(widget::text::caption("NOW PLAYING"))
            .push(cosmic::iced::widget::Space::new().width(Length::Fill))
            .push(widget::text::caption(channel_name))
            .align_y(Alignment::Center)
            .spacing(8);

        let mut details = widget::column::with_capacity(8)
            .push(schedule_section)
            .push(live_header)
            .push(widget::text::title2(current_title))
            .push(
                widget::row::with_capacity(2)
                    .push(widget::text::caption(current_time))
                    .push(cosmic::iced::widget::Space::new().width(Length::Fill))
                    .align_y(Alignment::Center),
            )
            .spacing(8)
            .width(Length::Fill);

        if let Some(programme) = current
            && let Some(index) = self
                .programmes
                .iter()
                .position(|entry| entry.id == programme.id)
        {
            details = details.push(
                widget::button::text("Record all future occurrences")
                    .class(cosmic::theme::Button::Suggested)
                    .on_press(Message::AddSeriesRecording(index)),
            );
        }

        if !subtitle.is_empty() && !description.is_empty() && subtitle != description {
            details = details.push(widget::text::body(subtitle));
        }
        if !synopsis.is_empty() {
            details = details.push(
                widget::column::with_capacity(2)
                    .push(widget::text::caption("ABOUT THIS PROGRAMME"))
                    .push(
                        widget::scrollable(widget::text::body(synopsis))
                            .height(Length::Fixed(120.0)),
                    )
                    .spacing(4)
                    .width(Length::Fill),
            );
        } else if current.is_some() {
            details = details.push(widget::text::caption(
                "No programme description is available in the current EPG data.",
            ));
        }

        // Find other services carrying the same programme at the same time.
        // Match both normalized titles and overlapping broadcast intervals so
        // repeated episodes later in the day are not presented as simulcasts.
        if let Some(current_programme) = current {
            let normalized_title = |title: &str| {
                title
                    .chars()
                    .filter(|character| character.is_alphanumeric())
                    .flat_map(char::to_lowercase)
                    .collect::<String>()
            };
            let current_identity = normalized_title(&current_programme.title);
            if !current_identity.is_empty() {
                let mut other_channels = Vec::new();
                for (channel_index, other_channel) in self.tv_channels.iter().enumerate() {
                    if Some(channel_index) == self.selected_channel {
                        continue;
                    }
                    let other_candidates = self.programme_candidates(other_channel);
                    let matching = other_candidates
                        .iter()
                        .filter_map(|index| self.programmes.get(*index))
                        .find(|programme| {
                            programme_matches_channel(programme, other_channel)
                                && programme.contains(now)
                                && normalized_title(&programme.title) == current_identity
                                && programme.start < current_programme.end
                                && current_programme.start < programme.end
                        });
                    if let Some(programme) = matching {
                        other_channels.push((
                            channel_index,
                            other_channel.name.as_str(),
                            programme.start,
                            programme.end,
                        ));
                    }
                }
                if !other_channels.is_empty() {
                    let mut channel_buttons = widget::column::with_capacity(other_channels.len())
                        .spacing(4)
                        .width(Length::Fill);
                    for (channel_index, name, start, end) in other_channels {
                        channel_buttons = channel_buttons.push(
                            widget::button::text(format!(
                                "{}  ·  {} – {}",
                                name,
                                clock(start),
                                clock(end)
                            ))
                            .on_press(Message::SelectChannel(channel_index))
                            .width(Length::Fill),
                        );
                    }
                    details = details.push(
                        widget::column::with_capacity(2)
                            .push(widget::text::caption("ALSO ON OTHER CHANNELS"))
                            .push(channel_buttons)
                            .spacing(6)
                            .width(Length::Fill),
                    );
                }
            }
        }

        let next_card = widget::container(
            widget::row::with_capacity(3)
                .push(widget::text::caption("UP NEXT"))
                .push(
                    widget::column::with_capacity(2)
                        .push(widget::text::body(next_title))
                        .push(widget::text::caption(next_time))
                        .spacing(2)
                        .width(Length::Fill),
                )
                .spacing(16)
                .align_y(Alignment::Center),
        )
        .padding([10, 14])
        .width(Length::Fill)
        .style(move |_| {
            widget::container::Style::default()
                .background(cosmic::iced::Background::Color(
                    cosmic::iced::Color::from_rgba(0.10, 0.12, 0.14, 0.48),
                ))
                .border(cosmic::iced::Border {
                    color: accent.scale_alpha(0.28),
                    width: 1.0,
                    radius: 12.0.into(),
                })
        });

        details = details.push(next_card);

        widget::container(details)
            .padding([18, 22])
            .width(Length::Fill)
            .style(move |_| {
                widget::container::Style::default()
                    .background(cosmic::iced::Background::Color(
                        cosmic::iced::Color::from_rgba(0.055, 0.065, 0.075, 0.66),
                    ))
                    .border(cosmic::iced::Border {
                        color: accent.scale_alpha(0.34),
                        width: 1.0,
                        radius: 18.0.into(),
                    })
            })
            .into()
    }

    /// Sample the newest frame for black bars at most twice a second.
    fn update_video_crop(&mut self) {
        if !self.video_auto_crop {
            return;
        }
        let due = self
            .video_crop_sampled_at
            .is_none_or(|at| at.elapsed() >= Duration::from_millis(500));
        if !due {
            return;
        }
        let Some(frame) = self.video_frame.as_ref() else {
            return;
        };
        self.video_crop_sampled_at = Some(Instant::now());
        if let Some(sample) = fritz_tv_playback::detect_black_bars(frame) {
            self.video_crop = self.video_crop_tracker.observe(sample);
        }
    }

    fn video_crop_fractions(&self) -> [f32; 4] {
        match self.video_frame.as_ref() {
            Some(frame) => crop_fractions(self.video_crop, frame.width, frame.height),
            None => [0.0, 0.0, 1.0, 1.0],
        }
    }

    fn video_adjustments(&self) -> VideoAdjustments {
        VideoAdjustments {
            brightness: self.video_brightness,
            contrast: self.video_contrast,
            gamma: self.video_gamma,
            zoom: self.video_zoom,
            aspect_mode: video_aspect_mode(&self.video_aspect_ratio),
            crop: self.video_crop_fractions(),
        }
    }

    fn recordings_page(&self) -> Element<'_, Message> {
        let now = chrono::Utc::now().timestamp();
        let bitrate_mbps = self
            .recording_bitrate_mbps
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|rate| (0.5..=100.0).contains(rate))
            .unwrap_or(8.0);
        const START_MARGIN: i64 = RECORDING_PRE_ROLL_SECONDS;
        const END_MARGIN: i64 = RECORDING_POST_ROLL_SECONDS;
        let mut rule_rows =
            widget::column::with_capacity(self.recording_rules.len().max(1)).spacing(8);
        let mut upcoming_rows = widget::column::with_capacity(32).spacing(8);
        let mut count = 0usize;
        let mut total_bytes = 0u128;

        for rule in &self.recording_rules {
            let matching: Vec<_> = self
                .programmes
                .iter()
                .filter(|programme| {
                    programme.start > now
                        && recording_title_matches(&rule.search_title, &programme.title)
                        && rule
                            .weekday
                            .is_none_or(|day| local_weekday(programme.start) == day)
                        && normalize_epg_channel_name(&programme.channel_id)
                            == normalize_epg_channel_name(&rule.channel_id)
                })
                .collect();
            rule_rows = rule_rows.push(
                widget::container(
                    widget::row::with_capacity(3)
                        .push(
                            widget::column::with_capacity(2)
                                .push(widget::text::body(&rule.title))
                                .push(widget::text::caption(&rule.channel_id))
                                .width(Length::Fill)
                                .spacing(2),
                        )
                        .push(widget::text::caption(format!(
                            "{} future match(es)",
                            matching.len()
                        )))
                        .push(
                            widget::button::text("Edit").on_press(Message::EditSeriesRecording(
                                rule.channel_id.clone(),
                                rule.title.clone(),
                            )),
                        )
                        .push(widget::button::text("Remove").on_press(
                            Message::RemoveSeriesRecording(
                                rule.channel_id.clone(),
                                rule.title.clone(),
                            ),
                        ))
                        .spacing(10)
                        .align_y(Alignment::Center),
                )
                .padding(10),
            );

            for programme in matching {
                count += 1;
                let padded_duration = programme
                    .end
                    .saturating_sub(programme.start)
                    .saturating_add(START_MARGIN + END_MARGIN)
                    .max(0) as f64;
                let estimated_bytes = (padded_duration * bitrate_mbps * 1_000_000.0 / 8.0)
                    .max(0.0)
                    .min(u64::MAX as f64) as u64;
                total_bytes = total_bytes.saturating_add(estimated_bytes as u128);
                let estimated_size = format_storage_size(estimated_bytes);
                let start = chrono::DateTime::from_timestamp(
                    programme.start.saturating_sub(START_MARGIN),
                    0,
                )
                .map(|dt| {
                    dt.with_timezone(&chrono::Local)
                        .format("%a %d %b · %H:%M")
                        .to_string()
                })
                .unwrap_or_else(|| "Time unavailable".into());
                let end =
                    chrono::DateTime::from_timestamp(programme.end.saturating_add(END_MARGIN), 0)
                        .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                        .unwrap_or_else(|| "--:--".into());
                upcoming_rows = upcoming_rows.push(
                    widget::container(
                        widget::row::with_capacity(2)
                            .push(
                                widget::column::with_capacity(3)
                                    .push(widget::text::body(&programme.title))
                                    .push(widget::text::caption(format!(
                                        "{} · {start}–{end}",
                                        rule.channel_id
                                    )))
                                    .push(widget::text::caption("15 min early · 30 min late"))
                                    .width(Length::Fill)
                                    .spacing(2),
                            )
                            .push(widget::text::caption(format!("~{estimated_size}")))
                            .spacing(16)
                            .align_y(Alignment::Center),
                    )
                    .padding(10),
                );
            }
        }

        let mut scheduled_rows =
            widget::column::with_capacity(self.scheduled_recordings.len().max(1)).spacing(8);
        if self.scheduled_recordings.is_empty() {
            scheduled_rows = scheduled_rows.push(widget::text::caption("No scheduled recordings."));
        } else {
            for job in &self.scheduled_recordings {
                let start = chrono::DateTime::from_timestamp(job.starts_at, 0)
                    .map(|dt| {
                        dt.with_timezone(&chrono::Local)
                            .format("%a %d %b · %H:%M")
                            .to_string()
                    })
                    .unwrap_or_else(|| "Time unavailable".into());
                let countdown = job
                    .starts_at
                    .saturating_sub(job.pre_roll_seconds)
                    .saturating_sub(now);
                let state = match job.status.as_str() {
                    "pending" => format!(
                        "Starts in {:02}:{:02} · 15 min lead-in",
                        countdown.max(0) / 60,
                        countdown.max(0) % 60
                    ),
                    "starting" => "Starting · acquiring spare tuner".into(),
                    "recording" => "Recording".into(),
                    "completed" => "Completed".into(),
                    "missed" => "Missed · app was not running".into(),
                    "interrupted" => "Interrupted".into(),
                    "failed" => format!(
                        "Failed · {}",
                        job.error.as_deref().unwrap_or("unknown error")
                    ),
                    other => other.to_owned(),
                };
                let mut row = widget::row::with_capacity(2).push(
                    widget::column::with_capacity(3)
                        .push(widget::text::body(&job.title))
                        .push(widget::text::caption(format!(
                            "{} · {start}",
                            job.channel_id
                        )))
                        .push(widget::text::caption(state))
                        .width(Length::Fill)
                        .spacing(2),
                );
                if job.status == "pending" {
                    row = row.push(
                        widget::button::text("Cancel")
                            .on_press(Message::CancelScheduledRecording(job.programme_id.clone())),
                    );
                }
                scheduled_rows = scheduled_rows.push(
                    widget::container(row.align_y(Alignment::Center).spacing(10)).padding([8, 10]),
                );
            }
        }

        let saved_recordings = crate::recording::list_recordings();
        let saved_recording_count = saved_recordings.len();
        let mut saved_rows =
            widget::column::with_capacity(saved_recordings.len().max(1)).spacing(6);
        if saved_recordings.is_empty() {
            saved_rows = saved_rows.push(widget::text::caption("No completed recordings yet."));
        } else {
            for (filename, bytes) in saved_recordings {
                let title = filename
                    .strip_suffix(".partial.ts")
                    .or_else(|| filename.strip_suffix(".ts"))
                    .or_else(|| filename.strip_suffix(".part"))
                    .unwrap_or(&filename);
                let row: Element<'_, Message> =
                    if self.recording_editing.as_deref() == Some(filename.as_str()) {
                        widget::column::with_capacity(2)
                            .push(
                                widget::text_input("Recording title", &self.recording_edit_title)
                                    .on_input(Message::RecordingEditTitleChanged)
                                    .width(Length::Fill),
                            )
                            .push(
                                widget::row::with_capacity(2)
                                    .push(
                                        widget::button::text("Save title")
                                            .on_press(Message::SaveRecordingTitle),
                                    )
                                    .push(
                                        widget::button::text("Cancel")
                                            .on_press(Message::CancelRecordingEdit),
                                    )
                                    .spacing(8),
                            )
                            .spacing(6)
                            .into()
                    } else {
                        let active_capture = self.recording_active
                            && self
                                .recording_current_path
                                .lock()
                                .ok()
                                .and_then(|path| {
                                    path.as_ref()
                                        .and_then(|path| path.file_name())
                                        .and_then(|name| name.to_str())
                                        .map(|name| name == filename.as_str())
                                })
                                .unwrap_or(false);
                        let renameable =
                            filename.ends_with(".ts") && !filename.ends_with(".partial.ts");
                        let mut controls = widget::row::with_capacity(3)
                            .push(
                                widget::column::with_capacity(2)
                                    .push(widget::text::body(title.to_owned()))
                                    .push(widget::text::caption(if active_capture {
                                        format!("{} · Recording", format_storage_size(bytes))
                                    } else {
                                        format_storage_size(bytes)
                                    }))
                                    .width(Length::Fill)
                                    .spacing(2),
                            )
                            .push(
                                widget::button::text("▶")
                                    .on_press(Message::PlayRecording(filename.clone())),
                            );
                        if !active_capture {
                            if renameable {
                                controls = controls.push(
                                    widget::button::text("✎")
                                        .on_press(Message::EditRecording(filename.clone())),
                                );
                            }
                            controls = controls.push(
                                widget::button::text("×")
                                    .on_press(Message::DeleteRecording(filename.clone())),
                            );
                        }
                        controls.align_y(Alignment::Center).into()
                    };
                saved_rows = saved_rows.push(widget::container(row).padding(10));
            }
        }

        let recording_status = self
            .recording_status
            .lock()
            .map(|value| value.clone())
            .unwrap_or_else(|_| "Recording status unavailable".into());
        let recording_controls: Element<'_, Message> = if self.recording_active {
            widget::row::with_capacity(2)
                .push(widget::text::body(recording_status).width(Length::Fill))
                .push(widget::button::text("■  Stop recording").on_press(Message::StopRecording))
                .align_y(Alignment::Center)
                .into()
        } else {
            widget::text::body(recording_status).into()
        };

        let mut content = widget::column::with_capacity(14)
            .push(widget::text::title1("Recordings"))
            .push(widget::text::caption(format!(
                "{} saved recording(s) · {} series rule(s)",
                saved_recording_count,
                self.recording_rules.len()
            )))
            .push(
                widget::container(
                    widget::column::with_capacity(2)
                        .push(widget::text::title3("Current recording"))
                        .push(recording_controls)
                        .padding(12),
                )
                .width(Length::Fill),
            );
        if self.recording_playback_active {
            let filename = self
                .recording_playback_filename
                .as_deref()
                .unwrap_or("Recording");
            let behind = self
                .recording_playback_cursor
                .lock()
                .ok()
                .and_then(|slot| {
                    slot.as_ref()
                        .and_then(|cursor| cursor.behind_live_seconds().ok())
                })
                .unwrap_or(0);
            let behind = self
                .player
                .as_ref()
                .and_then(Player::recording_progress)
                .map(|(_, _, behind)| behind)
                .unwrap_or(behind);
            let delay = if behind == 0 {
                "At the latest recorded data".to_owned()
            } else {
                format!("Behind file end · {:02}:{:02}", behind / 60, behind % 60)
            };
            let mut controls = widget::row::with_capacity(6)
                .push(
                    widget::column::with_capacity(2)
                        .push(widget::text::body(filename))
                        .push(widget::text::caption(delay))
                        .width(Length::Fill)
                        .spacing(2),
                )
                .push(
                    widget::button::text(if self.playback_paused { "▶" } else { "Ⅱ" })
                        .on_press(Message::TogglePlaybackPause),
                )
                .push(widget::button::text("−30s").on_press(Message::SeekRecording(-30)))
                .push(widget::button::text("+30s").on_press(Message::SeekRecording(30)));
            if self.recording_playback_growing.load(Ordering::Acquire) {
                controls =
                    controls.push(widget::button::text("◉").on_press(Message::RecordingGoLive));
            }
            controls = controls
                .push(widget::button::text("⏹").on_press(Message::StopRecordingPlayback))
                .spacing(6)
                .align_y(Alignment::Center);
            content = content.push(
                widget::container(controls)
                    .width(Length::Fill)
                    .padding([8, 12]),
            );
        }
        content = content
            .push(widget::text::title3("Scheduled recordings"))
            .push(widget::text::caption("The app must remain running. A separate DVB-C tuner is required; live viewing is never interrupted."))
            .push(widget::scrollable(scheduled_rows).height(Length::Fixed(160.0)))
            .push(widget::text::title3("Recording library"))
            .push(widget::text::caption("Edit a title to rename the recording file. The video stream is not modified."))
            .push(widget::scrollable(saved_rows).height(Length::Fixed(220.0)))
            .push(widget::text::title3("Series rules"))
            .push(widget::text::caption(format!("{} saved rule(s)", self.recording_rules.len())));
        if let Some(draft) = &self.series_rule_draft {
            let weekdays = vec![
                "Every day".to_owned(),
                "Monday".to_owned(),
                "Tuesday".to_owned(),
                "Wednesday".to_owned(),
                "Thursday".to_owned(),
                "Friday".to_owned(),
                "Saturday".to_owned(),
                "Sunday".to_owned(),
            ];
            content = content.push(
                widget::container(
                    widget::column::with_capacity(5)
                        .push(widget::text::title3("Series recording rule"))
                        .push(widget::text::caption(format!(
                            "Channel: {}",
                            draft.channel_id
                        )))
                        .push(
                            widget::text_input("Search title", &draft.search_title)
                                .on_input(Message::SeriesRuleSearchTitleChanged)
                                .width(Length::Fill),
                        )
                        .push(
                            cosmic::iced::widget::pick_list(
                                weekdays,
                                Some(draft.weekday.clone()),
                                Message::SeriesRuleWeekdayChanged,
                            )
                            .placeholder("Recording days")
                            .width(Length::Fill),
                        )
                        .push(
                            widget::row::with_capacity(2)
                                .push(
                                    widget::button::text("Save rule")
                                        .on_press(Message::SaveSeriesRule),
                                )
                                .push(
                                    widget::button::text("Cancel")
                                        .on_press(Message::CancelSeriesRule),
                                )
                                .spacing(8),
                        )
                        .spacing(8),
                )
                .padding([10, 12])
                .width(Length::Fill),
            );
        }
        if self.recording_rules.is_empty() {
            content = content.push(widget::text::body(
                "No series rules saved. Open programme information on a show and choose Record all future occurrences."
            ));
        } else {
            content = content.push(widget::scrollable(rule_rows).height(Length::Fixed(150.0)));
        }
        content = content
            .push(widget::text::title3("Upcoming recording windows"))
            .push(widget::text::caption(format!("{count} future EPG occurrence(s) · estimated storage {total_size_placeholder}", total_size_placeholder = format_storage_size(total_bytes.min(u64::MAX as u128) as u64))))
            .push(widget::text::caption(format!("Estimates use {bitrate_mbps:.1} Mbps and include a 5-minute pre-roll plus a 10-minute post-roll.")));
        if count == 0 {
            content = content.push(widget::text::body(
                "No matching future EPG occurrences are currently available. Saved rules remain available for future guide updates."
            ));
        } else {
            content = content.push(widget::scrollable(upcoming_rows).height(Length::Fill));
        }
        content.push(widget::text::caption("Series rules automatically schedule matching future DVB-C programmes with a 5-minute pre-roll and 10-minute post-roll. Keep the app running for capture; recordings require a spare FRITZ!Box tuner. Manual recordings capture the DVB-C transport stream directly without transcoding."))
            .spacing(12).height(Length::Fill).into()
    }

    fn log_page(&self) -> Element<'_, Message> {
        const VISIBLE_LOG_ENTRIES: usize = 100;
        let filter = self.log_filter.trim().to_lowercase();
        let filter_groups: Vec<Vec<&str>> = filter
            .split('|')
            .map(|group| {
                group
                    .split('+')
                    .map(str::trim)
                    .filter(|term| !term.is_empty())
                    .collect()
            })
            .filter(|terms: &Vec<&str>| !terms.is_empty())
            .collect();
        let matching_entries: Vec<&String> = self
            .log_entries
            .iter()
            .filter(|entry| {
                filter_groups.is_empty() || {
                    let entry = entry.to_lowercase();
                    filter_groups
                        .iter()
                        .any(|terms| terms.iter().all(|term| entry.contains(term)))
                }
            })
            .collect();
        let visible_entries = matching_entries
            .iter()
            .rev()
            .take(VISIBLE_LOG_ENTRIES)
            .rev();
        let mut entries =
            widget::column::with_capacity(matching_entries.len().clamp(1, VISIBLE_LOG_ENTRIES))
                .spacing(8);
        if self.log_entries.is_empty() {
            entries = entries.push(widget::text::body("No activity recorded yet."));
        } else if matching_entries.is_empty() {
            entries = entries.push(widget::text::body("No matching log entries."));
        } else {
            for entry in visible_entries {
                entries = entries.push(widget::text::body(*entry));
            }
        }
        widget::column::with_capacity(5)
            .push(
                widget::row::with_capacity(3)
                    .push(widget::text::title1("Activity log"))
                    .push(cosmic::iced::widget::Space::new().width(Length::Fill))
                    .push(widget::button::text("Clear log").on_press(Message::ClearLog))
                    .align_y(Alignment::Center),
            )
            .push(
                cosmic::iced::widget::pick_list(
                    vec![
                        "All entries".to_owned(),
                        "Playback recovery".to_owned(),
                        "RTP and transport".to_owned(),
                        "Video and decoder".to_owned(),
                        "Errors and warnings".to_owned(),
                    ],
                    match self.log_filter.as_str() {
                        "" => Some("All entries".to_owned()),
                        "Recovery|video stalled|RTP stopped|no RTP" => {
                            Some("Playback recovery".to_owned())
                        }
                        "RTP|continuity|transport|no RTP" => Some("RTP and transport".to_owned()),
                        "video stalled|Watching tuner|GStreamer|decoder" => {
                            Some("Video and decoder".to_owned())
                        }
                        "error|failed|failure|warning|timeout" => {
                            Some("Errors and warnings".to_owned())
                        }
                        _ => None,
                    },
                    Message::LogFilterPresetSelected,
                )
                .placeholder("Common filters")
                .width(Length::Fill),
            )
            .push(
                widget::text_input("Filter log (OR: |, AND: +)", &self.log_filter)
                    .on_input(Message::LogFilterChanged)
                    .width(Length::Fill),
            )
            .push(
                widget::row::with_capacity(3)
                    .push(
                        widget::text_input("Lines", &self.log_copy_lines)
                            .on_input(Message::LogCopyLinesChanged)
                            .width(Length::Fixed(90.0)),
                    )
                    .push(
                        widget::button::text("Copy last lines").on_press(Message::CopyLogLastLines),
                    )
                    .spacing(8)
                    .align_y(Alignment::Center),
            )
            .push(
                widget::row::with_capacity(3)
                    .push(
                        widget::text_input("Minutes", &self.log_copy_minutes)
                            .on_input(Message::LogCopyMinutesChanged)
                            .width(Length::Fixed(90.0)),
                    )
                    .push(
                        widget::button::text("Copy last minutes")
                            .on_press(Message::CopyLogLastMinutes),
                    )
                    .spacing(8)
                    .align_y(Alignment::Center),
            )
            .push(widget::text::caption(format!(
                "Showing {} of {} matching entries ({} retained).",
                matching_entries.len().min(VISIBLE_LOG_ENTRIES),
                matching_entries.len(),
                self.log_entries.len()
            )))
            .push(widget::scrollable(entries).height(Length::Fill))
            .spacing(12)
            .height(Length::Fill)
            .into()
    }

    fn teletext_page(&self) -> Element<'_, Message> {
        if !self.teletext_enabled {
            return widget::container(widget::text::body("Teletext is disabled in Settings."))
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .into();
        }
        // The shared workspace surface already provides the live video beneath
        // this page. Only the decoded Teletext layer belongs in this content area.
        let mut display = cosmic::iced::widget::Stack::new()
            .width(Length::Fill)
            .height(Length::Fill);
        if let Some(image) = &self.teletext_image {
            display = display.push(video_image_view(image));
        } else {
            display = display.push(
                widget::container(widget::text::title3("Waiting for broadcast Teletext page…"))
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill),
            );
        }
        widget::column::with_capacity(2)
            .push(
                widget::container(self.teletext_navigation_controls())
                    .width(Length::Fill)
                    .padding([8, 10])
                    .style(|_| {
                        widget::container::Style::default().background(glass_background(0.62))
                    }),
            )
            .push(
                widget::container(display)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill),
            )
            .spacing(8)
            .height(Length::Fill)
            .into()
    }

    fn teletext_navigation_controls(&self) -> Element<'_, Message> {
        let common_pages = vec![
            "Index 100".to_owned(),
            "News 200".to_owned(),
            "Sport 300".to_owned(),
            "Weather 400".to_owned(),
            "Subtitles 888".to_owned(),
        ];
        let selected_common_page = match self.teletext_page.parse::<u16>().ok() {
            Some(100) => Some("Index 100".to_owned()),
            Some(200) => Some("News 200".to_owned()),
            Some(300) => Some("Sport 300".to_owned()),
            Some(400) => Some("Weather 400".to_owned()),
            Some(888) => Some("Subtitles 888".to_owned()),
            _ => None,
        };
        let mut controls = widget::row::with_capacity(10)
            .push(playbar_tooltip(
                widget::button::text("Live TV").on_press(Message::SelectPage(Page::Tv)),
                "Return to Live TV",
            ))
            .push(playbar_tooltip(
                widget::button::text("−").on_press(Message::TeletextPreviousPage),
                "Previous Teletext page",
            ))
            .push(
                widget::text_input("Page", &self.teletext_page)
                    .on_input(Message::TeletextPageChanged)
                    .width(Length::Fixed(64.0)),
            )
            .push(playbar_tooltip(
                widget::button::text("+").on_press(Message::TeletextNextPage),
                "Next Teletext page",
            ))
            .push(playbar_tooltip(
                widget::button::text("Go").on_press(
                    self.teletext_page
                        .trim()
                        .parse::<u16>()
                        .ok()
                        .filter(|page| (100..=899).contains(page))
                        .map(Message::SetTeletextPage)
                        .unwrap_or(Message::Noop),
                ),
                "Go to Teletext page",
            ))
            .push(
                cosmic::iced::widget::pick_list(
                    common_pages,
                    selected_common_page,
                    Message::TeletextCommonPageChanged,
                )
                .placeholder("Common pages")
                .width(Length::Fixed(150.0)),
            );
        if !self.player.as_ref().is_some_and(Player::is_vlc_active) {
            controls = controls
                .push(
                    widget::text_input("Subpage", &self.teletext_subpage)
                        .on_input(Message::TeletextSubpageChanged)
                        .width(Length::Fixed(76.0)),
                )
                .push(playbar_tooltip(
                    widget::button::text("Apply").on_press(Message::ApplyTeletextSubpage),
                    "Apply subpage; leave blank to show all subpages",
                ))
                .push(widget::text::caption(format!("{:.1}×", self.teletext_zoom)))
                .push(
                    widget::slider(1.0..=2.0, self.teletext_zoom, Message::TeletextZoomChanged)
                        .width(Length::Fixed(100.0)),
                );
        }
        controls
            .push(playbar_tooltip(
                widget::button::text(if self.teletext_transparent {
                    "Opaque"
                } else {
                    "Transparent"
                })
                .on_press(Message::ToggleTeletextTransparency),
                if self.teletext_transparent {
                    "Make Teletext opaque"
                } else {
                    "Make Teletext transparent"
                },
            ))
            .spacing(5)
            .into()
    }

    fn tv_page_heading(&self) -> Element<'_, Message> {
        // Channel identity is already shown by the logo in the playbar.
        widget::container(cosmic::iced::widget::Space::new())
            .height(Length::Fixed(0.0))
            .into()
    }

    fn apply_saved_channel_order(&mut self) {
        apply_channel_order(&mut self.tv_channels);
    }

    /// Log first-tune milestones as the UI observes them, until timing finishes.
    fn poll_first_tune_timing(&mut self) {
        let Some(timing) = self.first_tune_timing else {
            return;
        };
        let ready = self.satip_tuner_ready.load(Ordering::Acquire);
        let rtp_at = self
            .satip_rtp_activity
            .lock()
            .ok()
            .and_then(|activity| *activity);
        let live_offset = self
            .timeshift_store
            .as_ref()
            .and_then(|store| store.window().ok())
            .map_or(0, |window| window.live_offset);
        let frame_shown = self.video_frame.is_some();
        let (timing, lines, finished) = advance_first_tune_timing(
            timing,
            Instant::now(),
            ready,
            rtp_at,
            live_offset,
            frame_shown,
        );
        let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        for line in lines {
            self.log_entries.push(format!("{stamp}  {line}"));
        }
        self.first_tune_timing = if finished { None } else { Some(timing) };
    }

    fn channel_visible(&self, url: &str) -> bool {
        self.channel_filter.allows(self.favorite_urls.contains(url))
    }

    fn toggle_favorite_url(&mut self, url: &str) {
        if !self.favorite_urls.insert(url.to_owned()) {
            self.favorite_urls.remove(url);
        }
        self.status = match save_favorite_urls(&self.favorite_urls) {
            Ok(()) if self.favorite_urls.contains(url) => "Channel added to favourites.".into(),
            Ok(()) => "Channel removed from favourites.".into(),
            Err(error) => format!("Could not save favourites: {error}"),
        };
    }

    fn move_channel_to(&mut self, page: Page, from: usize, to: usize) {
        let filter = self.channel_filter;
        let favorites = &self.favorite_urls;
        if page != Page::Tv {
            return;
        }
        let channels = &mut self.tv_channels;
        if from >= channels.len() || to >= channels.len() || from == to {
            return;
        }
        let selected_url = if self.selected_channel_page == Some(page) {
            self.selected_channel
                .and_then(|index| channels.get(index))
                .map(|channel| channel.url.clone())
        } else {
            None
        };
        if filter != ChannelFilter::All {
            let slots: Vec<usize> = channels
                .iter()
                .enumerate()
                .filter(|(_, channel)| filter.allows(favorites.contains(&channel.url)))
                .map(|(index, _)| index)
                .collect();
            let Some(from_position) = slots.iter().position(|index| *index == from) else {
                return;
            };
            let Some(to_position) = slots.iter().position(|index| *index == to) else {
                return;
            };
            let mut visible: Vec<ChannelEntry> =
                slots.iter().map(|index| channels[*index].clone()).collect();
            let moved = visible.remove(from_position);
            visible.insert(to_position, moved);
            for (slot, channel) in slots.into_iter().zip(visible) {
                channels[slot] = channel;
            }
        } else {
            let channel = channels.remove(from);
            channels.insert(to, channel);
        }
        if let Some(url) = selected_url {
            self.selected_channel = channels.iter().position(|channel| channel.url == url);
        }
        let urls: Vec<String> = channels.iter().map(|channel| channel.url.clone()).collect();
        self.status = match save_channel_order(&urls) {
            Ok(()) => "Channel order saved.".into(),
            Err(error) => format!("Could not save channel order: {error}"),
        };
    }

    fn channel_list<'a>(
        &'a self,
        channels: &'a [ChannelEntry],
        page: Page,
    ) -> Element<'a, Message> {
        const RAIL_WIDTH: f32 = 196.0;
        const CARD_WIDTH: f32 = 180.0;
        const CARD_HEIGHT: f32 = 76.0;
        const LOGO_WIDTH: f32 = 160.0;
        const LOGO_HEIGHT: f32 = 60.0;

        let mut list = widget::column::with_capacity(channels.len().max(1))
            .width(Length::Fixed(RAIL_WIDTH))
            .spacing(6);
        if channels.is_empty() {
            list = list.push(widget::text::body(
                "No channels loaded. Import an M3U or M3U8 playlist to get started.",
            ));
        } else {
            if self.channel_filter == ChannelFilter::Favorites
                && !channels
                    .iter()
                    .any(|channel| self.favorite_urls.contains(&channel.url))
            {
                list = list.push(widget::text::body(
                    "No favourites yet. Right-click a channel logo to add one.",
                ));
            } else if self.channel_filter == ChannelFilter::NotFavorites
                && channels
                    .iter()
                    .all(|channel| self.favorite_urls.contains(&channel.url))
            {
                list = list.push(widget::text::body("Every channel is a favourite."));
            }
            for (index, channel) in channels
                .iter()
                .enumerate()
                .filter(|(_, channel)| self.channel_visible(&channel.url))
            {
                let logo: Element<'_, Message> = if let Some(path) = channel.logo.as_deref() {
                    let handle = cosmic::iced::widget::image::Handle::from_path(path.to_owned());
                    widget::container(
                        widget::image(handle)
                            .width(Length::Fixed(LOGO_WIDTH))
                            .height(Length::Fixed(LOGO_HEIGHT))
                            .content_fit(cosmic::iced::ContentFit::Contain),
                    )
                    .width(Length::Fixed(CARD_WIDTH))
                    .height(Length::Fixed(CARD_HEIGHT))
                    .center_x(Length::Fill)
                    .center_y(Length::Fill)
                    .into()
                } else {
                    widget::container(widget::text::body(&channel.name))
                        .width(Length::Fixed(CARD_WIDTH))
                        .height(Length::Fixed(CARD_HEIGHT))
                        .center_x(Length::Fill)
                        .center_y(Length::Fill)
                        .into()
                };
                let is_drop_target =
                    self.drag_target == Some((page, index)) && self.drag_source.is_some();
                let is_drag_source = self.drag_source == Some((page, index));
                let now = chrono::Utc::now().timestamp();
                let candidates = self.programme_candidates(channel);
                let current = candidates
                    .iter()
                    .filter_map(|programme_index| self.programmes.get(*programme_index))
                    .filter(|programme| {
                        programme_matches_channel(programme, channel) && programme.contains(now)
                    })
                    .max_by_key(|programme| (programme.end, programme.start));
                let next = candidates
                    .iter()
                    .filter_map(|programme_index| self.programmes.get(*programme_index))
                    .filter(|programme| {
                        programme_matches_channel(programme, channel) && programme.start >= now
                    })
                    .min_by_key(|programme| programme.start);
                let current_text = current
                    .map(|programme| {
                        let start = chrono::DateTime::from_timestamp(programme.start, 0)
                            .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                            .unwrap_or_else(|| "—".into());
                        format!("{} ({start})", programme.title)
                    })
                    .unwrap_or_else(|| "—".into());
                let next_text = next
                    .map(|programme| {
                        let start = chrono::DateTime::from_timestamp(programme.start, 0)
                            .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                            .unwrap_or_else(|| "—".into());
                        format!("{} ({start})", programme.title)
                    })
                    .unwrap_or_else(|| "—".into());
                let accent: cosmic::iced::Color =
                    cosmic::theme::active().cosmic().accent_color().into();
                let draggable_logo: Element<'_, Message> = widget::tooltip(
                    widget::mouse_area(logo)
                        .on_press(Message::StartChannelDrag(page, index))
                        .on_enter(Message::HoverChannelDrop(page, index))
                        .on_release(Message::DropChannel(page, index))
                        .on_right_press(Message::FavoriteRightPress(page, channel.url.clone()))
                        .on_right_release(Message::FavoriteRightRelease(page, channel.url.clone())),
                    widget::container(
                        widget::column::with_capacity(4)
                            .push(widget::text::body(channel.name.clone()))
                            .push(widget::text::caption(format!("Show: {current_text}")))
                            .push(widget::text::caption(format!("Next: {next_text}")))
                            .push(widget::text::caption(
                                "Right-click to add or remove a favourite",
                            ))
                            .spacing(3),
                    )
                    .padding([6, 9])
                    .style(|_| {
                        widget::container::Style::default()
                            .background(cosmic::iced::Background::Color(
                                cosmic::iced::Color::from_rgba(0.055, 0.075, 0.095, 0.82),
                            ))
                            .border(cosmic::iced::Border {
                                color: cosmic::iced::Color::from_rgba(1.0, 1.0, 1.0, 0.24),
                                width: 1.0,
                                radius: 8.0.into(),
                            })
                    }),
                    widget::tooltip::Position::FollowCursor,
                )
                .into();
                let channel_card = widget::container(draggable_logo)
                    .width(Length::Fixed(CARD_WIDTH))
                    .height(Length::Fixed(CARD_HEIGHT))
                    .padding(0)
                    .style(move |_| {
                        let glass = cosmic::iced::Color::from_rgba(1.0, 1.0, 1.0, 0.34);
                        let style = widget::container::Style::default()
                            .background(cosmic::iced::Background::Color(glass))
                            .border(cosmic::iced::Border {
                                color: accent.scale_alpha(0.30),
                                width: 1.0,
                                radius: 8.0.into(),
                            });
                        if is_drop_target {
                            style
                                .background(cosmic::iced::Background::Color(
                                    accent.scale_alpha(0.22),
                                ))
                                .border(cosmic::iced::Border {
                                    color: accent,
                                    width: 2.0,
                                    radius: 8.0.into(),
                                })
                        } else if is_drag_source {
                            style
                                .background(cosmic::iced::Background::Color(
                                    accent.scale_alpha(0.16),
                                ))
                                .border(cosmic::iced::Border {
                                    color: accent.scale_alpha(0.75),
                                    width: 1.0,
                                    radius: 8.0.into(),
                                })
                        } else {
                            style
                        }
                    });
                list = list.push(channel_card);
            }
        }

        widget::scrollable(list).into()
    }

    fn channel_page<'a>(
        &'a self,
        channels: &'a [ChannelEntry],
        toolbar: Element<'a, Message>,
        playbar: Option<Element<'a, Message>>,
        status: Option<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        const RAIL_WIDTH: f32 = 196.0;
        let list = self.channel_list(channels, Page::Tv);

        let preview_content: Element<'_, Message> = if self.teletext_visible {
            // Keep the live video as the base layer. Teletext pixels with zero
            // alpha then reveal the moving picture underneath in transparent mode.
            let mut teletext_stack = cosmic::iced::widget::Stack::new()
                .width(Length::Fill)
                .height(Length::Fill);
            if let Some(frame) = &self.video_frame {
                teletext_stack =
                    teletext_stack.push(video_shader_view(frame, true, self.video_adjustments()));
            }
            if let Some(tiles) = &self.teletext_image {
                teletext_stack = teletext_stack.push(video_image_view(tiles));
            }
            teletext_stack.into()
        } else if let Some(frame) = &self.video_frame {
            video_shader_view(frame, true, self.video_adjustments())
        } else {
            // Keep the preview surface visually clean while idle or tuning.
            widget::container(cosmic::iced::widget::Space::new())
                .width(Length::Fill)
                .height(Length::Fill)
                .into()
        };

        // Render programme information as a true overlay over the live
        // preview. The Info button controls this in windowed mode as well as
        // fullscreen; it must not consume a separate row beside the video.
        let mut preview_stack = cosmic::iced::widget::Stack::new()
            .push(preview_content)
            .width(Length::Fill)
            .height(Length::Fill);
        if self.playback_active
            && self.selected_channel_page == Some(Page::Tv)
            && self
                .last_video_frame_at
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(5))
        {
            let channel = self
                .selected_channel
                .and_then(|index| self.tv_channels.get(index));
            const BUFFER_SPINNER: [&str; 8] = ["◐", "◓", "◑", "◒", "◐", "◓", "◑", "◒"];
            let mut indicator = widget::column::with_capacity(3)
                .spacing(8)
                .align_x(Alignment::Center)
                .push(widget::text::title1(
                    BUFFER_SPINNER[self.buffering_animation_frame % BUFFER_SPINNER.len()],
                ))
                .push(widget::text::title3("Buffering…"));
            if let Some(channel) = channel {
                indicator = indicator.push(widget::text::title2(&channel.name));
            }
            let logo_panel = widget::container(indicator)
                .padding([16, 22])
                .width(Length::Shrink)
                .style(|_| {
                    widget::container::Style::default()
                        .background(cosmic::iced::Background::Color(
                            cosmic::iced::Color::from_rgba(0.10, 0.12, 0.14, 0.58),
                        ))
                        .border(cosmic::iced::Border {
                            color: cosmic::iced::Color::from_rgba(0.72, 0.78, 0.84, 0.24),
                            width: 1.0,
                            radius: 16.0.into(),
                        })
                });
            let overlay: Element<'_, Message> = widget::container(logo_panel)
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .into();
            preview_stack = preview_stack.push(overlay);
        }
        if self
            .volume_indicator_until
            .is_some_and(|deadline| Instant::now() < deadline)
        {
            let percent = (self.volume * 100.0).round() as u32;
            let filled = ((percent as usize * 16) / 100).min(16);
            let meter = format!("{}{}", "▰".repeat(filled), "▱".repeat(16 - filled));
            let indicator: Element<'_, Message> = widget::container(widget::text::title3(format!(
                "{}  {percent}%  {meter}",
                if self.muted { "🔇" } else { "🔊" }
            )))
            .padding([10, 16])
            .into();
            let overlay: Element<'_, Message> = widget::container(indicator)
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::Center)
                .align_y(Alignment::Start)
                .padding(12)
                .into();
            preview_stack = preview_stack.push(overlay);
        }
        if self.overlays_visible
            && self.programme_info_visible
            && self.selected_channel_page == Some(Page::Tv)
            && self.video_frame.is_some()
            && self
                .last_video_frame_at
                .is_some_and(|at| at.elapsed() < Duration::from_secs(3))
        {
            let overlay: Element<'_, Message> = widget::container(self.programme_info_overlay())
                .width(Length::Fill)
                .height(Length::Fill)
                .align_y(Alignment::End)
                .into();
            preview_stack = preview_stack.push(overlay);
        }
        // Keep playback controls and the optional diagnostics bar over the
        // moving picture. A translucent glass surface preserves video visibility
        // while keeping the controls legible.
        let mut controls = widget::column::with_capacity(2).spacing(6);
        if let Some(playbar) = playbar {
            controls = controls.push(playbar);
        }
        if let Some(status) = status {
            controls = controls.push(status);
        }
        let bottom_overlay = widget::container(controls).width(Length::Fill).style(|_| {
            widget::container::Style::default()
                .background(cosmic::iced::Background::Color(
                    cosmic::iced::Color::from_rgba(0.055, 0.075, 0.095, 0.48),
                ))
                .border(cosmic::iced::Border {
                    color: cosmic::iced::Color::from_rgba(1.0, 1.0, 1.0, 0.24),
                    width: 1.0,
                    radius: 14.0.into(),
                })
        });
        if self.overlays_visible
            && self.playback_active
            && (self.selected_channel_page == Some(Page::Tv) || self.recording_playback_active)
        {
            let overlay: Element<'_, Message> = widget::container(bottom_overlay)
                .width(Length::Fill)
                .height(Length::Fill)
                .align_y(Alignment::End)
                .padding(12)
                .into();
            preview_stack = preview_stack.push(overlay);
        }
        let preview: Element<'_, Message> = widget::container(preview_stack)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(Alignment::Start)
            .into();

        // The channel browser is a full-height left rail. All TV workspace
        // controls and the live picture occupy the flexible area to its right.
        let mut right = widget::column::with_capacity(8).push(toolbar);
        // The live picture starts directly below the page tabs. Keep labels
        // and secondary controls beneath it so they never push video down.
        right = right.push(
            widget::container(preview)
                .width(Length::Fill)
                .height(Length::FillPortion(8))
                .align_x(Alignment::Center)
                .align_y(Alignment::Start),
        );
        right = right.push(self.tv_page_heading());
        widget::row::with_capacity(2)
            .push(
                widget::container(list)
                    .width(Length::Fixed(RAIL_WIDTH))
                    .height(Length::Fill),
            )
            .push(
                widget::container(right)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .padding([0, 0, 0, 12]),
            )
            .spacing(0)
            .height(Length::Fill)
            .into()
    }
    fn guide_page(&self) -> Element<'_, Message> {
        widget::responsive(move |size| {
            let now = chrono::Utc::now().timestamp();
            let hour = now.div_euclid(3600) * 3600;
            let window_start =
                hour.saturating_add(self.guide_time_offset_hours.saturating_mul(3600));
            let window_hours = 4i64;
            let window_end = window_start.saturating_add(window_hours * 3600);
            // Use the entire available window width for the four-hour grid.
            // Keep a fixed channel column and distribute the remaining width evenly.
            let timeline_width = (size.width - 214.0).max(480.0);
            let pixels_per_hour = timeline_width / window_hours as f32;
            let query = self.guide_search.trim().to_lowercase();
            let range_label = |timestamp: i64| {
                chrono::DateTime::from_timestamp(timestamp, 0)
                    .map(|dt| {
                        dt.with_timezone(&chrono::Local)
                            .format("%a %d %b · %H:%M")
                            .to_string()
                    })
                    .unwrap_or_else(|| "Time unavailable".into())
            };
            let mut rows = widget::column::with_capacity(self.tv_channels.len()).spacing(3);
            let mut shown = 0usize;

            if self.tv_channels.is_empty() {
                rows = rows.push(widget::text::body(
                    "No TV channels loaded. Import an M3U or M3U8 playlist in Settings.",
                ));
            } else {
                for (channel_index, channel) in self.tv_channels.iter().enumerate() {
                    if !self.channel_visible(&channel.url) {
                        continue;
                    }
                    let candidate_indices = self.programme_candidates(channel);
                    let mut programmes: Vec<usize> = candidate_indices
                        .into_iter()
                        .filter(|index| {
                            let p = &self.programmes[*index];
                            programme_matches_channel(p, channel)
                                && p.end > window_start
                                && p.start < window_end
                        })
                        .collect();
                    programmes.sort_by_key(|index| self.programmes[*index].start);

                    let searchable = format!(
                        "{} {} {}",
                        channel.name,
                        channel.detail,
                        programmes
                            .iter()
                            .map(|index| self.programmes[*index].title.as_str())
                            .collect::<Vec<_>>()
                            .join(" ")
                    )
                    .to_lowercase();
                    if !query.is_empty() && !searchable.contains(&query) {
                        continue;
                    }
                    shown += 1;

                    let logo: Element<'_, Message> = channel
                        .logo
                        .as_ref()
                        .map(|path| {
                            let handle =
                                cosmic::iced::widget::image::Handle::from_path(path.clone());
                            widget::image(handle).width(62).height(44).into()
                        })
                        .unwrap_or_else(|| {
                            widget::container(widget::text::title3("TV"))
                                .width(62)
                                .height(44)
                                .center_x(Length::Fill)
                                .center_y(Length::Fill)
                                .into()
                        });
                    let channel_cell = widget::button::custom(
                        widget::row::with_capacity(2)
                            .push(logo)
                            .push(widget::text::body(&channel.name))
                            .spacing(8)
                            .align_y(Alignment::Center),
                    )
                    .on_press(Message::GuideSelectChannel(channel_index))
                    .width(Length::Fixed(190.0));

                    let mut timeline = widget::row::with_capacity(
                        programmes.len().saturating_mul(2).saturating_add(1),
                    )
                    .spacing(0);
                    let mut cursor = window_start;
                    for programme_index in programmes {
                        let programme = &self.programmes[programme_index];
                        let visible_start = programme.start.max(window_start);
                        let visible_end = programme.end.min(window_end);
                        // EPG sources can contain overlapping or duplicate events.
                        // Clip each block to the previous one so the timeline stays
                        // proportional and never grows wider than its time window.
                        let block_start = visible_start.max(cursor);
                        if block_start >= visible_end {
                            continue;
                        }
                        if block_start > cursor {
                            let gap =
                                ((block_start - cursor) as f32 / 3600.0 * pixels_per_hour).max(0.0);
                            timeline =
                                timeline.push(widget::Space::new().width(Length::Fixed(gap)));
                        }
                        let width = ((visible_end - block_start).max(0) as f32 / 3600.0
                            * pixels_per_hour)
                            .max(12.0);
                        let start_label = chrono::DateTime::from_timestamp(programme.start, 0)
                            .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                            .unwrap_or_else(|| "--:--".into());
                        let end_label = chrono::DateTime::from_timestamp(programme.end, 0)
                            .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                            .unwrap_or_else(|| "--:--".into());
                        let is_current = programme.contains(now);
                        let progress = if is_current {
                            (now.saturating_sub(programme.start) as f64
                                / programme.duration_seconds().max(1) as f64)
                                .clamp(0.0, 1.0) as f32
                        } else {
                            0.0
                        };
                        let scheduled = self.scheduled_recordings.iter().any(|job| {
                            job.programme_id == programme.id
                                && matches!(
                                    job.status.as_str(),
                                    "pending" | "starting" | "recording" | "completed"
                                )
                        });
                        let actions: Element<'_, Message> = if scheduled {
                            widget::text::caption("Scheduled / recorded").into()
                        } else {
                            widget::row::with_capacity(2)
                                .push(
                                    widget::button::text("Remind")
                                        .on_press(Message::SetReminder(programme_index)),
                                )
                                .push(widget::button::text("● Rec").on_press(
                                    Message::ScheduleRecording(
                                        programme_index,
                                        RECORDING_PRE_ROLL_SECONDS,
                                    ),
                                ))
                                .spacing(4)
                                .into()
                        };
                        let mut card = widget::column::with_capacity(4)
                            .push(
                                widget::button::text(&programme.title)
                                    .on_press(Message::GuideSelectChannel(channel_index)),
                            )
                            .push(widget::text::caption(format!("{start_label}–{end_label}")))
                            .push(actions);
                        if is_current {
                            card =
                                card.push(cosmic::iced::widget::progress_bar(0.0..=1.0, progress));
                        }
                        timeline = timeline.push(
                            widget::container(card.spacing(2))
                                .width(Length::Fixed(width - 4.0))
                                .height(Length::Fill)
                                .padding([5, 5])
                                .style(move |_| {
                                    widget::container::Style::default()
                                        .background(cosmic::iced::Background::Color(
                                            if is_current {
                                                cosmic::iced::Color::from_rgba(
                                                    0.20, 0.28, 0.34, 0.72,
                                                )
                                            } else {
                                                cosmic::iced::Color::from_rgba(
                                                    0.14, 0.17, 0.20, 0.62,
                                                )
                                            },
                                        ))
                                        .border(cosmic::iced::Border {
                                            color: cosmic::iced::Color::from_rgba(
                                                0.72,
                                                0.78,
                                                0.84,
                                                if is_current { 0.42 } else { 0.22 },
                                            ),
                                            width: 1.0,
                                            radius: 6.0.into(),
                                        })
                                }),
                        );
                        cursor = cursor.max(visible_end);
                    }
                    if cursor < window_end {
                        let gap =
                            ((window_end - cursor) as f32 / 3600.0 * pixels_per_hour).max(0.0);
                        timeline = timeline.push(widget::Space::new().width(Length::Fixed(gap)));
                    }
                    let timeline_cell = widget::container(timeline)
                        .width(Length::Fixed(timeline_width))
                        .height(Length::Fixed(76.0))
                        .style(|_| {
                            widget::container::Style::default().background(
                                cosmic::iced::Background::Color(cosmic::iced::Color::from_rgba(
                                    0.10, 0.12, 0.14, 0.30,
                                )),
                            )
                        });
                    rows = rows.push(
                        widget::container(
                            widget::row::with_capacity(2)
                                .push(channel_cell)
                                .push(timeline_cell)
                                .spacing(8)
                                .align_y(Alignment::Center),
                        )
                        .padding([4, 6])
                        .width(Length::Fill)
                        .style(|_| {
                            widget::container::Style::default().background(
                                cosmic::iced::Background::Color(cosmic::iced::Color::from_rgba(
                                    0.10, 0.12, 0.14, 0.22,
                                )),
                            )
                        }),
                    );
                }
            }

            let mut time_axis = widget::row::with_capacity(2 + window_hours as usize);
            time_axis = time_axis.push(widget::Space::new().width(Length::Fixed(198.0)));
            for step in 0..window_hours {
                let timestamp = window_start + step * 3600;
                let label = chrono::DateTime::from_timestamp(timestamp, 0)
                    .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                    .unwrap_or_else(|| "--:--".into());
                time_axis = time_axis.push(
                    widget::container(widget::text::caption(label))
                        .width(Length::Fixed(pixels_per_hour))
                        .padding([4, 2]),
                );
            }

            let mut content = widget::column::with_capacity(7)
                .push(widget::text::title1("Programme guide"))
                .push(widget::text::caption(format!(
                    "{shown} channel(s) · {} to {} · XMLTV and DVB EIT",
                    range_label(window_start),
                    range_label(window_end)
                )))
                .push(
                    widget::row::with_capacity(5)
                        .push(
                            widget::button::text("Earlier").on_press(Message::GuideTimeChanged(
                                self.guide_time_offset_hours.saturating_sub(window_hours),
                            )),
                        )
                        .push(widget::button::text("Now").on_press(Message::GuideTimeChanged(0)))
                        .push(
                            widget::button::text("Later").on_press(Message::GuideTimeChanged(
                                self.guide_time_offset_hours.saturating_add(window_hours),
                            )),
                        )
                        .push(cosmic::iced::widget::Space::new().width(Length::Fill))
                        .push(
                            widget::button::text(if self.guide_search_visible {
                                "Hide search"
                            } else {
                                "Search"
                            })
                            .on_press(Message::ToggleGuideSearch),
                        )
                        .spacing(8),
                );
            if self.guide_search_visible {
                content = content.push(
                    widget::text_input("Search channels or programmes…", &self.guide_search)
                        .on_input(Message::GuideSearchChanged)
                        .width(Length::Fill),
                );
            }
            content = content
                .push(time_axis)
                .push(widget::scrollable(rows).height(Length::Fill))
                .spacing(8)
                .height(Length::Fill);
            if shown == 0 {
                content = content.push(widget::text::body(
                    "No channels or programmes match this search in the selected time window.",
                ));
            }
            content.width(Length::Fill).into()
        })
        .into()
    }

    fn graphic_eq_page(&self) -> Element<'_, Message> {
        use fritz_tv_playback::GRAPHIC_EQ_BANDS_HZ;
        let settings = self.graphic_eq.settings();
        let mut bands = widget::column::with_capacity(GRAPHIC_EQ_BANDS_HZ.len() + 2).spacing(10);
        bands = bands.push(
            widget::row::with_capacity(3)
                .push(
                    widget::text::body(format!("Preamp · {:+.1} dB", settings.preamp_db))
                        .width(Length::Fixed(180.0)),
                )
                .push(
                    widget::slider(
                        -20.0..=20.0,
                        settings.preamp_db,
                        Message::GraphicEqPreampChanged,
                    )
                    .width(Length::Fill),
                )
                .align_y(Alignment::Center),
        );
        for (index, frequency) in GRAPHIC_EQ_BANDS_HZ.iter().enumerate() {
            let gain = settings.bands_db[index];
            bands = bands.push(
                widget::row::with_capacity(3)
                    .push(
                        widget::text::body(format!("{frequency} Hz · {gain:+.1} dB"))
                            .width(Length::Fixed(180.0)),
                    )
                    .push(
                        widget::slider(-20.0..=20.0, gain, move |value| {
                            Message::GraphicEqBandChanged(index, value)
                        })
                        .width(Length::Fill),
                    )
                    .align_y(Alignment::Center),
            );
        }
        let content = widget::column::with_capacity(2)
            .push(bands)
            .spacing(14)
            .width(Length::Fill);
        let content = content.push(widget::text::caption(
            "Enable or disable the Graphic EQ plugin in Settings → Playback → Audio processing. GStreamer live playback requires its equalizer-nbands plugin.",
        ));
        widget::scrollable(content).into()
    }

    fn settings_page(&self) -> Element<'_, Message> {
        let interface = widget::column::with_capacity(3)
            .push(
                widget::row::with_capacity(2)
                    .push(
                        widget::checkbox(self.log_tab_visible).on_toggle(Message::SetLogTabVisible),
                    )
                    .push(widget::text::body("Show Log tab in the navigation bar"))
                    .spacing(8)
                    .align_y(Alignment::Center),
            )
            .push(
                widget::row::with_capacity(2)
                    .push(
                        widget::checkbox(self.teletext_enabled)
                            .on_toggle(Message::SetTeletextEnabled),
                    )
                    .push(widget::text::body(
                        "Show Teletext controls and navigation options",
                    ))
                    .spacing(8)
                    .align_y(Alignment::Center),
            )
            .push(
                widget::row::with_capacity(2)
                    .push(
                        widget::checkbox(self.status_bar_visible)
                            .on_toggle(Message::SetStatusBarVisible),
                    )
                    .push(widget::text::body(
                        "Show status bar at the bottom of the window",
                    ))
                    .spacing(8)
                    .align_y(Alignment::Center),
            )
            .spacing(10);

        let picture = widget::column::with_capacity(7)
            .push(
                widget::row::with_capacity(3)
                    .push(
                        widget::text::body(format!("Brightness · {:.2}", self.video_brightness))
                            .width(Length::Fixed(180.0)),
                    )
                    .push(
                        widget::slider(
                            -0.5..=0.5,
                            self.video_brightness,
                            Message::VideoBrightnessChanged,
                        )
                        .width(Length::Fill),
                    )
                    .align_y(Alignment::Center),
            )
            .push(
                widget::row::with_capacity(3)
                    .push(
                        widget::text::body(format!("Contrast · {:.2}", self.video_contrast))
                            .width(Length::Fixed(180.0)),
                    )
                    .push(
                        widget::slider(
                            0.5..=1.5,
                            self.video_contrast,
                            Message::VideoContrastChanged,
                        )
                        .width(Length::Fill),
                    )
                    .align_y(Alignment::Center),
            )
            .push(
                widget::row::with_capacity(3)
                    .push(
                        widget::text::body(format!("Gamma · {:.2}", self.video_gamma))
                            .width(Length::Fixed(180.0)),
                    )
                    .push(
                        widget::slider(0.5..=2.0, self.video_gamma, Message::VideoGammaChanged)
                            .width(Length::Fill),
                    )
                    .align_y(Alignment::Center),
            )
            .push(
                widget::row::with_capacity(3)
                    .push(
                        widget::text::body(format!("Zoom · {:.2}×", self.video_zoom))
                            .width(Length::Fixed(180.0)),
                    )
                    .push(
                        widget::slider(1.0..=2.0, self.video_zoom, Message::VideoZoomChanged)
                            .width(Length::Fill),
                    )
                    .align_y(Alignment::Center),
            )
            .push(
                widget::row::with_capacity(2)
                    .push(widget::text::body("Aspect ratio"))
                    .push(
                        cosmic::iced::widget::pick_list(
                            vec![
                                "Auto".to_owned(),
                                "4:3".to_owned(),
                                "16:9".to_owned(),
                                "Stretch".to_owned(),
                            ],
                            Some(self.video_aspect_ratio.clone()),
                            Message::VideoAspectRatioChanged,
                        )
                        .width(Length::Fixed(180.0)),
                    )
                    .spacing(8)
                    .align_y(Alignment::Center),
            )
            .spacing(10);

        let timeshift_location: Element<'_, Message> = if self.timeshift_ram {
            widget::text::caption("RAM location: /dev/shm/cosmic-fritz-tv-timeshift").into()
        } else {
            widget::text_input("/path/to/timeshift", &self.timeshift_directory)
                .on_input(Message::TimeshiftDirectoryChanged)
                .width(Length::Fill)
                .into()
        };
        let timeshift_limit: Element<'_, Message> =
            widget::text_input("8", &self.timeshift_capacity_gib)
                .on_input(Message::TimeshiftCapacityChanged)
                .width(Length::Fixed(100.0))
                .into();

        let playback = widget::column::with_capacity(3)
            .push(widget::text::title3("Audio processing"))
            .push(widget::row::with_capacity(2)
                .push(widget::checkbox(self.graphic_eq.settings().enabled)
                    .on_toggle(Message::GraphicEqEnabledChanged))
                .push(widget::text::body("Enable Graphic EQ plugin"))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::text::caption("When disabled, audio passes through unchanged. The saved EQ profile is retained and can be re-enabled at any time."))
            .push(widget::row::with_capacity(2)
                .push(widget::text::body("Playback engine"))
                .push(cosmic::iced::widget::pick_list(
                    vec!["GStreamer".to_owned(), "VLC".to_owned(), "Automatic".to_owned()],
                    Some(self.playback_engine.clone()),
                    Message::PlaybackEngineChanged,
                ).width(Length::Fixed(180.0)))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::text::caption("VLC is the default engine for playlist streams, DVB-C timeshift playback and recordings, including growing files. GStreamer remains available as an alternative. VLC supports teletext page selection and transparency; GStreamer additionally supports subpage selection and teletext zoom."))
            .push(widget::text::title3("Timeshift"))
            .push(widget::text::body("Mandatory 3-second delayed playback is always active"))
            .push(widget::row::with_capacity(2)
                .push(widget::checkbox(self.timeshift_extended_enabled).on_toggle(Message::SetTimeshiftExtendedEnabled))
                .push(widget::text::body("Enable extended pause and rewind timeshift"))
                .spacing(8).align_y(Alignment::Center))
            .push(if self.timeshift_extended_enabled {

                widget::column::with_capacity(7)
                    .push(widget::row::with_capacity(2)
                        .push(widget::checkbox(!self.timeshift_ram).on_toggle(|enabled| Message::SetTimeshiftRam(!enabled)))
                        .push(widget::text::body("Enable disk-backed timeshift"))
                        .spacing(8).align_y(Alignment::Center))
                    .push(widget::row::with_capacity(2)
                        .push(widget::checkbox(self.timeshift_ram).on_toggle(Message::SetTimeshiftRam))
                        .push(widget::text::body("Use RAM-backed timeshift (/dev/shm, up to 8 GiB)"))
                        .spacing(8).align_y(Alignment::Center))
                    .push(if self.timeshift_ram {
                        widget::row::with_capacity(1)
                            .push(widget::text::caption("RAM capacity: 1–8 GiB."))
                    } else {
                        widget::row::with_capacity(2)
                            .push(widget::checkbox(self.timeshift_reserve_enabled).on_toggle(Message::SetTimeshiftReserve))
                            .push(widget::text::body("Keep 25 GB free for the system and other applications"))
                            .spacing(8).align_y(Alignment::Center)
                    })
                    .push(widget::row::with_capacity(2)
                        .push(timeshift_location)
                        .push(timeshift_limit)
                        .spacing(8).align_y(Alignment::Center))
                    .push(widget::text::caption(if self.timeshift_ram {
                        "RAM retention is limited to 1–8 GiB in /dev/shm."
                    } else {
                        "Disk retention starts at 8 GiB and can be increased up to the available space on the selected destination. The ring overwrites its oldest data when full."
                    }))
                    .push(widget::button::text("Apply timeshift storage settings")
                        .on_press(Message::ApplyTimeshiftSettings))
                    .push(widget::text::caption("Extended retention settings apply on the next channel tune. The mandatory 3-second playback delay remains active."))
            } else {
                widget::column::with_capacity(2)
                    .push(widget::text::caption("Extended pause/rewind retention is off. DVB-C still uses the mandatory 3-second delayed playback path with a small bounded RAM buffer."))
                    .push(widget::button::text("Apply timeshift settings")
                        .on_press(Message::ApplyTimeshiftSettings))
            })
            .spacing(8);

        let recordings = widget::column::with_capacity(8)
            .push(widget::text::title3("Recording list"))
            .push(widget::row::with_capacity(2)
                .push(widget::checkbox(self.keep_recordings_forever).on_toggle(Message::SetKeepRecordingsForever))
                .push(widget::text::body("Keep completed recordings in the list forever"))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::row::with_capacity(2)
                .push(widget::text_input("14", &self.recording_list_retention_days)
                    .on_input(Message::RecordingListRetentionDaysChanged)
                    .width(Length::Fixed(100.0)))
                .push(widget::text::body("Days before housekeeping removes list entries"))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::text::caption(if self.keep_recordings_forever {
                "Housekeeping will not remove completed recordings from the list. You can remove entries manually."
            } else {
                "Default: 14 days after a recording finishes. Automatic cleanup is not active yet; files remain on disk until you delete them manually."
            }))
            .push(widget::divider::horizontal::default())
            .push(widget::text::title3("Recording estimates and cleanup"))
            .push(widget::row::with_capacity(2)
                .push(widget::text_input("8.0", &self.recording_bitrate_mbps)
                    .on_input(Message::RecordingBitrateChanged)
                    .width(Length::Fixed(120.0)))
                .push(widget::text::body("Estimated stream bitrate (Mbps)"))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::text::caption("Used for the upcoming-recordings disk-space estimate. Set this to the typical bitrate of your channels."))
            .push(widget::row::with_capacity(2)
                .push(widget::checkbox(self.auto_delete_viewed).on_toggle(Message::SetAutoDeleteViewed))
                .push(widget::text::body("Automatically delete recordings after they have been watched"))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::row::with_capacity(2)
                .push(widget::checkbox(self.auto_delete_older).on_toggle(Message::SetAutoDeleteOlder))
                .push(widget::text::body("Automatically delete recordings older than"))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::row::with_capacity(2)
                .push(widget::text_input("Days", &self.recording_retention_days)
                    .on_input(Message::RecordingRetentionDaysChanged)
                    .width(Length::Fixed(100.0)))
                .push(widget::text::body("days"))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::text::caption("Retention preferences are saved, but automatic deletion by age or watched status is not active yet."))
            .spacing(10);

        let artwork = widget::column::with_capacity(3)
            .push(
                widget::button::text(if self.logo_download_active {
                    "Downloading logos…"
                } else {
                    "Download all channel logos"
                })
                .on_press(Message::DownloadAllChannelLogos),
            )
            .push(widget::text::caption(if self.logo_download_active {
                let (done, total) = self
                    .logo_download_progress
                    .lock()
                    .map(|progress| *progress)
                    .unwrap_or((0, 0));
                format!(
                    "Downloading and caching logos: {done} of {total} channels checked ({}%).",
                    done.saturating_mul(100).checked_div(total).unwrap_or(0)
                )
            } else {
                "Downloads and caches available logos for all imported TV channels.".into()
            }))
            .push(widget::text::caption(
                "Logos are reused in the channel list, guide and on-screen programme information.",
            ))
            .spacing(8);

        let sources = widget::column::with_capacity(10)
            .push(widget::text::body("Discover your FRITZ!Box DVB-C tuner automatically or enter its LAN address. Import its HD and SD channel lists directly, or use a saved M3U/M3U8 file."))
            .push(widget::row::with_capacity(2)
                .push(widget::button::text("Discover FRITZ!Box").on_press(Message::DiscoverFritzBox))
                .push(widget::button::text("Import M3U / M3U8…").on_press(Message::ImportPlaylist))
                .spacing(10))
            .push(widget::text::caption(if self.fritzbox_discovery_active {
                "Discovery running · sending SSDP queries and collecting replies…"
            } else {
                "Discovery checks the local network using SSDP, then tries fritz.box DNS if no DVB-C tuner response is found."
            }))
            .push(widget::divider::horizontal::default())
            .push(widget::text::title3("Manual FRITZ!Box address"))
            .push(widget::row::with_capacity(2)
                .push(widget::text_input("192.168.178.1", &self.fritzbox_address)
                    .on_input(Message::FritzBoxAddressChanged)
                    .width(Length::Fill))
                .push(widget::button::text("Add server").on_press(Message::AddManualFritzBox))
                .spacing(10))
            .push(widget::text::caption("Enter the FRITZ!Box LAN IPv4 address. The address is saved for future launches."))
            .push(widget::row::with_capacity(2)
                .push(widget::text_input("Username (optional)", &self.fritzbox_username)
                    .on_input(Message::FritzBoxUsernameChanged)
                    .width(Length::Fill))
                .push(widget::secure_input("Password (optional)", &self.fritzbox_password, None, true)
                    .on_input(Message::FritzBoxPasswordChanged)
                    .width(Length::Fill))
                .spacing(10))
            .push(widget::button::text("Import channels + logos from FRITZ!Box")
                .on_press(Message::ImportFritzBox))
            .push(widget::row::with_capacity(2)
                .push(widget::checkbox(self.clear_channels_on_import)
                    .on_toggle(Message::ClearChannelsOnImportChanged))
                .push(widget::text::body("Clear existing channel imports before importing"))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::text::caption("When enabled, a successful FRITZ!Box or M3U import replaces all imported channel sources. If disabled, imports are added or updated by source."))
            .push(widget::button::text("Clear all channel imports")
                .on_press(Message::ClearChannelImports))
            .push(widget::text::caption("Removes every imported channel source and its channels from the local library. EPG data and reminders are retained."))
            .spacing(10);

        let guide = widget::column::with_capacity(3)
            .push(widget::text::body("Import an XMLTV guide to add programme listings and reminders. DVB EIT is also collected in the background by scanning each unique DVB-C multiplex on an idle tuner. The scanner releases the tuner after each sweep and never pre-empts live playback."))
            .push(widget::button::text("Import XMLTV…").on_press(Message::ImportEpg))
            .push(widget::text::caption("DVB EIT collection continues in the background when an idle tuner is available."))
            .spacing(8);

        let about = widget::column::with_capacity(2).push(widget::text::body(format!(
            "Version {}+{}",
            env!("CARGO_PKG_VERSION"),
            env!("COSMIC_TV_BUILD_ID")
        )));

        let sections = widget::column::with_capacity(8)
            .push(settings_section(
                "INTERFACE",
                "Navigation, accessibility and on-screen controls",
                interface.into(),
            ))
            .push(settings_section(
                "PLAYBACK",
                "Network buffering and stream stability",
                playback.into(),
            ))
            .push(settings_section(
                "PICTURE",
                "Adjust video levels, zoom and display aspect ratio without restarting playback",
                picture.into(),
            ))
            .push(settings_section(
                "RECORDING STORAGE",
                "Recording list behaviour, estimates and retention preferences",
                recordings.into(),
            ))
            .push(settings_section(
                "CHANNEL ARTWORK",
                "Logos and cached channel images",
                artwork.into(),
            ))
            .push(settings_section(
                "TV SOURCES",
                "FRITZ!Box DVB-C tuners and M3U playlists",
                sources.into(),
            ))
            .push(settings_section(
                "PROGRAMME GUIDE",
                "EPG imports and background guide collection",
                guide.into(),
            ))
            .push(settings_section(
                "ABOUT",
                "Application version and build information",
                about.into(),
            ))
            .spacing(14);

        widget::scrollable(
            widget::column::with_capacity(2)
                .push(widget::text::title1("Settings"))
                .push(widget::text::caption(
                    "Interface, playback, recordings, channels and programme guide",
                ))
                .push(sections.spacing(14))
                .spacing(16),
        )
        .height(Length::Fill)
        .into()
    }
}

fn settings_section<'a>(
    label: &'static str,
    description: &'static str,
    content: Element<'a, Message>,
) -> Element<'a, Message> {
    let heading = widget::column::with_capacity(2)
        .push(widget::text::title3(label))
        .push(widget::text::caption(description))
        .spacing(3);
    widget::container(
        widget::column::with_capacity(2)
            .push(heading)
            .push(widget::divider::horizontal::default())
            .push(content)
            .spacing(12),
    )
    .width(Length::Fill)
    .padding([14, 16])
    .style(|_| {
        widget::container::Style::default().background(cosmic::iced::Background::Color(
            cosmic::iced::Color::from_rgba(0.10, 0.12, 0.14, 0.48),
        ))
    })
    .into()
}

/// Render decoded broadcast frames directly into a persistent WGPU texture.
/// The shader preserves the source raster and applies DVB pixel-aspect correction
/// without a per-frame CPU resample or Iced image allocation.

#[derive(Debug, Clone, Copy)]
struct VideoAdjustments {
    brightness: f32,
    contrast: f32,
    gamma: f32,
    zoom: f32,
    aspect_mode: u32,
    /// Visible source rectangle as (left, top, right, bottom) in texture UV space.
    crop: [f32; 4],
}

fn clamp_video_brightness(value: f32) -> f32 {
    value.clamp(-0.5, 0.5)
}

fn clamp_video_contrast(value: f32) -> f32 {
    value.clamp(0.5, 1.5)
}

fn clamp_video_gamma(value: f32) -> f32 {
    value.clamp(0.5, 2.0)
}

/// Convert a pixel crop into texture UV bounds, or the full frame if the crop
/// would leave nothing visible.
fn crop_fractions(crop: fritz_tv_playback::CropPixels, width: u32, height: u32) -> [f32; 4] {
    if width == 0 || height == 0 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    let (w, h) = (width as f32, height as f32);
    let x0 = (crop.left as f32 / w).clamp(0.0, 1.0);
    let y0 = (crop.top as f32 / h).clamp(0.0, 1.0);
    let x1 = (1.0 - crop.right as f32 / w).clamp(0.0, 1.0);
    let y1 = (1.0 - crop.bottom as f32 / h).clamp(0.0, 1.0);
    if x1 <= x0 || y1 <= y0 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    [x0, y0, x1, y1]
}

fn clamp_video_zoom(value: f32) -> f32 {
    value.clamp(1.0, 2.0)
}

fn video_aspect_mode(value: &str) -> u32 {
    match value {
        "4:3" => 1,
        "16:9" => 2,
        "Stretch" => 3,
        _ => 0,
    }
}

/// Encode the WGSL uniform block without allocating on the per-frame render path.
fn video_uniform_bytes(
    screen_aspect: f32,
    image_aspect: f32,
    top_aligned: bool,
    adjustments: VideoAdjustments,
) -> [u8; 48] {
    let values = [
        screen_aspect,
        image_aspect,
        if top_aligned { 1.0_f32 } else { 0.0_f32 },
        adjustments.zoom,
        adjustments.brightness,
        adjustments.contrast,
        adjustments.gamma,
        0.0_f32,
        adjustments.crop[0],
        adjustments.crop[1],
        adjustments.crop[2],
        adjustments.crop[3],
    ];
    let mut bytes = [0u8; 48];
    for (chunk, value) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(values) {
        chunk.copy_from_slice(&value.to_ne_bytes());
    }
    bytes
}

#[derive(Debug, Clone)]
struct VideoProgram {
    frame: VideoFrame,
    top_aligned: bool,
    adjustments: VideoAdjustments,
}

impl<Message> cosmic::iced::widget::shader::Program<Message> for VideoProgram {
    type State = ();
    type Primitive = VideoPrimitive;

    fn draw(
        &self,
        _state: &Self::State,
        _cursor: cosmic::iced::mouse::Cursor,
        _bounds: cosmic::iced::Rectangle,
    ) -> Self::Primitive {
        VideoPrimitive {
            frame: self.frame.clone(),
            top_aligned: self.top_aligned,
            adjustments: self.adjustments,
        }
    }
}

#[derive(Debug, Clone)]
struct VideoPrimitive {
    frame: VideoFrame,
    top_aligned: bool,
    adjustments: VideoAdjustments,
}

impl cosmic::iced::widget::shader::Primitive for VideoPrimitive {
    type Pipeline = VideoPipeline;

    fn prepare(
        &self,
        pipeline: &mut Self::Pipeline,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bounds: &cosmic::iced::Rectangle,
        _viewport: &cosmic::iced::widget::shader::Viewport,
    ) {
        let width = self.frame.width;
        let height = self.frame.height;
        let row_bytes = width as usize * 4;
        if width == 0
            || height == 0
            || self.frame.stride < row_bytes
            || self
                .frame
                .offset
                .checked_add(self.frame.stride.saturating_mul(height as usize))
                .is_none_or(|end| end > self.frame.byte_len())
        {
            return;
        }

        if pipeline.texture_size != Some((width, height)) {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("COSMIC FRITZ TV live video"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("COSMIC FRITZ TV video bind group"),
                layout: &pipeline.bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&pipeline.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: pipeline.uniform_buffer.as_entire_binding(),
                    },
                ],
            });
            pipeline.texture = Some(texture);
            pipeline.bind_group = Some(bind_group);
            pipeline.texture_size = Some((width, height));
            pipeline.last_uploaded_sequence = None;
        }

        // Iced may prepare this primitive again for window, overlay, or expose
        // redraws even when the decoder has not produced a new frame. Avoid
        // uploading the same multi-megabyte RGBA buffer on every redraw.
        if pipeline.last_uploaded_sequence != Some(self.frame.sequence) {
            if let Some(texture) = &pipeline.texture {
                // Map GStreamer storage only during GPU upload; libVLC's
                // callback-published RGBA storage is read directly.
                let required = self.frame.stride.saturating_mul(height as usize);
                let Some(uploaded) = self.frame.with_bytes(|bytes| {
                    let Some(pixels) =
                        bytes.get(self.frame.offset..self.frame.offset.saturating_add(required))
                    else {
                        return false;
                    };
                    queue.write_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        pixels,
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(self.frame.stride as u32),
                            rows_per_image: Some(height),
                        },
                        wgpu::Extent3d {
                            width,
                            height,
                            depth_or_array_layers: 1,
                        },
                    );
                    true
                }) else {
                    return;
                };
                if !uploaded {
                    return;
                };
            }
            pipeline.last_uploaded_sequence = Some(self.frame.sequence);
        }

        let screen_aspect = (bounds.width / bounds.height.max(1.0)).max(0.001);
        let [crop_x0, crop_y0, crop_x1, crop_y1] = self.adjustments.crop;
        let cropped_width = width as f32 * (crop_x1 - crop_x0).max(0.01);
        let cropped_height = height as f32 * (crop_y1 - crop_y0).max(0.01);
        let source_aspect = (cropped_width * self.frame.par_n.max(1) as f32
            / self.frame.par_d.max(1) as f32)
            / cropped_height;
        let image_aspect = match self.adjustments.aspect_mode {
            1 => 4.0 / 3.0,
            2 => 16.0 / 9.0,
            3 => screen_aspect,
            _ => source_aspect,
        };
        let uniform = video_uniform_bytes(
            screen_aspect,
            image_aspect,
            self.top_aligned,
            self.adjustments,
        );
        queue.write_buffer(&pipeline.uniform_buffer, 0, &uniform);
    }

    fn draw(&self, pipeline: &Self::Pipeline, render_pass: &mut wgpu::RenderPass<'_>) -> bool {
        let Some(bind_group) = pipeline.bind_group.as_ref() else {
            return false;
        };
        render_pass.set_pipeline(&pipeline.render_pipeline);
        render_pass.set_bind_group(0, bind_group, &[]);
        render_pass.draw(0..3, 0..1);
        true
    }
}

struct VideoPipeline {
    render_pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    uniform_buffer: wgpu::Buffer,
    sampler: wgpu::Sampler,
    texture: Option<wgpu::Texture>,
    bind_group: Option<wgpu::BindGroup>,
    texture_size: Option<(u32, u32)>,
    last_uploaded_sequence: Option<u64>,
}

impl cosmic::iced::widget::shader::Pipeline for VideoPipeline {
    fn new(device: &wgpu::Device, _queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        const SHADER: &str = r#"
struct VideoUniforms {
    screen_aspect: f32,
    image_aspect: f32,
    top_aligned: f32,
    zoom: f32,
    brightness: f32,
    contrast: f32,
    gamma: f32,
    padding: f32,
    crop: vec4<f32>,
};

@group(0) @binding(0) var video_texture: texture_2d<f32>;
@group(0) @binding(1) var video_sampler: sampler;
@group(0) @binding(2) var<uniform> video_uniforms: VideoUniforms;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    let positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 3.0, -1.0),
        vec2<f32>(-1.0,  3.0)
    );
    let coordinates = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 1.0),
        vec2<f32>(2.0, 1.0),
        vec2<f32>(0.0, -1.0)
    );
    var output: VertexOutput;
    output.position = vec4<f32>(positions[index], 0.0, 1.0);
    output.uv = coordinates[index];
    return output;
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    var uv = input.uv;
    if (video_uniforms.screen_aspect > video_uniforms.image_aspect) {
        let content_width = video_uniforms.image_aspect / video_uniforms.screen_aspect;
        uv.x = (uv.x - 0.5) / content_width + 0.5;
    } else {
        let content_height = video_uniforms.screen_aspect / video_uniforms.image_aspect;
        if (video_uniforms.top_aligned > 0.5) {
            uv.y = uv.y / content_height;
        } else {
            uv.y = (uv.y - 0.5) / content_height + 0.5;
        }
    }
    uv = (uv - vec2<f32>(0.5, 0.5)) / max(video_uniforms.zoom, 1.0) + vec2<f32>(0.5, 0.5);
    if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0) {
        return vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }
    uv = video_uniforms.crop.xy + uv * (video_uniforms.crop.zw - video_uniforms.crop.xy);
    var color = textureSample(video_texture, video_sampler, uv);
    let level = 0.5 + video_uniforms.brightness;
    let inverse_gamma = 1.0 / max(video_uniforms.gamma, 0.01);
    let adjusted_rgb = max((color.rgb - vec3<f32>(0.5, 0.5, 0.5)) * video_uniforms.contrast
        + vec3<f32>(level, level, level), vec3<f32>(0.0, 0.0, 0.0));
    let gamma_rgb = pow(adjusted_rgb, vec3<f32>(inverse_gamma, inverse_gamma, inverse_gamma));
    color = vec4<f32>(gamma_rgb, color.a);
    return color;
}
"#;

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("COSMIC FRITZ TV video layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("COSMIC FRITZ TV video uniforms"),
            size: 48,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("COSMIC FRITZ TV video sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("COSMIC FRITZ TV video shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(SHADER)),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("COSMIC FRITZ TV video pipeline layout"),
            bind_group_layouts: &[&bind_group_layout],
            immediate_size: 0,
        });
        let render_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("COSMIC FRITZ TV video pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        Self {
            render_pipeline,
            bind_group_layout,
            uniform_buffer,
            sampler,
            texture: None,
            bind_group: None,
            texture_size: None,
            last_uploaded_sequence: None,
        }
    }
}

fn video_shader_view(
    frame: &VideoFrame,
    top_aligned: bool,
    adjustments: VideoAdjustments,
) -> Element<'_, Message> {
    // The shader fills the viewport and preserves display aspect ratio. In
    // fullscreen, unused vertical space stays below the picture instead of
    // centring the image; windowed preview remains centred.
    let video: Element<'_, Message> = cosmic::iced::widget::shader::Shader::new(VideoProgram {
        frame: frame.clone(),
        top_aligned,
        adjustments,
    })
    .width(Length::Fill)
    .height(Length::Fill)
    .into();
    let container = widget::container(video)
        .width(Length::Fill)
        .height(Length::Fill)
        .center_x(Length::Fill);
    if top_aligned {
        container.align_y(Alignment::Start).into()
    } else {
        container.center_y(Length::Fill).into()
    }
}

fn video_image_handle(
    frame: &VideoFrame,
    zoom: f32,
    transparent_background: bool,
) -> Option<VideoImageHandle> {
    const MAX_IMAGE_PIXELS: u64 = 1_500_000;
    let source_width = frame.width as usize;
    let source_height = frame.height as usize;
    if source_width == 0
        || source_height == 0
        || frame.stride < source_width.saturating_mul(4)
        || frame
            .offset
            .checked_add(frame.stride.saturating_mul(source_height))
            .is_none_or(|end| end > frame.byte_len())
    {
        return None;
    }

    // Teletext is an infrequent snapshot path. Copy only on this path.
    let mut packed = frame.with_bytes(|bytes| {
        let mut packed =
            Vec::with_capacity(source_width.saturating_mul(source_height).saturating_mul(4));
        for row in 0..source_height {
            let start = frame.offset.checked_add(row.checked_mul(frame.stride)?)?;
            let end = start.checked_add(source_width.checked_mul(4)?)?;
            packed.extend_from_slice(bytes.get(start..end)?);
        }
        Some(packed)
    })??;
    if transparent_background {
        // Teletext's normal page background is opaque black. Key near-black
        // pixels to alpha zero so the live picture shows through behind text
        // and coloured teletext cells.
        for pixel in packed.as_chunks_mut::<4>().0 {
            if pixel[0] <= 12 && pixel[1] <= 12 && pixel[2] <= 12 {
                pixel[3] = 0;
            }
        }
    }

    let source = image::RgbaImage::from_raw(source_width as u32, source_height as u32, packed)?;
    let zoom = zoom.clamp(1.0, 2.0) as f64;
    let crop_width = ((source_width as f64 / zoom).round() as u32).clamp(1, source_width as u32);
    let crop_height = ((source_height as f64 / zoom).round() as u32).clamp(1, source_height as u32);
    let crop_x = (source_width as u32 - crop_width) / 2;
    let crop_y = (source_height as u32 - crop_height) / 2;
    let cropped =
        image::imageops::crop_imm(&source, crop_x, crop_y, crop_width, crop_height).to_image();

    // Preserve DVB display aspect ratio, including non-square PAL pixels.
    let par_n = frame.par_n.max(1) as f64;
    let par_d = frame.par_d.max(1) as f64;
    let display_width = ((crop_width as f64 * par_n / par_d).round() as usize).max(1);
    let display_pixels = display_width as u64 * crop_height as u64;
    let scale = if display_pixels > MAX_IMAGE_PIXELS {
        (MAX_IMAGE_PIXELS as f64 / display_pixels as f64).sqrt()
    } else {
        1.0
    };
    let width = ((display_width as f64 * scale).floor() as usize).max(1);
    let height = ((crop_height as f64 * scale).floor() as usize).max(1);
    let pixels = if width == crop_width as usize && height == crop_height as usize {
        cropped.into_raw()
    } else {
        image::imageops::resize(
            &cropped,
            width as u32,
            height as u32,
            image::imageops::FilterType::Triangle,
        )
        .into_raw()
    };

    Some(cosmic::iced::widget::image::Handle::from_rgba(
        width as u32,
        height as u32,
        pixels,
    ))
}

fn video_image_view(allocation: &VideoImageAllocation) -> Element<'_, Message> {
    widget::image(allocation.handle().clone())
        .width(Length::Fill)
        .height(Length::Fill)
        .content_fit(cosmic::iced::ContentFit::Contain)
        .into()
}

fn format_playback_buffer(stats: &PlaybackStats) -> String {
    // Report the actual rolling transport queue, not a fictional 60-second
    // prebuffer target. MPEG-TS duration metadata may be absent, so bytes are
    // the reliable occupancy percentage while queue time is supplementary.
    let queue_ns = stats
        .prebuffer_queue_ns
        .min(stats.prebuffer_queue_capacity_ns);
    let queue_seconds = queue_ns as f64 / 1_000_000_000.0;
    let queue_percent = stats
        .prebuffer_queue_bytes
        .saturating_mul(100)
        .checked_div(stats.prebuffer_queue_capacity_bytes)
        .unwrap_or(0)
        .min(100);
    let filled = ((queue_percent * 12) / 100) as usize;
    let meter = format!("{}{}", "▰".repeat(filled), "▱".repeat(12 - filled));
    let queue_mb = stats.prebuffer_queue_bytes as f64 / (1024.0 * 1024.0);
    let queue_capacity_mb = stats.prebuffer_queue_capacity_bytes as f64 / (1024.0 * 1024.0);
    let queue_capacity_ms = stats.prebuffer_queue_capacity_ns / 1_000_000;

    let input_percent = stats
        .input_buffer_bytes
        .saturating_mul(100)
        .checked_div(stats.input_buffer_capacity_bytes)
        .unwrap_or(0)
        .min(100);
    let input_kb = stats.input_buffer_bytes / 1024;
    let input_capacity_kb = stats.input_buffer_capacity_bytes / 1024;
    let video_ms = stats.video_queue_ns / 1_000_000;
    let video_capacity_ms = stats.video_queue_capacity_ns / 1_000_000;
    let video_percent = stats
        .video_queue_ns
        .saturating_mul(100)
        .checked_div(stats.video_queue_capacity_ns)
        .unwrap_or(0)
        .min(100);
    let audio_ms = stats.audio_queue_ns / 1_000_000;
    let audio_capacity_ms = stats.audio_queue_capacity_ns / 1_000_000;
    let audio_percent = stats
        .audio_queue_ns
        .saturating_mul(100)
        .checked_div(stats.audio_queue_capacity_ns)
        .unwrap_or(0)
        .min(100);
    format!(
        "Rolling TS {meter} {queue_percent}% {queue_mb:.1}/{queue_capacity_mb:.0}MiB · {queue_seconds:.2}/{queue_capacity_ms}ms · RTP {}ms · Input {input_percent}% {input_kb}/{input_capacity_kb}KiB · Video {video_percent}% {video_ms}/{video_capacity_ms}ms · Audio {audio_percent}% {audio_ms}/{audio_capacity_ms}ms",
        stats.jitter_latency_ms
    )
}

fn format_playback_frame_stats(stats: &PlaybackStats, rebuffer_count: u64) -> String {
    format!(
        "{} rendered / {} dropped · RTP lost {} late {} dup {} · rebuffers {}",
        stats.video_rendered,
        stats.video_dropped,
        stats.jitter_lost,
        stats.jitter_late,
        stats.jitter_duplicates,
        rebuffer_count
    )
}

#[cfg(test)]
fn is_playback_related_log(entry: &str) -> bool {
    let entry = entry.to_ascii_lowercase();
    [
        "playback",
        "rebuffer",
        "recovery",
        "rtp",
        "gstreamer",
        "video",
        "decoder",
        "continuity",
        "tuner",
        "stream",
        "appsink",
        "buffer",
    ]
    .iter()
    .any(|term| entry.contains(term))
}

fn truncate_status(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

fn status_row(
    status: &str,
    buffer_state: &str,
    frame: usize,
    bitrate: &str,
    buffer_detail: &str,
    frame_detail: &str,
    available_width: f32,
) -> Element<'static, Message> {
    const SPINNER: [&str; 8] = ["◐", "◓", "◑", "◒", "◐", "◓", "◑", "◒"];
    // Recalculate truncation from the live layout width on every resize.
    let width_chars = (available_width.max(0.0) / 7.2).floor() as usize;
    let compact_status = truncate_status(status, width_chars.saturating_sub(32).max(8));
    let detail_chars = width_chars.saturating_sub(18).max(12) / 2;
    let compact_buffer = truncate_status(buffer_detail, detail_chars);
    let compact_frames = truncate_status(frame_detail, detail_chars);
    let mut primary = widget::row::with_capacity(4);
    if buffer_state == "Buffering" {
        primary = primary.push(widget::text::body(SPINNER[frame % SPINNER.len()]));
    }
    primary = primary
        .push(widget::text::caption(compact_status).width(Length::Fill))
        .push(widget::text::caption(bitrate.to_owned()))
        .push(widget::button::text("Copy").on_press(Message::CopyStatus))
        .push(widget::button::text("Copy log").on_press(Message::CopyLatestPlaybackLog))
        .push(widget::button::text("×").on_press(Message::SetStatusBarVisible(false)))
        .spacing(8)
        .align_y(Alignment::Center);
    let diagnostics = widget::row::with_capacity(3)
        .push(widget::text::caption(buffer_state.to_owned()))
        .push(widget::text::caption(compact_buffer).width(Length::Fill))
        .push(widget::text::caption(compact_frames).width(Length::Fill))
        .spacing(12)
        .align_y(Alignment::Center);
    widget::column::with_capacity(2)
        .push(primary)
        .push(diagnostics)
        .spacing(4)
        .into()
}

fn build_page_tab_model(
    log_visible: bool,
    graphic_eq_enabled: bool,
) -> cosmic::widget::segmented_button::SingleSelectModel {
    let mut model = cosmic::widget::segmented_button::Model::builder();
    let mut pages = vec![
        ("video-display-symbolic", "Live TV", Page::Tv),
        ("x-office-calendar-symbolic", "Guide", Page::Guide),
        ("media-record-symbolic", "Recordings", Page::Recordings),
        ("text-x-generic-symbolic", "TXT", Page::Teletext),
    ];
    if graphic_eq_enabled {
        pages.push(("audio-speakers-symbolic", "Graphic EQ", Page::Equalizer));
    }
    pages.push(("preferences-system-symbolic", "Settings", Page::Settings));
    if log_visible {
        pages.push(("utilities-terminal-symbolic", "Log", Page::Log));
    }
    for (icon, label, page) in pages {
        model = model.insert(|builder| {
            let item = builder
                .icon(widget::icon::from_name(icon).size(18).icon())
                .text(label)
                .data(page);
            if page == Page::Tv {
                item.activate()
            } else {
                item
            }
        });
    }
    model.build()
}

static IPTV_ORG_LOGO_CATALOG: tokio::sync::OnceCell<HashMap<String, String>> =
    tokio::sync::OnceCell::const_new();

async fn iptv_org_logo_catalog() -> HashMap<String, String> {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .build()
    {
        Ok(client) => client,
        Err(_) => return HashMap::new(),
    };
    let channels_response = match client
        .get("https://iptv-org.github.io/api/channels.json")
        .send()
        .await
    {
        Ok(response) => match response.error_for_status() {
            Ok(response) => response,
            Err(_) => return HashMap::new(),
        },
        Err(_) => return HashMap::new(),
    };
    let channels: serde_json::Value = match channels_response.json().await {
        Ok(value) => value,
        Err(_) => return HashMap::new(),
    };
    let logos_response = match client
        .get("https://iptv-org.github.io/api/logos.json")
        .send()
        .await
    {
        Ok(response) => match response.error_for_status() {
            Ok(response) => response,
            Err(_) => return HashMap::new(),
        },
        Err(_) => return HashMap::new(),
    };
    let logos: serde_json::Value = match logos_response.json().await {
        Ok(value) => value,
        Err(_) => return HashMap::new(),
    };

    let mut logo_by_id = HashMap::<String, (i32, String)>::new();
    if let Some(entries) = logos.as_array() {
        for logo in entries {
            let Some(id) = logo.get("channel").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(url) = logo.get("url").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let format = logo
                .get("format")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_ascii_uppercase();
            if !matches!(format.as_str(), "PNG" | "JPEG" | "JPG" | "WEBP") {
                continue;
            }
            if Url::parse(url)
                .ok()
                .is_none_or(|url| !matches!(url.scheme(), "https" | "http"))
            {
                continue;
            }
            let tags = logo.get("tags").and_then(serde_json::Value::as_array);
            let has_tag = |tag: &str| {
                tags.is_some_and(|tags| tags.iter().any(|value| value.as_str() == Some(tag)))
            };
            let score = (if logo
                .get("in_use")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
            {
                100
            } else {
                0
            }) + (if has_tag("horizontal") { 20 } else { 0 })
                + (if !has_tag("white") { 10 } else { 0 })
                + (if has_tag("color") { 5 } else { 0 });
            if logo_by_id
                .get(id)
                .is_none_or(|(old_score, _)| score > *old_score)
            {
                logo_by_id.insert(id.to_owned(), (score, url.to_owned()));
            }
        }
    }

    let mut catalog = HashMap::new();
    if let Some(entries) = channels.as_array() {
        for channel in entries {
            let Some(id) = channel.get("id").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some((_, logo_url)) = logo_by_id.get(id) else {
                continue;
            };
            catalog.insert(format!("id:{id}"), logo_url.clone());
            let mut names = Vec::new();
            if let Some(name) = channel.get("name").and_then(serde_json::Value::as_str) {
                names.push(name);
            }
            if let Some(aliases) = channel
                .get("alt_names")
                .and_then(serde_json::Value::as_array)
            {
                names.extend(aliases.iter().filter_map(serde_json::Value::as_str));
            }
            for name in names {
                let key = normalized_channel_identity(name);
                if !key.is_empty() {
                    catalog
                        .entry(format!("name:{key}"))
                        .or_insert_with(|| logo_url.clone());
                }
            }
        }
    }
    catalog
}

async fn iptv_org_logo_url(name: &str, tvg_id: Option<&str>) -> Option<Url> {
    let catalog = IPTV_ORG_LOGO_CATALOG
        .get_or_init(iptv_org_logo_catalog)
        .await;
    if let Some(id) = tvg_id.filter(|id| !id.trim().is_empty())
        && let Some(url) = catalog.get(&format!("id:{}", id.trim()))
    {
        return Url::parse(url).ok();
    }
    let base_name = channel_variant_suffix(name)
        .map(|(base, _)| base)
        .unwrap_or(name);
    let key = normalized_channel_identity(base_name);
    catalog
        .get(&format!("name:{key}"))
        .and_then(|url| Url::parse(url).ok())
}

async fn cached_logo(url: Option<&Url>) -> Option<String> {
    use std::hash::{Hash, Hasher};
    let url = url?;
    let mut candidates = vec![url.clone()];
    // FRITZ!Box channel names use compact filenames (e.g. wdrklnhd.png),
    // while AVM's public download archive uses underscored names
    // (e.g. wdr_koeln_hd.png) in a flat directory. Try both conventions.
    if url.host_str() == Some("download.avm.de") && url.path().starts_with("/tv/logos/") {
        let filename = url.path_segments()?.next_back()?.to_owned();
        let stem = filename.strip_suffix(".png")?;
        let compact = stem.replace('_', "");
        let is_hd = stem.ends_with("_hd");
        let local_path = if is_hd {
            format!("/tvapp/logos/hd/{compact}.png")
        } else {
            format!("/tvapp/logos/{compact}.png")
        };
        if let Ok(local) = Url::parse(&format!("http://tv.avm.de{local_path}")) {
            candidates.push(local);
        }
        // AVM's legacy DVB-C naming abbreviates Köln as "kln"
        // (WDR Köln HD -> wdrklnhd.png), rather than transliterating it
        // as "koeln". Try that exact FRITZ!Box filename as well.
        if let Some(suffix) = stem.strip_prefix("wdr_koeln") {
            let suffix = suffix.trim_start_matches('_');
            let alias = format!("wdrkln{suffix}.png");
            let alias_path = if is_hd {
                format!("/tvapp/logos/hd/{alias}")
            } else {
                format!("/tvapp/logos/{alias}")
            };
            if let Ok(local) = Url::parse(&format!("http://tv.avm.de{alias_path}")) {
                candidates.push(local);
            }
        }
        let public_path = format!("/tv/logos/{filename}");
        if let Ok(public) = Url::parse(&format!("https://download.avm.de{public_path}")) {
            candidates.push(public);
        }
        // The archive has incomplete HD coverage. Use the same station mark
        // from the alternate quality tier rather than leaving a blank logo.
        let alternate_filename = if let Some(base) = stem.strip_suffix("_hd") {
            format!("{base}.png")
        } else {
            format!("{stem}_hd.png")
        };
        if alternate_filename != filename
            && let Ok(alternate) = Url::parse(&format!(
                "https://download.avm.de/tv/logos/{alternate_filename}"
            ))
        {
            candidates.push(alternate);
        }
        // Older imports may have stored concatenated ZDF names. The AVM
        // archive uses zdf_neo*.png and zdf_info*.png instead.
        let canonical = stem
            .strip_prefix("zdfneo")
            .map(|suffix| format!("zdf_neo{suffix}.png"))
            .or_else(|| {
                stem.strip_prefix("zdfinfo")
                    .map(|suffix| format!("zdf_info{suffix}.png"))
            });
        if let Some(canonical) = canonical
            && let Ok(public) = Url::parse(&format!("https://download.avm.de/tv/logos/{canonical}"))
        {
            candidates.push(public);
        }

        // AVM's public archive contains broadcaster-level logos for regional
        // variants (for example wdr_hd.png, ndr_hd.png and swr_hd.png), not
        // every regional channel-name permutation. Keep the specific legacy
        // FRITZ!Box URL first, then fall back to the broadcaster logo.
        let broadcaster = ["wdr", "ndr", "swr", "mdr", "rbb", "hr", "br", "sr"]
            .into_iter()
            .find(|brand| stem == *brand || stem.starts_with(&format!("{brand}_")));
        if let Some(brand) = broadcaster {
            let suffix = if is_hd { "_hd.png" } else { ".png" };
            let brand_filename = format!("{brand}{suffix}");
            if brand_filename != filename
                && let Ok(public) = Url::parse(&format!(
                    "https://download.avm.de/tv/logos/{brand_filename}"
                ))
            {
                candidates.push(public);
            }
            // Some regional SD labels only have a broadcaster HD asset in
            // AVM's archive (and vice versa); try the base logo as a final
            // fallback without changing the channel's stream quality.
            let alternate = if is_hd {
                format!("{brand}.png")
            } else {
                format!("{brand}_hd.png")
            };
            if alternate != filename
                && let Ok(public) =
                    Url::parse(&format!("https://download.avm.de/tv/logos/{alternate}"))
            {
                candidates.push(public);
            }
        }
    }

    let directory = app_data_dir().ok()?.join("logos");
    std::fs::create_dir_all(&directory).ok()?;

    // Return a previously downloaded logo before touching the network. This
    // makes the persistent logo cache useful on the very first startup frame.
    for candidate in &candidates {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        candidate.as_str().hash(&mut hasher);
        let stem = format!("{:016x}", hasher.finish());
        for extension in ["png", "webp", "jpg"] {
            let path = directory.join(format!("{stem}.{extension}"));
            if path.is_file() {
                return Some(path.to_string_lossy().into_owned());
            }
        }
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .ok()?;
    for candidate in candidates {
        let Ok(response) = client.get(candidate.clone()).send().await else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let Some(content_type) = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_ascii_lowercase)
        else {
            continue;
        };
        let extension = if content_type.contains("png") {
            "png"
        } else if content_type.contains("webp") {
            "webp"
        } else if content_type.contains("jpeg") || content_type.contains("jpg") {
            "jpg"
        } else {
            continue;
        };
        let Ok(bytes) = response.bytes().await else {
            continue;
        };
        if bytes.is_empty() || bytes.len() > 2 * 1024 * 1024 {
            continue;
        }

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        candidate.as_str().hash(&mut hasher);
        let path = directory.join(format!("{:016x}.{extension}", hasher.finish()));
        if !path.exists() {
            std::fs::write(&path, bytes).ok()?;
        }
        return Some(path.to_string_lossy().into_owned());
    }
    None
}

fn channel_variant_suffix(name: &str) -> Option<(&str, bool)> {
    let trimmed = name.trim_end();
    let lower = trimmed.to_ascii_lowercase();
    for suffix in [
        "uhd", "fhd", "1080p", "720p", "4k", "hd", "sd", "576p", "480p",
    ] {
        if lower.ends_with(suffix) {
            let prefix = &trimmed[..trimmed.len() - suffix.len()];
            if prefix
                .chars()
                .last()
                .is_some_and(|ch| !ch.is_ascii_alphanumeric())
            {
                return Some((
                    prefix.trim_end_matches(|ch: char| !ch.is_ascii_alphanumeric()),
                    matches!(suffix, "uhd" | "fhd" | "1080p" | "720p" | "4k" | "hd"),
                ));
            }
        }
    }
    None
}

/// Build a normalized SDT-name lookup only for unambiguous playlist
/// identities. A plain HashMap collect silently picked the last channel when
/// two entries normalized to the same name, attaching EIT to the wrong one.
fn unique_epg_channel_names(channels: &[ChannelEntry]) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let mut ambiguous = std::collections::HashSet::new();
    for channel in channels {
        let key = normalize_epg_channel_name(&channel.name);
        if key.is_empty() || ambiguous.contains(&key) {
            continue;
        }
        if names.remove(&key).is_some() {
            ambiguous.insert(key);
        } else {
            names.insert(key, channel.name.clone());
        }
    }
    names
}

fn normalize_epg_channel_name(name: &str) -> String {
    let base = channel_variant_suffix(name)
        .map(|(base, _)| base)
        .unwrap_or(name);
    let identity = normalized_channel_identity(base);
    // The Dutch cable service formerly branded as Disney Channel is now
    // announced in DVB SDT/XMLTV data as Disney TV. Keep both names on one
    // EPG identity so the playlist's existing channel entry keeps its guide.
    match identity.as_str() {
        "disney tv" | "disney channel" => "disney channel".into(),
        _ => identity,
    }
}

fn programme_matches_channel(programme: &Programme, channel: &ChannelEntry) -> bool {
    let programme_id = &programme.channel_id;
    programme_id == &channel.name
        || channel.tvg_id.as_deref() == Some(programme_id.as_str())
        || normalized_channel_identity(programme_id) == normalized_channel_identity(&channel.name)
        || normalize_epg_channel_name(programme_id) == normalize_epg_channel_name(&channel.name)
        || channel.tvg_id.as_deref().is_some_and(|tvg_id| {
            programme_id == tvg_id
                || normalized_channel_identity(programme_id) == normalized_channel_identity(tvg_id)
                || normalize_epg_channel_name(programme_id) == normalize_epg_channel_name(tvg_id)
        })
}

fn normalized_channel_identity(name: &str) -> String {
    name.split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| word.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(" ")
}

fn variant_identity(name: &str) -> Option<(String, bool)> {
    let (base, is_hd) = channel_variant_suffix(name)?;
    let identity = normalized_channel_identity(base);
    (!identity.is_empty()).then_some((identity, is_hd))
}

fn channel_entry_variant(channel: &ChannelData) -> Option<(String, bool)> {
    match (variant_identity(&channel.0), channel.7) {
        (Some((identity, _)), Some(is_hd)) => Some((identity, is_hd)),
        (Some(variant), None) => Some(variant),
        (None, Some(is_hd)) => {
            let identity = normalized_channel_identity(&channel.0);
            (!identity.is_empty()).then_some((identity, is_hd))
        }
        (None, None) => None,
    }
}

fn group_channel_variants(raw: Vec<ChannelData>) -> Vec<ChannelData> {
    let mut consumed = vec![false; raw.len()];
    let mut grouped = Vec::with_capacity(raw.len());
    for index in 0..raw.len() {
        if consumed[index] {
            continue;
        }
        let current_variant = channel_entry_variant(&raw[index]);
        let identity = current_variant
            .as_ref()
            .map(|(identity, _)| identity.clone())
            .unwrap_or_else(|| normalized_channel_identity(&raw[index].0));
        let counterpart = (index + 1..raw.len()).find(|other| {
            if consumed[*other] {
                return false;
            }
            match (
                current_variant.as_ref(),
                channel_entry_variant(&raw[*other]),
            ) {
                (Some((identity, is_hd)), Some((other_identity, other_is_hd))) => {
                    identity == &other_identity && *is_hd != other_is_hd
                }
                (Some((identity, _)), None) => {
                    normalized_channel_identity(&raw[*other].0) == identity.as_str()
                }
                (None, Some((other_identity, _))) => identity == other_identity,
                (None, None) => false,
            }
        });

        if let Some(other_index) = counterpart {
            let other_variant = channel_entry_variant(&raw[other_index]);
            let current_is_hd = current_variant
                .as_ref()
                .map(|(_, is_hd)| *is_hd)
                .unwrap_or_else(|| other_variant.as_ref().is_some_and(|(_, is_hd)| !*is_hd));
            let (hd, sd) = if current_is_hd {
                (&raw[index], &raw[other_index])
            } else {
                (&raw[other_index], &raw[index])
            };
            let canonical_name = channel_variant_suffix(&hd.0)
                .map(|(base, _)| base.to_owned())
                .unwrap_or_else(|| hd.0.clone());
            grouped.push((
                canonical_name,
                hd.1.clone(),
                hd.2.clone(),
                hd.3.clone().or_else(|| sd.3.clone()),
                hd.4.clone().or_else(|| sd.4.clone()),
                Some(hd.2.clone()),
                Some(sd.2.clone()),
                None,
            ));
            consumed[index] = true;
            consumed[other_index] = true;
        } else {
            grouped.push(raw[index].clone());
            consumed[index] = true;
        }
    }
    deduplicate_channel_entries(grouped)
}

fn deduplicate_channel_entries(channels: Vec<ChannelData>) -> Vec<ChannelData> {
    let mut seen_urls = HashSet::new();
    let mut seen_names = HashSet::new();
    channels
        .into_iter()
        .filter(|channel| {
            let identity = normalized_channel_identity(&channel.0);
            seen_urls.insert(channel.2.clone()) && seen_names.insert(identity)
        })
        .collect()
}

async fn channel_entries<'a>(
    channels: impl Iterator<Item = &'a fritz_tv_core::Channel>,
) -> Vec<ChannelData> {
    let channels: Vec<_> = channels.collect();
    let logos = futures_util::future::join_all(channels.iter().map(|channel| async move {
        let avm_generated = channel
            .logo
            .as_ref()
            .is_some_and(|url| matches!(url.host_str(), Some("download.avm.de" | "tv.avm.de")));
        // Keep explicit playlist artwork first. FRITZ!Box-generated AVM URLs are
        // only a fallback because the AVM archive has many coverage gaps.
        if !avm_generated {
            // Explicit M3U artwork is authoritative; only consult the shared
            // catalogue when the playlist does not provide a usable image.
            if let Some(path) = cached_logo(channel.logo.as_ref()).await {
                return Some(path);
            }
            if let Some(url) = iptv_org_logo_url(&channel.name, channel.tvg_id.as_deref()).await
                && let Some(path) = cached_logo(Some(&url)).await
            {
                return Some(path);
            }
        } else {
            // Resolve FRITZ!Box service names against AVM's DVB logo catalogue
            // before third-party name aliases, which can collide across
            // countries (for example "One" and "10 Bold").
            if let Some(path) = cached_logo(channel.logo.as_ref()).await {
                return Some(path);
            }
        }
        let quality = channel
            .attributes
            .get("cosmic-fritz-tv-quality")
            .map(String::as_str)
            .unwrap_or("sd");
        // Match the exact compact filenames used by the FRITZ!Box DVB-C
        // interface first; the public archive is only a fallback.
        let fritzbox_logo = crate::fritzbox::fritzbox_logo_url(&channel.name, quality);
        if let Some(path) = cached_logo(fritzbox_logo.as_ref()).await {
            return Some(path);
        }
        let derived = crate::fritzbox::avm_logo_url(&channel.name, quality);
        if let Some(path) = cached_logo(derived.as_ref()).await {
            return Some(path);
        }
        // Do not guess FRITZ!Box channel artwork from a third-party
        // country-agnostic name catalogue. A collision (e.g. "One") can
        // silently replace a correct broadcaster logo with another channel.
        None
    }))
    .await;
    let raw: Vec<ChannelData> = channels
        .into_iter()
        .zip(logos)
        .map(|(channel, logo)| {
            let detail = channel
                .group
                .clone()
                .unwrap_or_else(|| channel.url.host_str().unwrap_or("Stream").to_owned());
            (
                channel.name.clone(),
                detail,
                channel.url.to_string(),
                logo,
                channel.tvg_id.clone(),
                None,
                None,
                channel
                    .attributes
                    .get("cosmic-fritz-tv-quality")
                    .and_then(|quality| match quality.as_str() {
                        "hd" => Some(true),
                        "sd" => Some(false),
                        _ => None,
                    }),
            )
        })
        .collect();
    group_channel_variants(raw)
}

fn clear_saved_channel_imports() -> Result<(), String> {
    let data_dir = app_data_dir()?;
    std::fs::create_dir_all(&data_dir).map_err(|error| error.to_string())?;
    let mut store = Store::open(data_dir.join("tv.sqlite3")).map_err(|error| error.to_string())?;
    store
        .clear_channel_imports()
        .map_err(|error| error.to_string())
}

async fn import_fritzbox_playlist(
    address: String,
    username: String,
    password: String,
    clear_existing: bool,
) -> Result<(Vec<ChannelData>, String), String> {
    let address = crate::fritzbox::validate_manual_address(&address)?;
    let playlist = crate::fritzbox::fetch_channel_playlist(&address, &username, &password).await?;
    let logo_count = playlist
        .channels
        .iter()
        .filter(|channel| channel.logo.is_some())
        .count();
    let data_dir = app_data_dir()?;
    std::fs::create_dir_all(&data_dir).map_err(|error| error.to_string())?;
    let mut store = Store::open(data_dir.join("tv.sqlite3")).map_err(|error| error.to_string())?;
    let source = format!("FRITZ!Box at {address}");
    store
        .import_playlist_with_clear(&source, &playlist, clear_existing)
        .map_err(|error| error.to_string())?;
    let tv = channel_entries(playlist.channels.iter()).await;
    let source = format!("{source} · {logo_count} logo URL(s) in channel list");
    Ok((tv, source))
}

async fn import_playlist(clear_existing: bool) -> Result<(Vec<ChannelData>, String), String> {
    let Some(file) = rfd::AsyncFileDialog::new()
        .add_filter("M3U playlists", &["m3u", "m3u8"])
        .pick_file()
        .await
    else {
        return Err("Import cancelled".into());
    };

    let path = file.path().to_path_buf();
    let source = path.display().to_string();
    let bytes = file.read().await;
    let input = String::from_utf8(bytes)
        .map_err(|error| format!("Playlist is not valid UTF-8: {error}"))?;
    let base = Url::from_directory_path(path.parent().unwrap_or_else(|| Path::new("."))).ok();
    let playlist =
        Playlist::parse_with_base(&input, base.as_ref()).map_err(|error| error.to_string())?;

    let data_dir = app_data_dir()?;
    std::fs::create_dir_all(&data_dir).map_err(|error| error.to_string())?;
    let mut store = Store::open(data_dir.join("tv.sqlite3")).map_err(|error| error.to_string())?;
    store
        .import_playlist_with_clear(&source, &playlist, clear_existing)
        .map_err(|error| error.to_string())?;
    let tv = channel_entries(playlist.channels.iter()).await;
    Ok((
        tv,
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
    ))
}

async fn download_all_channel_logos(
    progress: Arc<Mutex<(usize, usize)>>,
) -> Result<(Vec<ChannelData>, usize, usize), String> {
    let database = app_data_dir()?.join("tv.sqlite3");
    if !database.exists() {
        return Ok((Vec::new(), 0, 0));
    }
    let store = Store::open(database).map_err(|error| error.to_string())?;
    let channels = store.load_channels().map_err(|error| error.to_string())?;
    let total = channels.len();
    if let Ok(mut state) = progress.lock() {
        *state = (0, total);
    }
    let mut tv_raw = Vec::new();
    let mut completed = 0usize;
    for batch in channels.chunks(8) {
        let logos = futures_util::future::join_all(batch.iter().map(|channel| {
            let quality = channel
                .attributes
                .get("cosmic-fritz-tv-quality")
                .map(String::as_str)
                .unwrap_or("sd");
            async move {
                let avm_generated = channel.logo.as_ref().is_some_and(|url| {
                    matches!(url.host_str(), Some("download.avm.de" | "tv.avm.de"))
                });
                if !avm_generated {
                    if let Some(path) = cached_logo(channel.logo.as_ref()).await {
                        return Some(path);
                    }
                    if let Some(url) =
                        iptv_org_logo_url(&channel.name, channel.tvg_id.as_deref()).await
                        && let Some(path) = cached_logo(Some(&url)).await
                    {
                        return Some(path);
                    }
                } else if let Some(path) = cached_logo(channel.logo.as_ref()).await {
                    return Some(path);
                }
                let fritzbox_logo = crate::fritzbox::fritzbox_logo_url(&channel.name, quality);
                if let Some(path) = cached_logo(fritzbox_logo.as_ref()).await {
                    return Some(path);
                }
                let derived = crate::fritzbox::avm_logo_url(&channel.name, quality);
                if let Some(path) = cached_logo(derived.as_ref()).await {
                    return Some(path);
                }
                // FRITZ!Box channel names are not globally unique; never
                // substitute third-party artwork when AVM has no matching asset.
                None
            }
        }))
        .await;
        for (channel, logo) in batch.iter().zip(logos) {
            let detail = channel
                .group
                .clone()
                .unwrap_or_else(|| channel.url.host_str().unwrap_or("Stream").to_owned());
            let entry = (
                channel.name.clone(),
                detail,
                channel.url.to_string(),
                logo,
                channel.tvg_id.clone(),
                None,
                None,
                channel
                    .attributes
                    .get("cosmic-fritz-tv-quality")
                    .and_then(|quality| match quality.as_str() {
                        "hd" => Some(true),
                        "sd" => Some(false),
                        _ => None,
                    }),
            );
            tv_raw.push(entry);
            completed += 1;
        }
        if let Ok(mut state) = progress.lock() {
            *state = (completed, total);
        }
    }
    let tv = group_channel_variants(tv_raw);
    let downloaded = tv.iter().filter(|channel| channel.3.is_some()).count();
    Ok((tv, downloaded, total))
}

fn cached_logo_path(url: Option<&Url>) -> Option<String> {
    use std::hash::{Hash, Hasher};
    let url = url?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.as_str().hash(&mut hasher);
    let stem = format!("{:016x}", hasher.finish());
    let directory = app_data_dir().ok()?.join("logos");
    for extension in ["png", "webp", "jpg"] {
        let path = directory.join(format!("{stem}.{extension}"));
        if path.is_file() {
            return Some(path.to_string_lossy().into_owned());
        }
    }
    None
}

async fn load_saved_channels() -> Result<Vec<ChannelData>, String> {
    let database = app_data_dir()?.join("tv.sqlite3");
    if !database.exists() {
        return Ok(Vec::new());
    }
    let store = Store::open(database).map_err(|error| error.to_string())?;
    let channels = store.load_channels().map_err(|error| error.to_string())?;
    // Paint already-cached artwork in the first library render. Network
    // resolution happens in the separate background logo task.
    let mut tv_raw = Vec::new();
    for channel in &channels {
        let detail = channel
            .group
            .clone()
            .unwrap_or_else(|| channel.url.host_str().unwrap_or("Stream").to_owned());
        let cached = cached_logo_path(channel.logo.as_ref());
        let entry = (
            channel.name.clone(),
            detail,
            channel.url.to_string(),
            cached,
            channel.tvg_id.clone(),
            None,
            None,
            channel
                .attributes
                .get("cosmic-fritz-tv-quality")
                .and_then(|quality| match quality.as_str() {
                    "hd" => Some(true),
                    "sd" => Some(false),
                    _ => None,
                }),
        );
        tv_raw.push(entry);
    }
    Ok(group_channel_variants(tv_raw))
}

async fn import_xmltv() -> Result<Vec<Programme>, String> {
    let Some(file) = rfd::AsyncFileDialog::new()
        .add_filter("XMLTV programme guides", &["xml", "xmltv", "gz"])
        .pick_file()
        .await
    else {
        return Err("EPG import cancelled".into());
    };
    let bytes = file.read().await;
    let input = decode_xmltv_bytes(&bytes)?;
    let mut guide = XmltvGuide::parse(&input).map_err(|e| e.to_string())?;
    // Import only the rolling 4-hour history through the next 24 hours.
    // Store-level filtering applies the same window to DVB EIT and persisted data.
    let now = chrono::Utc::now().timestamp();
    let past_cutoff = now.saturating_sub(4 * 60 * 60);
    let future_cutoff = now.saturating_add(24 * 60 * 60);
    guide
        .programmes
        .retain(|programme| programme.end > past_cutoff && programme.start <= future_cutoff);
    guide.programmes.sort_by_key(|programme| programme.start);
    guide.programmes.truncate(5_000);
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let store = Store::open(dir.join("tv.sqlite3")).map_err(|e| e.to_string())?;
    let channels = store.load_channels().map_err(|e| e.to_string())?;
    let xml_names: HashMap<String, String> = guide
        .channels
        .iter()
        .map(|channel| (channel.id.clone(), channel.display_name.clone()))
        .collect();
    // Display names commonly differ only by provider HD/SD suffixes or
    // punctuation. Resolve those to the canonical imported channel name,
    // but only when the normalized name is unambiguous.
    let mut channels_by_name: HashMap<String, Vec<String>> = HashMap::new();
    for channel in &channels {
        channels_by_name
            .entry(normalize_epg_channel_name(&channel.name))
            .or_default()
            .push(channel.name.clone());
    }
    for programme in &mut guide.programmes {
        let display_name = xml_names
            .get(&programme.channel_id)
            .map(String::as_str)
            .unwrap_or("");
        let by_tvg_id = channels
            .iter()
            .find(|channel| channel.tvg_id.as_deref() == Some(programme.channel_id.as_str()));
        let by_display_name = if display_name.is_empty() {
            None
        } else {
            channels_by_name
                .get(&normalize_epg_channel_name(display_name))
                .filter(|matches| matches.len() == 1)
                .and_then(|matches| channels.iter().find(|channel| channel.name == matches[0]))
        };
        if let Some(channel) = by_tvg_id.or(by_display_name) {
            programme.channel_id = channel.name.clone();
        }
    }
    // Normalize channel identity first, then collapse entries whose providers
    // disagree by only a few minutes on the same programme's start time.
    guide.programmes = fritz_tv_core::deduplicate_programmes(guide.programmes);
    for programme in &guide.programmes {
        store
            .replace_xmltv_programme(programme)
            .map_err(|e| e.to_string())?;
    }
    store.load_programmes().map_err(|e| e.to_string())
}

fn decode_xmltv_bytes(bytes: &[u8]) -> Result<String, String> {
    use std::io::Read;

    let decoded = if bytes.starts_with(&[0x1f, 0x8b]) {
        const MAX_XMLTV_BYTES: u64 = 512 * 1024 * 1024;
        let decoder = flate2::read::GzDecoder::new(bytes);
        let mut limited = decoder.take(MAX_XMLTV_BYTES + 1);
        let mut output = Vec::new();
        limited
            .read_to_end(&mut output)
            .map_err(|error| format!("Could not decompress XMLTV guide: {error}"))?;
        if output.len() as u64 > MAX_XMLTV_BYTES {
            return Err("Decompressed XMLTV guide exceeds the 512 MiB safety limit".into());
        }
        output
    } else {
        bytes.to_vec()
    };

    let (mut text, encoding_name) = if decoded.starts_with(&[0xEF, 0xBB, 0xBF]) {
        (
            String::from_utf8(decoded[3..].to_vec())
                .map_err(|error| format!("XMLTV file contains invalid UTF-8: {error}"))?,
            "UTF-8".to_owned(),
        )
    } else if decoded.starts_with(&[0xFF, 0xFE]) || decoded.starts_with(&[0xFE, 0xFF]) {
        decode_xmltv_utf16(&decoded[2..], decoded[0] == 0xFF)?
    } else if decoded.starts_with(&[0x00, 0x3C, 0x00, 0x3F]) {
        decode_xmltv_utf16(&decoded, false)?
    } else if decoded.starts_with(&[0x3C, 0x00, 0x3F, 0x00]) {
        decode_xmltv_utf16(&decoded, true)?
    } else {
        let declared = xmltv_declared_encoding(&decoded);
        let label = declared.as_deref().unwrap_or("utf-8");
        let encoding = encoding_rs::Encoding::for_label(label.as_bytes())
            .ok_or_else(|| format!("Unsupported XMLTV character encoding: {label}"))?;
        let (value, had_errors) = encoding.decode_without_bom_handling(&decoded);
        if had_errors {
            // A substantial number of XMLTV providers publish Western
            // European feeds as Windows-1252/ISO-8859-1 without an XML
            // encoding declaration. Only use this fallback when UTF-8 was
            // assumed; an explicitly declared encoding remains authoritative.
            if declared.is_none() && encoding == encoding_rs::UTF_8 {
                let (fallback, fallback_errors) =
                    encoding_rs::WINDOWS_1252.decode_without_bom_handling(&decoded);
                if fallback_errors {
                    return Err("XMLTV contains invalid character data".into());
                }
                (
                    fallback.into_owned(),
                    "Windows-1252 (undeclared fallback)".to_owned(),
                )
            } else {
                return Err(format!(
                    "XMLTV contains invalid {} encoded text",
                    encoding.name()
                ));
            }
        } else {
            (value.into_owned(), encoding.name().to_owned())
        }
    };

    // The bytes have already been decoded. Tell the XML parser the resulting
    // character stream is UTF-8 rather than the source file's original encoding.
    normalize_xmltv_declaration(&mut text);
    let _ = encoding_name;
    Ok(text)
}

fn decode_xmltv_utf16(bytes: &[u8], little_endian: bool) -> Result<(String, String), String> {
    if !bytes.len().is_multiple_of(2) {
        return Err("XMLTV UTF-16 data has an incomplete code unit".into());
    }
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect::<Vec<_>>();
    let text = String::from_utf16(&units)
        .map_err(|error| format!("XMLTV contains invalid UTF-16 text: {error}"))?;
    Ok((
        text,
        if little_endian {
            "UTF-16LE"
        } else {
            "UTF-16BE"
        }
        .to_owned(),
    ))
}

fn xmltv_declared_encoding(bytes: &[u8]) -> Option<String> {
    let prefix = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]);
    let declaration_end = prefix.find("?>")?;
    let declaration = &prefix[..declaration_end];
    let lower = declaration.to_ascii_lowercase();
    let position = lower.find("encoding")? + "encoding".len();
    let attribute = declaration[position..].trim_start();
    let equal = attribute.find('=')?;
    let value = attribute[equal + 1..].trim_start();
    let quote = value.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let value = &value[quote.len_utf8()..];
    let end = value.find(quote)?;
    Some(value[..end].to_owned())
}

fn normalize_xmltv_declaration(text: &mut String) {
    let Some(end) = text.find("?>") else {
        return;
    };
    let declaration = &text[..end];
    let lower = declaration.to_ascii_lowercase();
    let Some(position) = lower.find("encoding") else {
        return;
    };
    let after_name = position + "encoding".len();
    let Some(relative_equal) = declaration[after_name..].find('=') else {
        return;
    };
    let value_start = after_name + relative_equal + 1;
    let quote = match declaration[value_start..].trim_start().chars().next() {
        Some('\'') => '\'',
        Some('"') => '"',
        _ => return,
    };
    let leading = declaration[value_start..].len() - declaration[value_start..].trim_start().len();
    let quoted_start = value_start + leading;
    let content_start = quoted_start + 1;
    let Some(content_end_relative) = text[content_start..end].find(quote) else {
        return;
    };
    let content_end = content_start + content_end_relative;
    text.replace_range(content_start..content_end, "UTF-8");
}

#[cfg(test)]
mod favorite_right_click_tests {
    use super::{ChannelFilter, Page, release_favorite_right_click};

    #[test]
    fn a_right_click_on_the_same_channel_toggles_it() {
        let mut pending = Some((Page::Tv, "http://a".to_owned()));
        assert_eq!(
            release_favorite_right_click(&mut pending, Page::Tv, "http://a"),
            Some("http://a".to_owned())
        );
        assert!(pending.is_none());
    }

    #[test]
    fn a_release_on_another_channel_does_nothing() {
        let mut pending = Some((Page::Tv, "http://a".to_owned()));
        assert!(release_favorite_right_click(&mut pending, Page::Tv, "http://b").is_none());
        assert!(pending.is_none());
    }

    #[test]
    fn a_release_without_a_press_does_nothing() {
        let mut pending = None;
        assert!(release_favorite_right_click(&mut pending, Page::Tv, "http://a").is_none());
    }

    #[test]
    fn the_filter_cycles_through_all_favourites_and_not_favourites() {
        assert_eq!(ChannelFilter::All.next(), ChannelFilter::Favorites);
        assert_eq!(ChannelFilter::Favorites.next(), ChannelFilter::NotFavorites);
        assert_eq!(ChannelFilter::NotFavorites.next(), ChannelFilter::All);
    }

    #[test]
    fn each_filter_allows_only_its_group() {
        assert!(ChannelFilter::All.allows(true) && ChannelFilter::All.allows(false));
        assert!(ChannelFilter::Favorites.allows(true));
        assert!(!ChannelFilter::Favorites.allows(false));
        assert!(!ChannelFilter::NotFavorites.allows(true));
        assert!(ChannelFilter::NotFavorites.allows(false));
    }
}

#[cfg(test)]
mod xmltv_encoding_tests {
    use super::*;

    #[test]
    fn decodes_windows_1252_and_normalizes_declaration() {
        let xml = b"<?xml version=\"1.0\" encoding=\"windows-1252\"?><tv><channel id=\"news\"/><programme channel=\"news\" start=\"20261231120000 +0000\" stop=\"20261231130000 +0000\"><title>Caf\xe9 \x96 Nieuws</title></programme></tv>";
        let decoded = decode_xmltv_bytes(xml).unwrap();
        assert!(decoded.contains("Café – Nieuws"));
        assert!(decoded.contains("encoding=\"UTF-8\""));
        assert!(XmltvGuide::parse(&decoded).is_ok());
    }

    #[test]
    fn decodes_utf16_with_bom() {
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-16\"?><tv><channel id=\"news\"/><programme channel=\"news\" start=\"20261231120000 +0000\" stop=\"20261231130000 +0000\"><title>Grüße</title></programme></tv>";
        let mut bytes = vec![0xFF, 0xFE];
        for unit in xml.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let decoded = decode_xmltv_bytes(&bytes).unwrap();
        assert!(decoded.contains("Grüße"));
        assert!(XmltvGuide::parse(&decoded).is_ok());
    }

    #[test]
    fn decodes_utf8_bom() {
        let xml = "\u{feff}<?xml version=\"1.0\" encoding=\"UTF-8\"?><tv><programme><title>Nieuws</title></programme></tv>";
        assert!(
            decode_xmltv_bytes(xml.as_bytes())
                .unwrap()
                .contains("Nieuws")
        );
    }

    #[test]
    fn detects_undeclared_windows_1252_xmltv() {
        let xml = b"<tv><channel id=\"news\"/><programme channel=\"news\" start=\"20261231120000 +0000\" stop=\"20261231130000 +0000\"><title>Caf\xe9 \x96 Nieuws</title></programme></tv>";
        let decoded = decode_xmltv_bytes(xml).unwrap();
        assert!(decoded.contains("Café – Nieuws"));
        assert!(XmltvGuide::parse(&decoded).is_ok());
    }

    #[test]
    fn explicit_utf8_declaration_is_not_silently_reinterpreted() {
        let xml = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><tv><programme><title>Caf\xe9</title></programme></tv>";
        assert!(decode_xmltv_bytes(xml).is_err());
    }
}

/// Distinguish a transport that stopped after working from a session that
/// has not delivered any valid media RTP yet. The latter uses session age,
/// not the decoder clock, so a missing VLC clock cannot suppress recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamRecoveryCause {
    RtpStopped,
    NoRtpObserved,
    VideoStopped,
}

/// A freshly started session may need longer than the steady-state video
/// threshold before its first decoded frame (libVLC probing, timeshift delay).
/// Restarting it during that window only repeats the same startup. Transport
/// failures are still handled by the RTP watchdog, which is not affected here.
const STARTUP_VIDEO_GRACE: Duration = Duration::from_secs(30);

fn startup_video_grace_active(
    cause: StreamRecoveryCause,
    first_frame_pending: bool,
    session_age: Option<Duration>,
) -> bool {
    cause == StreamRecoveryCause::VideoStopped
        && first_frame_pending
        && session_age.is_none_or(|age| age < STARTUP_VIDEO_GRACE)
}

fn stream_recovery_decision(
    video_age: Duration,
    rtp_age: Option<Duration>,
    session_age: Option<Duration>,
    cooldown_age: Option<Duration>,
) -> Option<(StreamRecoveryCause, Duration)> {
    let (cause, threshold, stalled) = match rtp_age {
        // Transport failure is authoritative and independent of decoder/appsink
        // timestamps. VLC may not expose an appsink clock at all; gating this
        // branch on video_age would then suppress recovery forever.
        Some(age) if age >= Duration::from_secs(5) => (
            StreamRecoveryCause::RtpStopped,
            Duration::from_secs(5),
            true,
        ),
        Some(_) => (
            StreamRecoveryCause::VideoStopped,
            Duration::from_secs(8),
            video_age >= Duration::from_secs(8),
        ),
        None => (
            StreamRecoveryCause::NoRtpObserved,
            Duration::from_secs(20),
            session_age.is_some_and(|age| age >= Duration::from_secs(20)),
        ),
    };
    let cooled_down = cooldown_age.is_none_or(|age| age >= Duration::from_secs(30));
    (stalled && cooled_down).then_some((cause, threshold))
}

fn playlist_restart_cooldown_ready(attempts: u8, cooldown_age: Option<Duration>) -> bool {
    attempts <= 3 && cooldown_age.is_none_or(|age| age >= Duration::from_secs(5))
}

fn playlist_restart_budget_expired(attempts: u8, stable_age: Option<Duration>) -> bool {
    attempts > 0 && stable_age.is_some_and(|age| age >= Duration::from_secs(60))
}

#[cfg(test)]
mod playlist_restart_cooldown_tests {
    use super::{playlist_restart_budget_expired, playlist_restart_cooldown_ready};
    use std::time::Duration;

    #[test]
    fn retries_are_spaced_and_bounded() {
        assert!(!playlist_restart_cooldown_ready(
            0,
            Some(Duration::from_secs(4))
        ));
        assert!(playlist_restart_cooldown_ready(
            0,
            Some(Duration::from_secs(5))
        ));
        assert!(playlist_restart_cooldown_ready(2, None));
        assert!(playlist_restart_cooldown_ready(3, None));
        assert!(!playlist_restart_cooldown_ready(4, None));
    }

    #[test]
    fn restart_budget_resets_only_after_a_full_minute_of_stable_playback() {
        assert!(!playlist_restart_budget_expired(
            0,
            Some(Duration::from_secs(120))
        ));
        assert!(!playlist_restart_budget_expired(
            2,
            Some(Duration::from_secs(59))
        ));
        assert!(playlist_restart_budget_expired(
            2,
            Some(Duration::from_secs(60))
        ));
        assert!(!playlist_restart_budget_expired(3, None));
    }
}

#[cfg(test)]
mod stream_recovery_decision_tests {
    use super::{StreamRecoveryCause, stream_recovery_decision};
    use std::time::Duration;

    #[test]
    fn transport_silence_recovers_after_five_seconds_only_after_rtp_was_seen() {
        assert!(
            stream_recovery_decision(
                Duration::from_secs(4),
                Some(Duration::from_secs(4)),
                Some(Duration::from_secs(20)),
                None
            )
            .is_none()
        );
        assert_eq!(
            stream_recovery_decision(
                Duration::from_secs(5),
                Some(Duration::from_secs(5)),
                Some(Duration::from_secs(20)),
                None
            ),
            Some((StreamRecoveryCause::RtpStopped, Duration::from_secs(5)))
        );
    }

    #[test]
    fn stopped_rtp_recovers_even_when_vlc_has_no_video_clock() {
        assert_eq!(
            stream_recovery_decision(
                Duration::ZERO,
                Some(Duration::from_secs(5)),
                Some(Duration::from_secs(20)),
                None
            ),
            Some((StreamRecoveryCause::RtpStopped, Duration::from_secs(5)))
        );
    }

    #[test]
    fn session_without_any_rtp_gets_twenty_second_startup_grace() {
        assert!(
            stream_recovery_decision(
                Duration::from_secs(7),
                None,
                Some(Duration::from_secs(19)),
                None
            )
            .is_none()
        );
        assert_eq!(
            stream_recovery_decision(
                Duration::from_secs(8),
                None,
                Some(Duration::from_secs(20)),
                None
            ),
            Some((StreamRecoveryCause::NoRtpObserved, Duration::from_secs(20)))
        );
    }

    #[test]
    fn missing_rtp_recovers_from_session_age_even_without_a_video_clock() {
        assert_eq!(
            stream_recovery_decision(Duration::ZERO, None, Some(Duration::from_secs(20)), None),
            Some((StreamRecoveryCause::NoRtpObserved, Duration::from_secs(20)))
        );
    }

    #[test]
    fn decoder_stall_with_recent_rtp_keeps_eight_second_grace_period() {
        assert!(
            stream_recovery_decision(
                Duration::from_secs(7),
                Some(Duration::from_secs(1)),
                Some(Duration::from_secs(20)),
                None
            )
            .is_none()
        );
        assert_eq!(
            stream_recovery_decision(
                Duration::from_secs(8),
                Some(Duration::from_secs(1)),
                Some(Duration::from_secs(20)),
                None
            ),
            Some((StreamRecoveryCause::VideoStopped, Duration::from_secs(8)))
        );
    }

    #[test]
    fn skipped_ui_frames_do_not_recover_while_decoded_progress_is_fresh() {
        // The watchdog age is measured from decoded frames reaching appsink,
        // not from the last frame the UI happened to present.
        assert!(
            stream_recovery_decision(
                Duration::from_secs(1),
                Some(Duration::from_secs(1)),
                Some(Duration::from_secs(20)),
                None
            )
            .is_none()
        );
    }

    #[test]
    fn recovery_cooldown_prevents_repeated_retunes() {
        assert!(
            stream_recovery_decision(
                Duration::from_secs(20),
                None,
                Some(Duration::from_secs(20)),
                Some(Duration::from_secs(29)),
            )
            .is_none()
        );
        assert!(
            stream_recovery_decision(
                Duration::from_secs(20),
                None,
                Some(Duration::from_secs(20)),
                Some(Duration::from_secs(30)),
            )
            .is_some()
        );
    }
}

/// Keep the remaining-time label visibility rule covered by unit tests.
#[cfg(test)]
fn remaining_time_label_visible(progress: f32) -> bool {
    progress.is_finite() && progress < 0.88
}
fn log_entries_last_lines(entries: &[String], count: usize) -> String {
    entries
        .iter()
        .rev()
        .take(count)
        .rev()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

fn log_entries_since(entries: &[String], cutoff: &str) -> String {
    entries
        .iter()
        .filter(|entry| entry.get(..19).is_some_and(|timestamp| timestamp >= cutoff))
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

fn weekday_name(day: u8) -> &'static str {
    match day {
        0 => "Monday",
        1 => "Tuesday",
        2 => "Wednesday",
        3 => "Thursday",
        4 => "Friday",
        5 => "Saturday",
        6 => "Sunday",
        _ => "Every day",
    }
}

fn weekday_from_label(label: &str) -> Option<u8> {
    match label {
        "Monday" => Some(0),
        "Tuesday" => Some(1),
        "Wednesday" => Some(2),
        "Thursday" => Some(3),
        "Friday" => Some(4),
        "Saturday" => Some(5),
        "Sunday" => Some(6),
        _ => None,
    }
}

fn local_weekday(timestamp: i64) -> u8 {
    chrono::DateTime::from_timestamp(timestamp, 0)
        .map(|value| {
            value
                .with_timezone(&chrono::Local)
                .weekday()
                .num_days_from_monday() as u8
        })
        .unwrap_or(0)
}

fn recording_title_matches(search_title: &str, epg_title: &str) -> bool {
    let tokens = |value: &str| -> Vec<String> {
        value
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|token| !token.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let search = tokens(search_title);
    let epg = tokens(epg_title);
    !search.is_empty() && epg.len() >= search.len() && epg[..search.len()] == search
}

fn load_recording_rules() -> Vec<RecordingRule> {
    app_data_dir()
        .ok()
        .and_then(|dir| Store::open(dir.join("tv.sqlite3")).ok())
        .and_then(|store| store.load_recording_rules().ok())
        .unwrap_or_default()
}

async fn load_saved_programmes() -> Result<Vec<Programme>, String> {
    let database = app_data_dir()?.join("tv.sqlite3");
    if !database.exists() {
        return Ok(Vec::new());
    }
    Store::open(database)
        .map_err(|e| e.to_string())?
        .load_programmes()
        .map_err(|e| e.to_string())
}

fn load_teletext_enabled() -> bool {
    app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("teletext-enabled")).ok())
        .map(|value| value.trim() != "false")
        .unwrap_or(true)
}

fn save_teletext_enabled(enabled: bool) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(
        dir.join("teletext-enabled"),
        if enabled { "true" } else { "false" },
    )
    .map_err(|error| error.to_string())
}

fn load_bool_preference(name: &str, default: bool) -> bool {
    app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join(name)).ok())
        .map(|value| value.trim() == "true")
        .unwrap_or(default)
}

fn save_bool_preference(name: &str, value: bool) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join(name), if value { "true" } else { "false" })
        .map_err(|error| error.to_string())
}

fn load_f32_preference(name: &str, default: f32, min: f32, max: f32) -> f32 {
    app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join(name)).ok())
        .and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|value| value.is_finite() && (min..=max).contains(value))
        .unwrap_or(default)
}

fn save_f32_preference(name: &str, value: f32) -> Result<(), String> {
    if !value.is_finite() {
        return Err("Video adjustment must be a finite number.".into());
    }
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join(name), value.to_string()).map_err(|error| error.to_string())
}

fn load_graphic_eq_plugin() -> fritz_tv_playback::GraphicEqPlugin {
    let plugin = fritz_tv_playback::GraphicEqPlugin::default();
    let enabled = app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("graphic-eq-enabled")).ok())
        .is_some_and(|value| value.trim() == "true");
    plugin.set_enabled(enabled);
    plugin.set_preamp(load_f32_preference("graphic-eq-preamp", 0.0, -20.0, 20.0));
    for index in 0..10 {
        plugin.set_band(
            index,
            load_f32_preference(&format!("graphic-eq-band-{index}"), 0.0, -20.0, 20.0),
        );
    }
    plugin
}

fn save_graphic_eq_enabled(enabled: bool) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("graphic-eq-enabled"), enabled.to_string())
        .map_err(|error| error.to_string())
}

fn load_video_aspect_ratio() -> String {
    app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("video-aspect-ratio")).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| matches!(value.as_str(), "Auto" | "4:3" | "16:9" | "Stretch"))
        .unwrap_or_else(|| "Auto".into())
}

fn save_video_aspect_ratio(value: &str) -> Result<(), String> {
    if !matches!(value, "Auto" | "4:3" | "16:9" | "Stretch") {
        return Err("Unsupported aspect-ratio mode.".into());
    }
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("video-aspect-ratio"), value).map_err(|error| error.to_string())
}

fn load_recording_retention_days() -> String {
    app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("recording-retention-days")).ok())
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|days| (1..=3650).contains(days))
        .unwrap_or(30)
        .to_string()
}

fn save_recording_retention_days(days: u32) -> Result<(), String> {
    if !(1..=3650).contains(&days) {
        return Err("Retention period must be between 1 and 3650 days.".into());
    }
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("recording-retention-days"), days.to_string())
        .map_err(|error| error.to_string())
}

fn save_timeshift_unlimited(enabled: bool) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("timeshift-unlimited"), enabled.to_string())
        .map_err(|error| error.to_string())
}

fn load_timeshift_reserve_enabled() -> bool {
    app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("timeshift-reserve-enabled")).ok())
        .map(|value| value.trim() == "true")
        .unwrap_or(true)
}

fn save_timeshift_reserve_enabled(enabled: bool) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("timeshift-reserve-enabled"), enabled.to_string())
        .map_err(|error| error.to_string())
}

fn load_timeshift_extended_enabled() -> bool {
    app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("timeshift-extended-enabled")).ok())
        .map(|value| value.trim() == "true")
        .unwrap_or(true)
}

fn save_timeshift_extended_enabled(enabled: bool) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("timeshift-extended-enabled"), enabled.to_string())
        .map_err(|error| error.to_string())
}

fn load_timeshift_ram() -> bool {
    app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("timeshift-ram")).ok())
        .map(|value| value.trim() == "true")
        .unwrap_or(false)
}
fn save_timeshift_ram(ram: bool) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("timeshift-ram"), ram.to_string()).map_err(|error| error.to_string())
}

fn load_timeshift_directory() -> String {
    app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("timeshift-directory")).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            app_data_dir()
                .map(|dir| dir.join("timeshift").to_string_lossy().into_owned())
                .unwrap_or_default()
        })
}

fn save_timeshift_directory(directory: &str) -> Result<(), String> {
    let path = Path::new(directory.trim());
    if !path.is_absolute() {
        return Err("Timeshift directory must be an absolute path.".into());
    }
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(
        dir.join("timeshift-directory"),
        path.to_string_lossy().as_bytes(),
    )
    .map_err(|error| error.to_string())
}

fn load_timeshift_capacity_gib() -> String {
    app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("timeshift-capacity-gib")).ok())
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|gib| *gib >= 1)
        .unwrap_or(8)
        .to_string()
}

fn parse_timeshift_capacity_gib(value: &str, ram: bool) -> Result<u32, String> {
    let gib = value
        .trim()
        .parse::<u32>()
        .map_err(|_| "Timeshift capacity must be a whole number of GiB.".to_owned())?;
    let minimum = if ram { 1 } else { 8 };
    let maximum = if ram { 8 } else { u32::MAX };
    if !(minimum..=maximum).contains(&gib) {
        return Err(if ram {
            "RAM timeshift capacity must be between 1 and 8 GiB.".to_owned()
        } else {
            "Disk timeshift capacity must be at least 8 GiB.".to_owned()
        });
    }
    Ok(gib)
}

fn save_timeshift_capacity_gib(gib: u32) -> Result<(), String> {
    if gib == 0 {
        return Err("Timeshift capacity must be at least 1 GiB.".into());
    }
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("timeshift-capacity-gib"), gib.to_string())
        .map_err(|error| error.to_string())
}

fn validate_timeshift_disk_capacity(
    directory: &Path,
    capacity_gib: u32,
    reserve_enabled: bool,
) -> Result<(), String> {
    const GIB: u64 = 1024 * 1024 * 1024;
    const FREE_SPACE_RESERVE_BYTES: u64 = 25_000_000_000;
    let available = TimeshiftStore::available_bytes_on_filesystem(directory)
        .map_err(|error| error.to_string())?;
    // Existing ring files already consume filesystem space, but count toward
    // the configured capacity. Include them when checking a live reconfigure
    // or application restart so a nearly-full existing ring is not rejected.
    let retained = std::fs::read_dir(directory)
        .map_err(|error| error.to_string())?
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("segment-") && name.ends_with(".ts")
        })
        .filter_map(|entry| entry.metadata().ok().map(|metadata| metadata.len()))
        .fold(0_u64, u64::saturating_add);
    let reserve = if reserve_enabled {
        FREE_SPACE_RESERVE_BYTES
    } else {
        0
    };
    let usable = available.saturating_add(retained).saturating_sub(reserve);
    let requested = u64::from(capacity_gib).saturating_mul(GIB);
    if requested > usable {
        let maximum_gib = usable / GIB;
        return Err(format!(
            "The selected destination can currently support up to {maximum_gib} GiB of timeshift{}; requested {capacity_gib} GiB.",
            if reserve_enabled {
                " while keeping 25 GB free"
            } else {
                ""
            }
        ));
    }
    Ok(())
}

fn reconfigure_timeshift_store(
    store: &TimeshiftStore,
    directory: &str,
    capacity_gib: &str,
    _unlimited: bool,
    ram: bool,
    reserve_enabled: bool,
) -> Result<(), String> {
    let path = Path::new(directory.trim());
    if !path.is_absolute() {
        return Err("Timeshift directory must be an absolute path.".into());
    }
    const SEGMENT_BYTES: u64 = 188 * 1_427_848; // 256 MiB minus 32 bytes, aligned to MPEG-TS packets.
    let capacity = parse_timeshift_capacity_gib(capacity_gib, ram)?;
    if !ram {
        validate_timeshift_disk_capacity(path, capacity, reserve_enabled)?;
    }
    let segment_count = timeshift_segments_for_capacity(capacity)?;
    store
        .reconfigure(path, SEGMENT_BYTES, segment_count)
        .map_err(|error| error.to_string())
}

fn configure_timeshift_store(
    store: &mut Option<TimeshiftStore>,
    directory: &str,
    capacity_gib: &str,
    unlimited: bool,
    ram: bool,
    reserve_enabled: bool,
) -> Result<(), String> {
    if let Some(existing) = store.as_ref() {
        reconfigure_timeshift_store(
            existing,
            directory,
            capacity_gib,
            unlimited,
            ram,
            reserve_enabled,
        )
    } else {
        *store = Some(open_timeshift_store(
            directory,
            capacity_gib,
            unlimited,
            ram,
            reserve_enabled,
        )?);
        Ok(())
    }
}

fn open_mandatory_fallback_timeshift_store() -> Result<TimeshiftStore, String> {
    // Two 188-byte-aligned segments provide just over three seconds at
    // 70 Mbit/s. This mandatory-only tmpfs ring is independent of optional
    // extended pause/rewind retention.
    TimeshiftStore::open(
        "/dev/shm/cosmic-fritz-tv-timeshift-mandatory",
        188 * 70_000,
        2,
    )
    .map_err(|error| error.to_string())
}

fn configure_mandatory_fallback_timeshift_store(
    store: &mut Option<TimeshiftStore>,
) -> Result<(), String> {
    const DIRECTORY: &str = "/dev/shm/cosmic-fritz-tv-timeshift-mandatory";
    const SEGMENT_BYTES: u64 = 188 * 70_000;
    if let Some(existing) = store.as_ref() {
        existing
            .reconfigure_detached(DIRECTORY, SEGMENT_BYTES, 2)
            .map_err(|error| error.to_string())
    } else {
        *store = Some(open_mandatory_fallback_timeshift_store()?);
        Ok(())
    }
}

fn timeshift_segments_for_capacity(capacity_gib: u32) -> Result<usize, String> {
    const GIB: u128 = 1024 * 1024 * 1024;
    const SEGMENT_BYTES: u128 = 188 * 1_427_848;
    let capacity_bytes = u128::from(capacity_gib)
        .checked_mul(GIB)
        .ok_or_else(|| "Timeshift capacity is too large.".to_owned())?;
    let segments = capacity_bytes / SEGMENT_BYTES;
    if segments < 2 {
        return Err("Timeshift capacity must provide at least two segments.".into());
    }
    usize::try_from(segments)
        .map_err(|_| "Timeshift capacity is too large for this system.".to_owned())
}

fn open_timeshift_store(
    directory: &str,
    capacity_gib: &str,
    _unlimited: bool,
    ram: bool,
    reserve_enabled: bool,
) -> Result<TimeshiftStore, String> {
    let path = Path::new(directory.trim());
    if !path.is_absolute() {
        return Err("Timeshift directory must be an absolute path.".into());
    }
    const SEGMENT_BYTES: u64 = 188 * 1_427_848; // 256 MiB minus 32 bytes, aligned to MPEG-TS packets.
    let capacity = parse_timeshift_capacity_gib(capacity_gib, ram)?;
    if !ram {
        validate_timeshift_disk_capacity(path, capacity, reserve_enabled)?;
    }
    let segment_count = timeshift_segments_for_capacity(capacity)?;
    TimeshiftStore::open(path, SEGMENT_BYTES, segment_count).map_err(|error| error.to_string())
}

fn load_playback_engine() -> String {
    let Ok(dir) = app_data_dir() else {
        return "VLC".to_owned();
    };
    let preference = dir.join("playback-engine");
    let migration = dir.join("playback-engine-vlc-default-v1");

    // GStreamer was the application's previous default. Migrate that legacy
    // default once, while preserving explicit engine choices made afterwards.
    if !migration.exists() {
        let saved = std::fs::read_to_string(&preference)
            .ok()
            .map(|value| value.trim().to_owned());
        let engine = match saved.as_deref() {
            Some("VLC") => "VLC",
            Some("Automatic") => "Automatic",
            Some("GStreamer") | None => "VLC",
            _ => "VLC",
        };
        if engine == "VLC" {
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(&preference, engine);
        }
        let _ = std::fs::write(migration, "1");
        return engine.to_owned();
    }

    std::fs::read_to_string(preference)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| matches!(value.as_str(), "GStreamer" | "VLC" | "Automatic"))
        .unwrap_or_else(|| "VLC".to_owned())
}

fn save_playback_engine(engine: &str) -> Result<(), String> {
    if !matches!(engine, "GStreamer" | "VLC" | "Automatic") {
        return Err("Playback engine must be GStreamer, VLC or Automatic.".into());
    }
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("playback-engine"), engine).map_err(|error| error.to_string())
}

fn load_recording_bitrate_mbps() -> String {
    app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("recording-bitrate-mbps")).ok())
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|rate| (0.5..=100.0).contains(rate))
        .unwrap_or(8.0)
        .to_string()
}

fn save_recording_bitrate_mbps(rate: f64) -> Result<(), String> {
    if !(0.5..=100.0).contains(&rate) {
        return Err("Estimated bitrate must be between 0.5 and 100 Mbps.".into());
    }
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("recording-bitrate-mbps"), rate.to_string())
        .map_err(|error| error.to_string())
}

fn format_storage_size(bytes: u64) -> String {
    const GB: f64 = 1_000_000_000.0;
    const TB: f64 = 1_000_000_000_000.0;
    let size = bytes as f64;
    if size >= TB {
        format!("{:.2} TB", size / TB)
    } else if size >= GB {
        format!("{:.2} GB", size / GB)
    } else {
        format!("{:.0} MB", size / 1_000_000.0)
    }
}

fn load_recording_list_retention_days() -> String {
    app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("recording-list-retention-days")).ok())
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|days| (1..=3650).contains(days))
        .unwrap_or(14)
        .to_string()
}

fn save_recording_list_retention_days(days: u32) -> Result<(), String> {
    if !(1..=3650).contains(&days) {
        return Err("Recordings-list retention must be between 1 and 3650 days.".into());
    }
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("recording-list-retention-days"), days.to_string())
        .map_err(|error| error.to_string())
}

fn load_status_bar_visible() -> bool {
    app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("status-bar-visible")).ok())
        .map(|value| value.trim() != "false")
        .unwrap_or(true)
}

fn save_status_bar_visible(visible: bool) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(
        dir.join("status-bar-visible"),
        if visible { "true" } else { "false" },
    )
    .map_err(|error| error.to_string())
}

fn load_log_tab_visible() -> bool {
    app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("log-tab-visible")).ok())
        .map(|value| value.trim() != "false")
        .unwrap_or(true)
}

fn save_log_tab_visible(visible: bool) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(
        dir.join("log-tab-visible"),
        if visible { "true" } else { "false" },
    )
    .map_err(|error| error.to_string())
}

fn load_fritzbox_address() -> String {
    app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("fritzbox-address")).ok())
        .map(|value| value.trim().to_owned())
        .unwrap_or_default()
}

fn save_fritzbox_address(address: &str) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("fritzbox-address"), address).map_err(|error| error.to_string())
}

fn load_favorite_urls() -> HashSet<String> {
    app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("favorite-channels")).ok())
        .map(|contents| contents.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

fn save_favorite_urls(urls: &HashSet<String>) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let mut entries: Vec<_> = urls.iter().cloned().collect();
    entries.sort();
    std::fs::write(dir.join("favorite-channels"), entries.join("\n"))
        .map_err(|error| error.to_string())
}

fn save_channel_order(urls: &[String]) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("tv-channel-order"), urls.join("\n")).map_err(|error| error.to_string())
}

fn apply_channel_order(channels: &mut [ChannelEntry]) {
    let Some(contents) = app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("tv-channel-order")).ok())
    else {
        return;
    };
    let positions: HashMap<String, usize> = contents
        .lines()
        .enumerate()
        .map(|(index, url)| (url.to_owned(), index))
        .collect();
    channels.sort_by_key(|channel| positions.get(&channel.url).copied().unwrap_or(usize::MAX));
}

fn load_last_channel() -> Option<(Page, String)> {
    let value = std::fs::read_to_string(app_data_dir().ok()?.join("last-channel")).ok()?;
    let (page, url) = value.trim().split_once('\n')?;
    if page != "tv" {
        return None;
    }
    let page = Page::Tv;
    if url.is_empty() {
        return None;
    }
    Some((page, url.to_owned()))
}

fn save_last_channel(page: Page, url: &str) -> Result<(), String> {
    if page != Page::Tv {
        return Ok(());
    }
    let page = "tv";
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("last-channel"), format!("{page}\n{url}"))
        .map_err(|error| error.to_string())
}

fn app_data_dir() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("XDG_DATA_HOME") {
        return Ok(PathBuf::from(path).join("cosmic-fritz-tv"));
    }
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    Ok(PathBuf::from(home).join(".local/share/cosmic-fritz-tv"))
}

pub(crate) async fn shared_tuner_pool(
    pools: &Arc<Mutex<HashMap<SocketAddr, TunerPool>>>,
    server: SocketAddr,
) -> Result<TunerPool, String> {
    if let Some(pool) = pools
        .lock()
        .map_err(|_| "DVB-C tuner pool registry is poisoned".to_owned())?
        .get(&server)
        .cloned()
    {
        return Ok(pool);
    }

    // SAT>IP SDP declares the number of frontends for each delivery system.
    // Use the advertised DVB-C count exactly; do not silently substitute a
    // fixed/default number when discovery fails.
    let discovered = TunerPool::discover(server, 15000)
        .await
        .map_err(|error| format!("Could not discover DVB-C tuner capacity: {error}"))?;
    let mut registry = pools
        .lock()
        .map_err(|_| "SAT>IP tuner pool registry is poisoned".to_owned())?;
    Ok(registry.entry(server).or_insert(discovered).clone())
}

fn enqueue_eit(queue: &Arc<Mutex<Vec<Programme>>>, programme: Programme) {
    if let Ok(mut entries) = queue.lock()
        && entries.len() < 10_000
        && !entries.iter().any(|entry| entry.id == programme.id)
    {
        entries.push(programme);
    }
}

/// Continuously collect DVB EIT from each distinct multiplex. It only uses
/// try_tune(), so an occupied tuner is never waited on or taken from playback.
async fn run_background_epg_scan(
    channel_urls: Vec<String>,
    channel_names: HashMap<String, String>,
    pools: Arc<Mutex<HashMap<SocketAddr, TunerPool>>>,
    eit_queue: Arc<Mutex<Vec<Programme>>>,
) {
    let mut transponders: Vec<(SocketAddr, DvbCParams)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw_url in channel_urls {
        let Ok(url) = Url::parse(&raw_url) else {
            continue;
        };
        let Ok(Some(mut params)) = DvbCParams::from_satip_url(&url) else {
            continue;
        };
        let Some(host) = url.host_str() else {
            continue;
        };
        let port = url.port().unwrap_or(554);
        let Ok(mut addresses) = tokio::net::lookup_host((host, port)).await else {
            continue;
        };
        let Some(server) = addresses.find(|address| address.is_ipv4()) else {
            continue;
        };

        // PAT, SDT and DVB EIT provide service identity plus programme data
        // without streaming every elementary audio/video PID from the multiplex.
        params.pids = "0,17,18".into();
        if let Some((_, value)) = params.parameters.iter_mut().find(|(key, _)| key == "pids") {
            *value = "0,17,18".into();
        } else {
            params.parameters.push(("pids".into(), "0,17,18".into()));
        }
        let key = (
            server,
            params.source,
            params.frequency_mhz,
            params.symbol_rate,
            params.modulation.clone(),
        );
        if seen.insert(key) {
            transponders.push((server, params));
        }
    }
    if transponders.is_empty() {
        return;
    }

    loop {
        let mut tuner_busy = false;
        for (server, params) in &transponders {
            let pool = match shared_tuner_pool(&pools, *server).await {
                Ok(pool) => pool,
                Err(_) => continue,
            };
            let mut lease = match pool.try_tune(params).await {
                Ok(Some(lease)) => lease,
                Ok(None) => {
                    tuner_busy = true;
                    continue;
                }
                Err(_) => continue,
            };
            let transport = lease
                .session()
                .negotiated_transport
                .as_deref()
                .unwrap_or("");
            let Some((rtp_port, _)) = negotiated_server_ports(transport) else {
                let _ = lease.teardown().await;
                continue;
            };
            let expected_rtp = SocketAddr::new(server.ip(), rtp_port);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
            let mut sdt_assembler = fritz_tv_core::EitSectionAssembler::for_pid(0x0011);
            let mut eit_assembler = fritz_tv_core::EitSectionAssembler::default();
            let mut service_names = HashMap::<(u16, u16, u16), String>::new();
            let mut buffer = vec![0u8; 65536];
            let mut last_keepalive = Instant::now();

            while tokio::time::Instant::now() < deadline {
                match tokio::time::timeout(
                    Duration::from_secs(2),
                    lease.session().receive_rtp(&mut buffer),
                )
                .await
                {
                    Ok(Ok((length, source))) if source == expected_rtp => {
                        if let Ok(packet) = RtpPacket::parse(&buffer[..length])
                            && let Ok(ts) = packet.mpeg_ts()
                        {
                            for ts_packet in ts.as_chunks::<188>().0.iter() {
                                if let Ok(sections) = sdt_assembler.push_ts_packet(ts_packet) {
                                    for section in sections {
                                        if let Ok(services) =
                                            fritz_tv_core::DvbService::parse_sdt_section(&section)
                                        {
                                            for service in services {
                                                service_names.insert(
                                                    (
                                                        service.original_network_id,
                                                        service.transport_stream_id,
                                                        service.service_id,
                                                    ),
                                                    service.name,
                                                );
                                            }
                                        }
                                    }
                                }
                                if let Ok(sections) = eit_assembler.push_ts_packet(ts_packet) {
                                    for section in sections {
                                        if let Ok(events) =
                                            fritz_tv_core::EitEvent::parse_section(&section)
                                        {
                                            for event in events {
                                                let mut programme = event.programme;
                                                if let Some(service_name) = service_names.get(&(
                                                    event.original_network_id,
                                                    event.transport_stream_id,
                                                    event.service_id,
                                                )) && let Some(channel_name) = channel_names
                                                    .get(&normalize_epg_channel_name(service_name))
                                                {
                                                    programme.channel_id = channel_name.clone();
                                                }
                                                enqueue_eit(&eit_queue, programme);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Ok(Ok((_length, _other_source))) => {}
                    Err(_) => {}
                    Ok(Err(_)) => break,
                }
                if last_keepalive.elapsed() >= Duration::from_secs(25) {
                    if lease.session_mut().keep_alive().await.is_err() {
                        break;
                    }
                    last_keepalive = Instant::now();
                }
            }
            let _ = lease.teardown().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        // Repeat the full multiplex sweep regularly; XMLTV remains available
        // as a complementary source for longer-range programme schedules.
        // Retry quickly when every tuner was occupied; otherwise leave a
        // quiet interval between complete multiplex sweeps.
        tokio::time::sleep(if tuner_busy {
            Duration::from_secs(30)
        } else {
            Duration::from_secs(15 * 60)
        })
        .await;
    }
}

// Keep the SAT>IP stream's independently shared state explicit at its call boundary;
// bundling it solely to satisfy the lint would obscure ownership in this real-time path.
#[allow(clippy::too_many_arguments)]
async fn run_satip_stream(
    host: String,
    port: u16,
    params: DvbCParams,
    mut stop: oneshot::Receiver<()>,
    channel_names: HashMap<String, String>,
    eit_queue: Arc<Mutex<Vec<Programme>>>,
    progress: Arc<Mutex<Option<String>>>,
    bitrate: Arc<Mutex<Option<String>>>,
    timeshift_bitrate_bps: Arc<AtomicU64>,
    satip_log: Arc<Mutex<Vec<String>>>,
    tuner_pools: Arc<Mutex<HashMap<SocketAddr, TunerPool>>>,
    signal_quality: Arc<Mutex<Option<u8>>>,
    rtp_activity: Arc<Mutex<Option<Instant>>>,
    watch_ready: Arc<AtomicBool>,
    generation_counter: Arc<AtomicU64>,
    watch_generation: u64,
    mut timeshift_writer: Option<TimeshiftWriter>,
    timeshift_store: Option<TimeshiftStore>,
    timeshift_cursor: Arc<Mutex<Option<TimeshiftCursor>>>,
    timeshift_extended_runtime_active: Arc<AtomicBool>,
) -> Result<(), String> {
    let store = timeshift_store.clone().ok_or_else(|| {
        "Mandatory timeshift storage is unavailable; refusing direct playback".to_owned()
    })?;
    if timeshift_writer.is_none() {
        return Err("Mandatory timeshift writer is unavailable; refusing direct playback".into());
    }
    let mut addresses = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|error| format!("Could not resolve DVB-C tuner server: {error}"))?;
    let server: SocketAddr = addresses
        .find(|address| address.is_ipv4())
        .ok_or_else(|| "DVB-C tuner server has no IPv4 address".to_owned())?;
    if let Ok(mut slot) = progress.lock() {
        *slot = Some("Discovering DVB-C tuner capacity…".into());
    }
    let pool = tokio::select! {
        result = shared_tuner_pool(&tuner_pools, server) => result?,
        _ = &mut stop => return Ok(()),
    };
    if let Ok(mut slot) = progress.lock() {
        *slot = Some("Waiting for an available DVB-C tuner…".into());
    }
    let lease = tokio::select! {
        result = pool.tune(&params) => result
            .map_err(|error| format!("DVB-C tune failed: {error}")),
        _ = &mut stop => return Ok(()),
    }?;
    if let Ok(mut entries) = satip_log.lock() {
        entries.push(format!(
            "RTSP SETUP request:\n{}",
            lease.session().setup_request
        ));
        entries.push(format!(
            "RTSP SETUP response:\n{}",
            lease.session().setup_response
        ));
        entries.push(format!(
            "RTSP PLAY request:\n{}",
            lease.session().play_request
        ));
        entries.push(format!(
            "RTSP PLAY response:\n{}",
            lease.session().play_response
        ));
    }
    let client_port = lease
        .session()
        .rtp
        .local_addr()
        .map(|address| address.port())
        .unwrap_or_default();
    let negotiated_transport = lease
        .session()
        .negotiated_transport
        .as_deref()
        .unwrap_or("Transport header missing")
        .to_owned();
    let (server_rtp_port, server_rtcp_port) = negotiated_server_ports(&negotiated_transport)
        .ok_or_else(|| format!("SAT>IP server returned no valid server_port pair in Transport header: {negotiated_transport}"))?;
    let expected_rtp = SocketAddr::new(server.ip(), server_rtp_port);
    let expected_rtcp = SocketAddr::new(server.ip(), server_rtcp_port);
    // Recording can lease a spare frontend only after live playback has
    // acquired and retained its own tuner lease.
    if generation_counter.load(Ordering::Acquire) == watch_generation {
        watch_ready.store(true, Ordering::Release);
    }
    if let Ok(mut entries) = satip_log.lock() {
        let actual = lease.session().rtp_receive_buffer_bytes;
        entries.push(format!(
            "RTP socket receive buffer: {} KiB actual ({} MiB requested by the app).",
            actual / 1024,
            fritz_tv_core::satip::RTP_RECEIVE_BUFFER_BYTES / (1024 * 1024)
        ));
        if let Some(warning) = fritz_tv_core::satip::receive_buffer_shortfall(
            actual,
            fritz_tv_core::satip::RTP_RECEIVE_BUFFER_BYTES,
        ) {
            entries.push(warning);
        }
        entries.push(format!("Accepting RTP only from {expected_rtp} and RTCP only from {expected_rtcp}; other session packets will be discarded."));
    }
    if let Ok(mut slot) = progress.lock() {
        *slot = Some(format!(
            "SAT>IP tuner {} on local RTP port {client_port}; negotiated: {negotiated_transport}",
            lease.session().stream_id()
        ));
    }
    let mut received_packets = 0u64;
    // Keep RTSP control-session health separate from media-plane health.
    // OPTIONS/RTCP can succeed indefinitely while the RTP stream is dead.
    let mut last_media_rtp_at = Instant::now();
    let mut timeshift_sequence = 0u64;
    let mut timeshift_queue_drops = 0u64;
    let mut reported_timeshift_error: Option<String> = None;
    let mut last_timeshift_error_check = Instant::now();
    // The selected engine plugin owns the delayed playback reader. This task
    // remains dedicated to SAT>IP reception, metadata and timeshift recording.
    let cursor = TimeshiftCursor::at_oldest(store.clone())
        .map_err(|error| format!("Could not initialise timeshift cursor: {error}"))?;
    if let Ok(mut slot) = timeshift_cursor.lock() {
        *slot = Some(cursor);
    }
    let mut rtp_reorder = RtpReorderBuffer::new(64);
    let mut rtp_arrivals = fritz_tv_core::satip::RtpArrivalMonitor::default();
    let mut window_packets = 0u64;
    let mut window_bytes = 0u64;
    let mut last_rate_update = Instant::now();
    let mut valid_rtp_packets = 0u64;
    let mut valid_ts_packets = 0u64;
    let mut invalid_rtp_packets = 0u64;
    let mut invalid_ts_packets = 0u64;
    let mut empty_rtp_packets = 0u64;
    let mut packet_sizes = BTreeMap::<usize, u64>::new();
    let mut payload_types = BTreeMap::<u8, u64>::new();
    let mut invalid_rtp_reasons = BTreeMap::<String, u64>::new();
    let mut invalid_ts_reasons = BTreeMap::<String, u64>::new();
    let mut packet_samples = Vec::<String>::new();
    let mut packet_diagnostics_logged = false;
    let mut buffer = vec![0u8; 65536];
    let mut rtcp_buffer = vec![0u8; 8192];
    let mut rtcp_packets = 0u64;
    let mut last_rtcp_lock: Option<bool> = None;
    let mut sdt_assembler = fritz_tv_core::EitSectionAssembler::for_pid(0x0011);
    let mut eit_assembler = fritz_tv_core::EitSectionAssembler::default();
    let mut service_names = HashMap::<(u16, u16, u16), String>::new();
    let mut keepalive = tokio::time::interval(Duration::from_secs(25));
    keepalive.tick().await;
    let mut rtp_watchdog = tokio::time::interval(Duration::from_secs(1));
    rtp_watchdog.tick().await;
    let mut requested_stop = false;
    let receive_result = loop {
        match tokio::select! {
            result = lease.session().receive_rtp_timeout(&mut buffer) => result,
            // RTCP status packets can arrive continuously even when RTP has
            // stopped. Keep the RTSP session alive on an independent timer;
            // tying OPTIONS to an RTP receive timeout lets RTCP traffic starve
            // keepalives until the FRITZ!Box's 60-second session expires.
            _ = rtp_watchdog.tick() => {
                let media_idle = last_media_rtp_at.elapsed();
                if media_idle >= Duration::from_secs(8) {
                    if let Ok(mut entries) = satip_log.lock() {
                        entries.push(format!(
                            "SAT>IP media watchdog: no valid MPEG-TS RTP for {:.1}s; restarting the RTSP session.",
                            media_idle.as_secs_f64()
                        ));
                    }
                    break Err(format!(
                        "SAT>IP media stream stopped: no valid MPEG-TS RTP for {:.1} seconds",
                        media_idle.as_secs_f64()
                    ));
                }
                continue;
            }
            _ = keepalive.tick() => {
                match lease.session().keep_alive().await {
                    Ok((request, response)) => {
                        if let Ok(mut entries) = satip_log.lock() {
                            entries.push(format!("RTSP keepalive request:\n{request}"));
                            entries.push(format!("RTSP keepalive response:\n{response}"));
                        }
                    }
                    Err(error) => {
                        if let Ok(mut entries) = satip_log.lock() {
                            entries.push(format!("RTSP keepalive failed: {error}"));
                        }
                        break Err(format!("SAT>IP keepalive failed: {error}"));
                    }
                }
                continue;
            }
            _ = &mut stop => {
                requested_stop = true;
                break Ok(());
            }
            result = lease.session().receive_rtcp(&mut rtcp_buffer) => {                match result {
                    Ok((length, source)) => {
                        if source != expected_rtcp {
                            continue;
                        }
                        rtcp_packets += 1;
                        match SatIpRtcpStatus::parse_compound(&rtcp_buffer[..length]) {
                            Ok(statuses) => {
                                for status in statuses {
                                    if let Ok(mut quality) = signal_quality.lock() {
                                        *quality = Some(if status.locked { status.quality } else { 0 });
                                    }
                                    let lock = if status.locked { "LOCKED" } else { "NO LOCK" };
                                    let quality_scale = 15.0;
                                    let quality_percent = (status.quality as f64 / quality_scale * 100.0).min(100.0);
                                    // RTCP is control traffic. Do not let its frequent
                                    // status reports overwrite the RTP throughput display.
                                    if last_rtcp_lock != Some(status.locked) {
                                        if let Ok(mut slot) = progress.lock() {
                                            *slot = Some(format!(
                                                "SAT>IP tuner {}: {lock} · level {}/255 · quality {} ({quality_percent:.0}%) · {} MHz · {} · {} kSym/s",
                                                status.tuner_id, status.level, status.quality,
                                                status.frequency, status.modulation, status.symbol_rate
                                            ));
                                        }
                                        if let Ok(mut entries) = satip_log.lock() {
                                            entries.push(format!("RTCP SES1 tuner status from {source}:\n{}", status.raw));
                                        }
                                        last_rtcp_lock = Some(status.locked);
                                    }
                                }
                            }
                            Err(error) => {
                                if let Ok(mut slot) = progress.lock() {
                                    *slot = Some(format!("SAT>IP: received {rtcp_packets} RTCP packets; invalid announcement from {source}: {error}"));
                                }
                            }
                        }
                        continue;
                    }
                    Err(error) => break Err(format!("SAT>IP RTCP receive failed: {error}")),
                }
            }
        } {
            Ok((length, source)) => {
                if source != expected_rtp {
                    continue;
                }
                // Sample network arrival before parsing, EPG inspection or
                // timeshift queue work so this metric reflects packet timing.
                received_packets += 1;
                *packet_sizes.entry(length).or_default() += 1;
                if packet_samples.len() < 3 {
                    let sample = buffer[..length.min(16)]
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<Vec<_>>()
                        .join(" ");
                    packet_samples.push(format!("{source} ({length} bytes): {sample}"));
                }
                let packet = match RtpPacket::parse(&buffer[..length]) {
                    Ok(packet) => {
                        valid_rtp_packets += 1;
                        packet
                    }
                    Err(error) => {
                        invalid_rtp_packets += 1;
                        *invalid_rtp_reasons.entry(error.to_string()).or_default() += 1;
                        let packet_info =
                            format!("invalid RTP from {source}: {error} ({} bytes)", length);
                        if (received_packets == 1 || received_packets.is_multiple_of(100))
                            && let Ok(mut slot) = progress.lock()
                        {
                            *slot = Some(format!(
                                "SAT>IP: {received_packets} UDP packets; {valid_rtp_packets} valid RTP; {invalid_rtp_packets} invalid. {packet_info}"
                            ));
                        }
                        log_satip_packet_diagnostics(
                            &satip_log,
                            received_packets,
                            empty_rtp_packets,
                            &packet_sizes,
                            &payload_types,
                            &invalid_rtp_reasons,
                            &invalid_ts_reasons,
                            &packet_samples,
                            &mut packet_diagnostics_logged,
                        );
                        continue;
                    }
                };
                *payload_types.entry(packet.payload_type).or_default() += 1;
                if packet.payload.is_empty() {
                    empty_rtp_packets += 1;
                    log_satip_packet_diagnostics(
                        &satip_log,
                        received_packets,
                        empty_rtp_packets,
                        &packet_sizes,
                        &payload_types,
                        &invalid_rtp_reasons,
                        &invalid_ts_reasons,
                        &packet_samples,
                        &mut packet_diagnostics_logged,
                    );
                    continue;
                }
                let transport_stream = match packet.mpeg_ts() {
                    Ok(data) => {
                        valid_ts_packets += (data.len() / 188) as u64;
                        data
                    }
                    Err(error) => {
                        invalid_ts_packets += 1;
                        *invalid_ts_reasons.entry(error.to_string()).or_default() += 1;
                        let packet_info = format!("RTP parsed, MPEG-TS rejected: {error}");
                        if (received_packets == 1 || received_packets.is_multiple_of(100))
                            && let Ok(mut slot) = progress.lock()
                        {
                            *slot = Some(format!(
                                "SAT>IP: {received_packets} UDP; {valid_rtp_packets} valid RTP; {valid_ts_packets} TS packets; {invalid_ts_packets} invalid TS. {packet_info}"
                            ));
                        }
                        log_satip_packet_diagnostics(
                            &satip_log,
                            received_packets,
                            empty_rtp_packets,
                            &packet_sizes,
                            &payload_types,
                            &invalid_rtp_reasons,
                            &invalid_ts_reasons,
                            &packet_samples,
                            &mut packet_diagnostics_logged,
                        );
                        continue;
                    }
                };
                // Only complete, validated MPEG-TS payloads count as live
                // media. Empty RTP keepalive/header packets must not refresh the
                // media watchdog or overwrite the last real bitrate with ~0 bps.
                if transport_stream.is_empty() || transport_stream.len() % 188 != 0 {
                    continue;
                }
                if packet.payload_type == 33 {
                    let arrived_at = Instant::now();
                    last_media_rtp_at = arrived_at;
                    if let Ok(mut activity) = rtp_activity.lock() {
                        *activity = Some(arrived_at);
                    }
                }
                if let Some(note) = rtp_arrivals.observe(packet.sequence_number, Instant::now())
                    && let Ok(mut entries) = satip_log.lock()
                {
                    entries.push(format!("RTP arrival: {note}"));
                }
                window_packets += 1;
                window_bytes += transport_stream.len() as u64;
                if last_rate_update.elapsed() >= Duration::from_secs(2) {
                    let elapsed = last_rate_update.elapsed().as_secs_f64().max(0.001);
                    let packets_per_second = window_packets as f64 / elapsed;
                    let bits_per_second = (window_bytes as f64 * 8.0) / elapsed;
                    // The bitrate used to translate retained byte offsets into
                    // time must come from real TS payload, never RTP headers or
                    // empty control-like datagrams.
                    timeshift_bitrate_bps.store(bits_per_second.max(1.0) as u64, Ordering::Relaxed);
                    let kilobits_per_second = bits_per_second / 1_000.0;
                    let megabits_per_second = bits_per_second / 1_000_000.0;
                    if let Ok(mut slot) = bitrate.lock() {
                        *slot = Some(if megabits_per_second >= 1.0 {
                            format!("{megabits_per_second:.2} Mbit/s")
                        } else {
                            format!("{kilobits_per_second:.2} kbit/s")
                        });
                    }
                    let average_packet_bytes = window_bytes as f64 / window_packets.max(1) as f64;
                    if let Ok(mut slot) = progress.lock() {
                        *slot = Some(format!(
                            "SAT>IP: {packets_per_second:.1} MPEG-TS RTP/s · {kilobits_per_second:.2} kbit/s ({megabits_per_second:.4} Mbit/s) · avg {average_packet_bytes:.0} TS bytes/packet · {received_packets} UDP · {valid_rtp_packets} valid RTP · {valid_ts_packets} MPEG-TS packets · source {source}"
                        ));
                    }
                    window_packets = 0;
                    window_bytes = 0;
                    last_rate_update = Instant::now();
                }
                // Persist validated MPEG-TS payloads on a dedicated bounded
                // worker. A slow disk or full queue never blocks RTP reception;
                // missing chunks remain local discontinuities and do not erase
                // previously captured rewind history.
                let mut stopped_writer_error = None;
                let mut stale_writer_session = false;
                if let Some(writer) = &timeshift_writer {
                    // Store the MPEG-TS payloads in RTP sequence order rather
                    // than UDP arrival order. A gap drops only missing payloads;
                    // already-retained rewind history remains available.
                    let reordered = rtp_reorder.push(packet.sequence_number, transport_stream);
                    if reordered.discontinuity {
                        timeshift_sequence = timeshift_sequence.wrapping_add(1);
                        if let Ok(mut entries) = satip_log.lock() {
                            entries.push("Timeshift capture detected an RTP sequence gap; retained rewind history is preserved.".into());
                        }
                    }
                    for payload in reordered.payloads {
                        let sequence = timeshift_sequence;
                        timeshift_sequence = timeshift_sequence.wrapping_add(1);
                        match writer.try_append(sequence, &payload) {
                            Ok(true) => {}
                            Ok(false) => {}
                            Err(error) => {
                                if let Ok(mut entries) = satip_log.lock() {
                                    entries.push(format!("Timeshift capture unavailable: {error}"));
                                }
                            }
                        }
                    }
                    if last_timeshift_error_check.elapsed() >= Duration::from_secs(2) {
                        last_timeshift_error_check = Instant::now();
                        let current_drops = writer.dropped_chunks();
                        if current_drops > timeshift_queue_drops {
                            let newly_dropped = current_drops - timeshift_queue_drops;
                            timeshift_queue_drops = current_drops;
                            if let Ok(mut entries) = satip_log.lock() {
                                entries.push(format!(
                                    "Timeshift writer fell behind: {newly_dropped} chunks lost without blocking live reception ({timeshift_queue_drops} total); the rewind range is restarted at the next retained chunk."
                                ));
                            }
                        }
                        let current_error = writer.last_error().ok().flatten();
                        if current_error != reported_timeshift_error {
                            if let Some(error) = &current_error {
                                if let Ok(mut entries) = satip_log.lock() {
                                    entries.push(format!("Timeshift writer error: {error}"));
                                }
                                if let Ok(mut slot) = progress.lock() {
                                    *slot = Some(format!("Timeshift storage error: {error}"));
                                }
                            }
                            reported_timeshift_error = current_error;
                        }
                    }
                    // This is a lock-free atomic check on every valid TS packet;
                    // a failed optional writer is switched to RAM immediately
                    // instead of waiting for the two-second diagnostics interval.
                    if writer.capture_stopped() {
                        if writer.storage_failed() {
                            stopped_writer_error =
                                Some(
                                    writer.last_error().ok().flatten().unwrap_or_else(|| {
                                        "writer stopped after an I/O error".into()
                                    }),
                                );
                        } else {
                            // A stale generation is expected when a channel
                            // session is being replaced; it must not trigger a
                            // fallback that would disrupt the new writer.
                            stale_writer_session = true;
                        }
                    }
                }
                if stale_writer_session {
                    return Ok(());
                }
                if let Some(reason) = stopped_writer_error {
                    if timeshift_extended_runtime_active.load(Ordering::Acquire) {
                        match store.reconfigure_detached(
                            "/dev/shm/cosmic-fritz-tv-timeshift-mandatory",
                            188 * 70_000,
                            2,
                        ) {
                            Ok(()) => {
                                match TimeshiftWriter::spawn_preserving_history(store.clone(), 8192)
                                {
                                    Ok(fallback_writer) => {
                                        timeshift_writer = Some(fallback_writer);
                                        timeshift_extended_runtime_active
                                            .store(false, Ordering::Release);
                                        let message = format!(
                                            "Extended timeshift storage failed ({reason}); continuing with the mandatory 3-second RAM buffer. Extended rewind will be retried on the next channel tune."
                                        );
                                        if let Ok(mut entries) = satip_log.lock() {
                                            entries.push(message.clone());
                                        }
                                        if let Ok(mut slot) = progress.lock() {
                                            *slot = Some(message);
                                        }
                                        reported_timeshift_error = None;
                                    }
                                    Err(error) => {
                                        return Err(format!(
                                            "Extended timeshift failed ({reason}) and mandatory RAM writer could not start: {error}"
                                        ));
                                    }
                                }
                            }
                            Err(error) => {
                                return Err(format!(
                                    "Extended timeshift failed ({reason}) and mandatory RAM store could not be configured: {error}"
                                ));
                            }
                        }
                    } else {
                        return Err(format!(
                            "Mandatory 3-second timeshift writer stopped: {reason}"
                        ));
                    }
                }
                for ts_packet in transport_stream.as_chunks::<188>().0.iter() {
                    // DVB SDT and EIT are carried on dedicated PIDs. Avoid
                    // invoking either section assembler for every video/audio
                    // packet in a high-bitrate HD multiplex.
                    let pid = (((ts_packet[1] & 0x1f) as u16) << 8) | ts_packet[2] as u16;
                    if pid == 0x0011 {
                        if let Ok(sections) = sdt_assembler.push_ts_packet(ts_packet) {
                            for section in sections {
                                if let Ok(services) =
                                    fritz_tv_core::DvbService::parse_sdt_section(&section)
                                {
                                    for service in services {
                                        service_names.insert(
                                            (
                                                service.original_network_id,
                                                service.transport_stream_id,
                                                service.service_id,
                                            ),
                                            service.name,
                                        );
                                    }
                                }
                            }
                        }
                    } else if pid == 0x0012
                        && let Ok(sections) = eit_assembler.push_ts_packet(ts_packet)
                    {
                        for section in sections {
                            if let Ok(events) = fritz_tv_core::EitEvent::parse_section(&section) {
                                for event in events {
                                    let mut programme = event.programme;
                                    if let Some(service_name) = service_names.get(&(
                                        event.original_network_id,
                                        event.transport_stream_id,
                                        event.service_id,
                                    )) && let Some(channel_name) =
                                        channel_names.get(&normalize_epg_channel_name(service_name))
                                    {
                                        programme.channel_id = channel_name.clone();
                                    }
                                    enqueue_eit(&eit_queue, programme);
                                }
                            }
                        }
                    }
                }
                log_satip_packet_diagnostics(
                    &satip_log,
                    received_packets,
                    empty_rtp_packets,
                    &packet_sizes,
                    &payload_types,
                    &invalid_rtp_reasons,
                    &invalid_ts_reasons,
                    &packet_samples,
                    &mut packet_diagnostics_logged,
                );
            }
            Err(SatIpError::Timeout) => {
                if received_packets == 0
                    && let Ok(mut slot) = progress.lock()
                {
                    *slot = Some(
                        "SAT>IP RTSP session is active, but no RTP packets have arrived yet."
                            .into(),
                    );
                }
                // The independent 25-second keepalive timer above handles
                // RTSP session maintenance. RTP receive timeouts are only
                // useful for reporting an idle transport stream.
            }
            Err(error) => break Err(format!("SAT>IP receive failed: {error}")),
        }
    };
    let teardown = lease.teardown().await;
    if generation_counter.load(Ordering::Acquire) == watch_generation {
        watch_ready.store(false, Ordering::Release);
    }
    receive_result?;
    // A teardown rejection during an intentional channel change must not
    // overwrite the status of the newly selected channel.
    if requested_stop {
        return Ok(());
    }
    teardown.map_err(|error| format!("SAT>IP teardown failed: {error}"))
}

/// Extract the server-side RTP/RTCP ports from the SETUP Transport response.
fn negotiated_server_ports(transport: &str) -> Option<(u16, u16)> {
    let ports = transport
        .split(';')
        .map(str::trim)
        .find_map(|parameter| parameter.strip_prefix("server_port="))?;
    let (rtp, rtcp) = ports.split_once('-')?;
    let rtp = rtp.parse::<u16>().ok()?;
    let rtcp = rtcp.parse::<u16>().ok()?;
    if rtp == 0 || rtcp == 0 || rtp == rtcp {
        return None;
    }
    Some((rtp, rtcp))
}

// These counters are collected independently in the receive loop; keep the
// diagnostic snapshot parameters explicit and outside the packet hot path.
#[allow(clippy::too_many_arguments)]
fn log_satip_packet_diagnostics(
    satip_log: &Arc<Mutex<Vec<String>>>,
    received_packets: u64,
    empty_rtp_packets: u64,
    packet_sizes: &BTreeMap<usize, u64>,
    payload_types: &BTreeMap<u8, u64>,
    invalid_rtp: &BTreeMap<String, u64>,
    invalid_ts: &BTreeMap<String, u64>,
    samples: &[String],
    logged: &mut bool,
) {
    if *logged || received_packets < 100 {
        return;
    }
    if let Ok(mut entries) = satip_log.lock() {
        entries.push(format!(
            "SAT>IP first 100-packet diagnostics:\nEmpty RTP packets: {empty_rtp_packets}\nDatagram sizes: {packet_sizes:?}\nRTP payload types: {payload_types:?}\nInvalid RTP reasons: {invalid_rtp:?}\nRejected MPEG-TS reasons: {invalid_ts:?}\nPacket header samples:\n{}",
            samples.join("\n")
        ));
    }
    *logged = true;
}

#[cfg(test)]
mod channel_variant_tests {
    use super::{channel_variant_suffix, variant_identity};

    #[test]
    fn identifies_hd_and_sd_suffixes_without_changing_channel_identity() {
        assert_eq!(
            variant_identity("BBC One HD"),
            Some(("bbc one".into(), true))
        );
        assert_eq!(
            variant_identity("BBC One SD"),
            Some(("bbc one".into(), false))
        );
        assert_eq!(channel_variant_suffix("NPO 1-HD"), Some(("NPO 1", true)));
    }

    #[test]
    fn groups_explicit_hd_sd_and_unlabelled_counterparts_once() {
        use super::{ChannelData, group_channel_variants};
        let channels: Vec<ChannelData> = vec![
            (
                "BBC One HD".into(),
                "TV".into(),
                "rtsp://example/hd".into(),
                Some("hd.png".into()),
                None,
                None,
                None,
                None,
            ),
            (
                "BBC One SD".into(),
                "TV".into(),
                "rtsp://example/sd".into(),
                Some("sd.png".into()),
                None,
                None,
                None,
                None,
            ),
            (
                "NPO 1".into(),
                "TV".into(),
                "rtsp://example/npo-sd".into(),
                None,
                None,
                None,
                None,
                None,
            ),
            (
                "NPO 1 HD".into(),
                "TV".into(),
                "rtsp://example/npo-hd".into(),
                None,
                None,
                None,
                None,
                None,
            ),
            (
                "CNN International".into(),
                "TV".into(),
                "https://example/cnn".into(),
                None,
                None,
                None,
                None,
                None,
            ),
        ];
        let grouped = group_channel_variants(channels);
        assert_eq!(grouped.len(), 3);
        assert_eq!(grouped[0].0, "BBC One");
        assert_eq!(grouped[0].2, "rtsp://example/hd");
        assert_eq!(grouped[0].5.as_deref(), Some("rtsp://example/hd"));
        assert_eq!(grouped[0].6.as_deref(), Some("rtsp://example/sd"));
        assert_eq!(grouped[1].0, "NPO 1");
        assert_eq!(grouped[1].5.as_deref(), Some("rtsp://example/npo-hd"));
        assert_eq!(grouped[1].6.as_deref(), Some("rtsp://example/npo-sd"));
    }

    #[test]
    fn groups_identically_named_fritzbox_hd_and_sd_entries_using_source_hint() {
        use super::{ChannelData, group_channel_variants};
        let channels: Vec<ChannelData> = vec![
            (
                "Das Erste".into(),
                "TV".into(),
                "rtsp://example/hd".into(),
                None,
                None,
                None,
                None,
                Some(true),
            ),
            (
                "Das Erste".into(),
                "TV".into(),
                "rtsp://example/sd".into(),
                None,
                None,
                None,
                None,
                Some(false),
            ),
        ];
        let grouped = group_channel_variants(channels);
        assert_eq!(grouped.len(), 1);
        assert_eq!(grouped[0].0, "Das Erste");
        assert_eq!(grouped[0].5.as_deref(), Some("rtsp://example/hd"));
        assert_eq!(grouped[0].6.as_deref(), Some("rtsp://example/sd"));
    }

    #[test]
    fn does_not_classify_channels_without_explicit_quality_suffix() {
        assert_eq!(variant_identity("BBC One"), None);
    }
}

#[cfg(test)]
mod epg_matching_tests {
    use super::{ChannelEntry, Programme, programme_matches_channel};

    #[test]
    fn matches_disney_tv_epg_after_channel_rename() {
        let channel = ChannelEntry {
            name: "Disney Channel".into(),
            detail: "TV".into(),
            url: "rtsp://example/disney".into(),
            logo: None,
            tvg_id: None,
            hd_url: None,
            sd_url: None,
        };
        let programme = Programme {
            id: "disney-1".into(),
            channel_id: "Disney TV".into(),
            title: "Programme".into(),
            subtitle: None,
            description: None,
            category: None,
            start: 1,
            end: 2,
        };
        assert!(programme_matches_channel(&programme, &channel));
    }

    #[test]
    fn matches_disney_channel_name_when_playlist_uses_new_brand() {
        let channel = ChannelEntry {
            name: "Disney TV".into(),
            detail: "TV".into(),
            url: "rtsp://example/disney".into(),
            logo: None,
            tvg_id: None,
            hd_url: None,
            sd_url: None,
        };
        let programme = Programme {
            id: "disney-2".into(),
            channel_id: "Disney Channel".into(),
            title: "Programme".into(),
            subtitle: None,
            description: None,
            category: None,
            start: 1,
            end: 2,
        };
        assert!(programme_matches_channel(&programme, &channel));
    }

    #[test]
    fn matches_epg_entries_after_hd_sd_suffix_normalization() {
        let channel = ChannelEntry {
            name: "NPO 1".into(),
            detail: "TV".into(),
            url: "rtsp://example/hd".into(),
            logo: None,
            tvg_id: None,
            hd_url: Some("rtsp://example/hd".into()),
            sd_url: Some("rtsp://example/sd".into()),
        };
        let programme = Programme {
            id: "1".into(),
            channel_id: "NPO 1 HD".into(),
            title: "News".into(),
            subtitle: None,
            description: None,
            category: None,
            start: 1,
            end: 2,
        };
        assert!(programme_matches_channel(&programme, &channel));
    }
}

#[cfg(test)]
mod satip_transport_tests {
    use super::negotiated_server_ports;

    #[test]
    fn reads_negotiated_server_port_pair() {
        assert_eq!(
            negotiated_server_ports(
                "RTP/AVP;unicast;client_port=15000-15001;server_port=5002-5003;source=192.168.42.1"
            ),
            Some((5002, 5003))
        );
    }

    #[test]
    fn rejects_missing_or_invalid_server_ports() {
        assert_eq!(
            negotiated_server_ports("RTP/AVP;unicast;client_port=15000-15001"),
            None
        );
        assert_eq!(negotiated_server_ports("RTP/AVP;server_port=0-5003"), None);
        assert_eq!(negotiated_server_ports("RTP/AVP;server_port=5002-x"), None);
    }
}

#[cfg(test)]
mod xmltv_import_tests {
    use super::decode_xmltv_bytes;
    use std::io::Write;

    #[test]
    fn accepts_plain_xmltv() {
        let xml = br#"<tv><programme channel="news" start="20261228180000 +0000" stop="20261228190000 +0000"><title>News</title></programme></tv>"#;
        assert!(decode_xmltv_bytes(xml).unwrap().contains("<tv>"));
    }

    #[test]
    fn decompresses_gzip_xmltv() {
        let xml = b"<tv><programme><title>News</title></programme></tv>";
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(xml).unwrap();
        let compressed = encoder.finish().unwrap();
        assert_eq!(decode_xmltv_bytes(&compressed).unwrap().as_bytes(), xml);
    }

    #[test]
    fn rejects_non_utf8_xmltv() {
        assert!(decode_xmltv_bytes(&[0xff, 0xfe, 0xfd]).is_err());
    }
}

#[cfg(test)]
mod playback_status_regression_tests {
    use super::*;

    #[test]
    fn playback_status_displays_rebuffer_count_instead_of_jitter() {
        let stats = PlaybackStats {
            jitter_avg_ns: 125_000,
            ..PlaybackStats::default()
        };
        let status = format_playback_frame_stats(&stats, 3);
        assert!(status.contains("rebuffers 3"));
        assert!(!status.contains("jitter"));
    }

    #[test]
    fn playback_log_filter_finds_playback_diagnostics() {
        assert!(is_playback_related_log(
            "Recovery: video stalled (video 8.0s, RTP 0.2s, limit 8s)."
        ));
        assert!(!is_playback_related_log("EPG import completed."));
    }
}

#[cfg(test)]
mod remaining_time_label_tests {
    use super::remaining_time_label_visible;

    #[test]
    fn hides_remaining_time_before_the_progress_fill_reaches_the_label() {
        assert!(remaining_time_label_visible(0.0));
        assert!(remaining_time_label_visible(0.87));
        assert!(!remaining_time_label_visible(0.88));
        assert!(!remaining_time_label_visible(0.99));
        assert!(!remaining_time_label_visible(1.0));
    }

    #[test]
    fn hides_remaining_time_for_invalid_progress_values() {
        assert!(!remaining_time_label_visible(f32::NAN));
        assert!(!remaining_time_label_visible(f32::INFINITY));
    }
}

#[cfg(test)]
mod series_recording_regression_tests {
    use super::*;

    #[test]
    fn series_title_matching_accepts_episode_suffixes_case_insensitively() {
        assert!(recording_title_matches(
            "The News",
            "THE NEWS: Evening Edition"
        ));
        assert!(recording_title_matches("Doctor Who", "Doctor Who (2026)"));
    }

    #[test]
    fn series_title_matching_respects_token_boundaries() {
        assert!(!recording_title_matches("Show", "Showtime"));
        assert!(!recording_title_matches("News", "World News"));
        assert!(!recording_title_matches("", "News"));
    }

    #[test]
    fn weekday_labels_round_trip_and_reject_invalid_values() {
        for day in 0..=6 {
            assert_eq!(weekday_from_label(weekday_name(day)), Some(day));
        }
        assert_eq!(weekday_from_label("Every day"), None);
        assert_eq!(weekday_name(7), "Every day");
    }

    #[test]
    fn log_copy_selects_exact_last_line_count_in_original_order() {
        let entries = vec!["a".into(), "b".into(), "c".into(), "d".into()];
        assert_eq!(log_entries_last_lines(&entries, 2), "c\nd");
        assert_eq!(log_entries_last_lines(&entries, 10), "a\nb\nc\nd");
        assert_eq!(log_entries_last_lines(&entries, 0), "");
    }

    #[test]
    fn log_copy_by_time_includes_only_entries_at_or_after_cutoff() {
        let entries = vec![
            "2026-12-31 10:00:00  old".into(),
            "2026-12-31 10:05:00  boundary".into(),
            "2026-12-31 10:06:00  recent".into(),
            "malformed entry".into(),
        ];
        assert_eq!(
            log_entries_since(&entries, "2026-12-31 10:05:00"),
            "2026-12-31 10:05:00  boundary\n2026-12-31 10:06:00  recent"
        );
    }
}

#[cfg(test)]
mod live_video_top_alignment_regression_tests {
    // This is an intentional source-contract test: the regression has repeatedly
    // returned through layout and shader edits. Keep the actual TV preview,
    // shader uniform, and fragment UV mapping tied to the same top-aligned mode.
    const APP_SOURCE: &str = include_str!("app.rs");

    #[test]
    fn live_preview_and_teletext_base_request_top_aligned_video() {
        let channel_page = APP_SOURCE
            .split("fn channel_page")
            .nth(1)
            .expect("TV channel page implementation must exist")
            .split("\n    fn ")
            .next()
            .expect("TV channel page body must be delimited");

        assert!(
            channel_page.contains("video_shader_view(frame, true, self.video_adjustments())"),
            "live TV and its teletext base layer must request top-aligned video"
        );
        assert!(
            channel_page.contains(".align_y(Alignment::Start)"),
            "the live preview container must start immediately below the page tabs"
        );
    }

    #[test]
    fn top_alignment_reaches_shader_and_anchors_picture_at_top() {
        assert!(
            APP_SOURCE.contains("if self.top_aligned { 1.0_f32 } else { 0.0_f32 }"),
            "VideoProgram must pass the top-aligned flag to the shader uniform"
        );
        assert!(
            APP_SOURCE.contains(
                "if (video_uniforms.top_aligned > 0.5) {\n            uv.y = uv.y / content_height;"
            ),
            "the shader must anchor the image to the top instead of vertically centring it"
        );
    }
}

#[cfg(test)]
mod timeshift_ram_capacity_regression_tests {
    use super::{parse_timeshift_capacity_gib, timeshift_segments_for_capacity};

    #[test]
    fn ram_timeshift_allows_up_to_eight_gib() {
        assert_eq!(parse_timeshift_capacity_gib("8", true), Ok(8));
        assert!(parse_timeshift_capacity_gib("9", true).is_err());
        assert!(parse_timeshift_capacity_gib("0", true).is_err());
    }

    #[test]
    fn disk_timeshift_starts_at_eight_gib_and_accepts_larger_capacities() {
        assert_eq!(parse_timeshift_capacity_gib("8", false), Ok(8));
        assert_eq!(parse_timeshift_capacity_gib("64", false), Ok(64));
        assert!(parse_timeshift_capacity_gib("7", false).is_err());
    }

    #[test]
    fn ram_and_disk_segment_counts_match_the_configured_gibibytes() {
        const SEGMENT_BYTES: u128 = 188 * 1_427_848;
        const GIB: u128 = 1024 * 1024 * 1024;

        assert_eq!(timeshift_segments_for_capacity(1).unwrap(), 4);
        assert_eq!(timeshift_segments_for_capacity(8).unwrap(), 32);

        for capacity_gib in 1..=8 {
            let allocated =
                (timeshift_segments_for_capacity(capacity_gib).unwrap() as u128) * SEGMENT_BYTES;
            let requested = u128::from(capacity_gib) * GIB;
            assert!(allocated <= requested);
            assert!(requested - allocated < SEGMENT_BYTES);
        }
    }
}

#[cfg(test)]
mod spacebar_overlay_exclusions_regression_tests {
    const APP_SOURCE: &str = include_str!("app.rs");

    #[test]
    fn space_toggle_does_not_change_volume_or_teletext_state() {
        let toggle = APP_SOURCE
            .split("Message::ToggleOverlays => {")
            .nth(1)
            .expect("Space overlay handler must exist")
            .split("\n            Message::")
            .next()
            .expect("Space overlay handler must be delimited");
        assert!(!toggle.contains("volume_indicator_until"));
        assert!(!toggle.contains("teletext_visible"));
    }

    #[test]
    fn volume_buffering_and_teletext_remain_independent_of_overlay_visibility() {
        assert!(APP_SOURCE.contains("if self.teletext_visible {"));
        assert!(APP_SOURCE.contains("if self.playback_active\n                && self.selected_channel_page == Some(Page::Tv)"));
        assert!(APP_SOURCE.contains("if self\n                .volume_indicator_until"));
    }
}

#[cfg(test)]
mod teletext_workspace_controls_regression_tests {
    const APP_SOURCE: &str = include_str!("app.rs");

    #[test]
    fn teletext_workspace_exposes_subpage_selection_and_apply() {
        let controls = APP_SOURCE
            .split("fn teletext_navigation_controls")
            .nth(1)
            .expect("Teletext navigation controls must exist")
            .split("\n    fn ")
            .next()
            .expect("Teletext navigation controls must be delimited");

        assert!(controls.contains("text_input(\"Subpage\", &self.teletext_subpage)"));
        assert!(controls.contains("Message::TeletextSubpageChanged"));
        assert!(controls.contains("Message::ApplyTeletextSubpage"));
        assert!(controls.contains("Message::TeletextZoomChanged"));
        assert!(controls.contains("Message::ToggleTeletextTransparency"));
    }
}

#[cfg(test)]
mod recording_margin_tests {
    use super::{RECORDING_POST_ROLL_SECONDS, RECORDING_PRE_ROLL_SECONDS};

    #[test]
    fn scheduled_recording_margins_are_five_minutes_before_and_ten_after() {
        assert_eq!(RECORDING_PRE_ROLL_SECONDS, 300);
        assert_eq!(RECORDING_POST_ROLL_SECONDS, 600);
    }
}

#[cfg(test)]
mod video_adjustment_tests {
    use super::{
        VideoAdjustments, clamp_video_brightness, clamp_video_contrast, clamp_video_gamma,
        clamp_video_zoom, video_aspect_mode, video_uniform_bytes,
    };

    #[test]
    fn picture_adjustments_are_clamped_to_supported_ranges() {
        assert_eq!(clamp_video_brightness(-1.0), -0.5);
        assert_eq!(clamp_video_brightness(1.0), 0.5);
        assert_eq!(clamp_video_contrast(0.0), 0.5);
        assert_eq!(clamp_video_contrast(2.0), 1.5);
        assert_eq!(clamp_video_gamma(0.0), 0.5);
        assert_eq!(clamp_video_gamma(3.0), 2.0);
        assert_eq!(clamp_video_zoom(0.0), 1.0);
        assert_eq!(clamp_video_zoom(3.0), 2.0);
    }

    #[test]
    fn aspect_modes_map_to_shader_contract() {
        assert_eq!(video_aspect_mode("Auto"), 0);
        assert_eq!(video_aspect_mode("4:3"), 1);
        assert_eq!(video_aspect_mode("16:9"), 2);
        assert_eq!(video_aspect_mode("Stretch"), 3);
        assert_eq!(video_aspect_mode("invalid"), 0);
    }

    #[test]
    fn shader_uniform_matches_twelve_float_wgsl_layout() {
        let adjustments = VideoAdjustments {
            brightness: 0.1,
            contrast: 1.2,
            gamma: 0.9,
            zoom: 1.5,
            aspect_mode: 2,
            crop: [0.0, 0.125, 1.0, 0.875],
        };
        let bytes = video_uniform_bytes(1.25, 1.777, true, adjustments);
        assert_eq!(bytes.len(), 48);
        let values: Vec<f32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| f32::from_ne_bytes(*chunk))
            .collect();
        assert_eq!(
            values,
            vec![
                1.25, 1.777, 1.0, 1.5, 0.1, 1.2, 0.9, 0.0, 0.0, 0.125, 1.0, 0.875
            ]
        );
    }
}

#[cfg(test)]
mod shared_tab_video_regression_tests {
    const APP_SOURCE: &str = include_str!("app.rs");

    #[test]
    fn live_video_is_the_background_of_the_entire_non_tv_tab_workspace() {
        let view = APP_SOURCE
            .split("fn view(&self)")
            .nth(1)
            .expect("application view must exist")
            .split("\n    fn ")
            .next()
            .expect("application view body must be delimited");
        let non_tv = view
            .split("let content: Element<'_, Message> = if self.page == Page::Tv")
            .nth(1)
            .expect("non-TV workspace branch must exist");

        assert!(
            non_tv.contains(".push(video_background)\n                .push(right_content)"),
            "the video surface must sit behind the toolbar and active tab content"
        );
        assert!(
            non_tv.contains("let right_content = widget::column::with_capacity(2)\n                .push(toolbar)"),
            "the tab bar must remain inside the shared video workspace"
        );
        assert!(
            non_tv.contains("background(glass_background(0.32))"),
            "tab content must remain translucent so the live picture is visible"
        );
    }

    #[test]
    fn switching_tabs_does_not_stop_or_reset_live_playback() {
        let select_page = APP_SOURCE
            .split("Message::SelectPage(page) => {")
            .nth(1)
            .expect("tab selection handler must exist")
            .split("\n            Message::")
            .next()
            .expect("tab selection handler must be delimited");

        assert!(select_page.contains("self.page = page;"));
        assert!(!select_page.contains("self.playback_active = false"));
        assert!(!select_page.contains("self.video_frame = None"));
        assert!(!select_page.contains("self.selected_channel = None"));
        assert!(!select_page.contains("stop_recording_playback"));
        assert!(!select_page.contains("Message::StopPlayback"));
    }
}

#[cfg(test)]
mod optional_timeshift_retention_regression_tests {
    /// Source snippets are compared without whitespace, so rustfmt line breaks
    /// do not change what the check looks for.
    fn squashed(text: &str) -> String {
        text.split_whitespace().collect()
    }

    trait SquashedContains {
        fn squashed_contains(&self, needle: &str) -> bool;
    }

    impl SquashedContains for str {
        fn squashed_contains(&self, needle: &str) -> bool {
            squashed(self).contains(&squashed(needle))
        }
    }
    const APP_SOURCE: &str = include_str!("app.rs");

    #[test]
    fn mandatory_playback_store_is_available_when_extended_retention_is_disabled() {
        let init = APP_SOURCE
            .split("let timeshift_store = if timeshift_extended_enabled")
            .nth(1)
            .expect("timeshift startup must select its store");
        assert!(init.squashed_contains("open_mandatory_fallback_timeshift_store().ok()"));

        let tune = APP_SOURCE
            .split("let timeshift_configuration =")
            .nth(1)
            .expect("channel tune must respect the extended-retention setting")
            .split("let mut timeshift_store = self.timeshift_store.clone();")
            .next()
            .expect("timeshift configuration block must be delimited");
        assert!(tune.squashed_contains("else if self.timeshift_extended_active"));
        assert!(tune.squashed_contains(
            "configure_mandatory_fallback_timeshift_store(&mut self.timeshift_store"
        ));
        assert!(tune.squashed_contains("Ok(())"));
    }

    #[test]
    fn both_engines_start_from_retained_history_and_enforce_the_delayed_live_edge() {
        let start = APP_SOURCE
            .split("let start_result = if self.playback_engine == \"VLC\"")
            .nth(1)
            .expect("SAT>IP playback must select a timeshift cursor for each engine")
            .split("match start_result")
            .next()
            .expect("engine startup selection must be delimited");
        assert!(start.squashed_contains("TimeshiftCursor::at_oldest(store.clone())"));
        assert!(start.squashed_contains("player.play_timeshift_vlc"));
        assert!(start.squashed_contains("player.play_timeshift_gstreamer"));
    }

    #[test]
    fn staged_extended_timeshift_setting_applies_only_after_apply_and_channel_tune() {
        let apply = APP_SOURCE
            .split("Message::ApplyTimeshiftSettings => {")
            .nth(1)
            .expect("timeshift apply handler must exist")
            .split("\n            Message::")
            .next()
            .expect("timeshift apply handler must be delimited");
        assert!(apply.squashed_contains(
            "self.timeshift_extended_pending = Some(self.timeshift_extended_enabled)"
        ));

        let tune = APP_SOURCE
            .split("if !reconnecting\n                                    && let Some(enabled) = self.timeshift_extended_pending.take()")
            .nth(1)
            .expect("pending timeshift settings must be applied on a new channel tune");
        assert!(tune.squashed_contains("self.timeshift_extended_active = enabled;"));
    }

    #[test]
    fn reconnect_preserves_the_active_timeshift_store_until_a_real_channel_tune() {
        let tune = APP_SOURCE
            .split("let timeshift_configuration =")
            .nth(1)
            .expect("reconnect path must preserve the active timeshift store")
            .split("if let Err(error) = timeshift_configuration")
            .next()
            .expect("timeshift configuration block must be delimited");
        assert!(tune.squashed_contains("&& self.timeshift_store.is_some()"));
        assert!(tune.squashed_contains("even if the user has staged new settings"));
    }

    #[test]
    fn runtime_extended_storage_failure_switches_to_mandatory_ram_writer() {
        assert!(APP_SOURCE.squashed_contains("writer.storage_failed()"));
        assert!(APP_SOURCE.squashed_contains("stale_writer_session = true"));
        assert!(APP_SOURCE.squashed_contains("if stale_writer_session {"));
        assert!(
            APP_SOURCE
                .squashed_contains("timeshift_extended_runtime_active.load(Ordering::Acquire)")
        );
        assert!(APP_SOURCE.squashed_contains("store.reconfigure_detached("));
        assert!(
            APP_SOURCE.squashed_contains(
                "TimeshiftWriter::spawn_preserving_history(store.clone(), 8192)"
            )
        );
        assert!(APP_SOURCE.squashed_contains(
            "timeshift_extended_runtime_active.store(false, Ordering::Release)"
        ));
        assert!(APP_SOURCE.squashed_contains("Mandatory 3-second timeshift writer stopped"));
    }

    #[test]
    fn extended_writer_failure_retries_mandatory_ram_writer() {
        let fallback = APP_SOURCE
            .split("if timeshift_writer.is_none() && self.timeshift_extended_active")
            .nth(1)
            .expect("extended writer failure must trigger mandatory fallback")
            .split("// DVB-C always uses the delayed MPEG-TS timeshift path.")
            .next()
            .expect("writer fallback block must be delimited");
        assert!(fallback.squashed_contains(
            "configure_mandatory_fallback_timeshift_store(&mut self.timeshift_store"
        ));
        assert!(fallback.squashed_contains("TimeshiftWriter::spawn(store.clone(), 8192)"));
        assert!(fallback.squashed_contains("self.timeshift_extended_active = false"));
        assert!(fallback.squashed_contains("self.timeshift_extended_pending = Some(true)"));
    }

    #[test]
    fn mandatory_only_mode_still_allows_resuming_an_existing_pause() {
        let playback_ui = APP_SOURCE
            .split("#[cfg(test)]")
            .next()
            .expect("playback UI source must be available");
        assert_eq!(
            squashed(playback_ui).matches("self.recording_playback_active||self.playback_paused||self.timeshift_extended_is_active()").count(),
            2,
            "both playback bars must allow resuming after extended storage fallback",
        );
        let pause = APP_SOURCE
            .split("Message::TogglePlaybackPause => {")
            .nth(1)
            .expect("playback pause handler must exist")
            .split("\n            Message::")
            .next()
            .expect("playback pause handler must be delimited");
        assert!(pause.squashed_contains("&& !self.playback_paused"));
    }

    #[test]
    fn extended_retention_is_explicitly_optional_in_settings() {
        assert!(APP_SOURCE.squashed_contains("Enable extended pause and rewind timeshift"));
        assert!(
            APP_SOURCE.squashed_contains("Mandatory 3-second delayed playback is always active")
        );
        assert!(APP_SOURCE.squashed_contains("Extended pause/rewind retention is off"));
    }

    #[test]
    fn pause_and_rewind_controls_are_hidden_when_only_mandatory_delay_is_enabled() {
        let controls = APP_SOURCE
            .split("fn timeshift_controls_available")
            .nth(1)
            .expect("timeshift control availability helper must exist")
            .split("\n    fn ")
            .next()
            .expect("timeshift control helper must be delimited");
        assert!(controls.squashed_contains("!self.timeshift_extended_is_active()"));

        let active = APP_SOURCE
            .split("fn timeshift_is_active")
            .nth(1)
            .expect("timeshift activity helper must exist")
            .split("\n    fn ")
            .next()
            .expect("timeshift activity helper must be delimited");
        assert!(
            active.squashed_contains("!self.playback_active || self.recording_playback_active")
        );
        assert!(!active.squashed_contains("timeshift_extended_is_active"));
        for method in [
            "seek_timeshift(",
            "seek_timeshift_start(",
            "seek_timeshift_live(",
        ] {
            let needle = format!("fn {method}");
            let handler = APP_SOURCE
                .split(needle.as_str())
                .nth(1)
                .expect("timeshift seek handler must exist")
                .split("\n    fn ")
                .next()
                .expect("timeshift seek handler must be delimited");
            assert!(handler.squashed_contains("if !self.timeshift_extended_is_active()"));
        }
        assert!(
            APP_SOURCE.squashed_contains("Pause and rewind require extended timeshift retention")
        );
    }

    #[test]
    fn mandatory_fallback_reconfigures_the_existing_store_handle() {
        let helper = APP_SOURCE
            .split("fn configure_mandatory_fallback_timeshift_store")
            .nth(1)
            .expect("mandatory fallback reconfiguration helper must exist")
            .split("\nfn open_timeshift_store")
            .next()
            .expect("mandatory fallback helper must be delimited");
        assert!(
            helper.squashed_contains("existing.reconfigure_detached(DIRECTORY, SEGMENT_BYTES, 2)")
        );
        assert!(!helper.squashed_contains("TimeshiftStore::open(DIRECTORY"));
    }

    #[test]
    fn mandatory_fallback_retains_at_least_three_seconds_at_seventy_mbit() {
        let capacity_bytes = 188_u64 * 70_000 * 2;
        assert!(capacity_bytes * 8 >= 70_000_000 * 3);
    }

    #[test]
    fn mandatory_fallback_is_bounded_and_independent_of_disk_capacity() {
        let fallback = APP_SOURCE
            .split("fn open_mandatory_fallback_timeshift_store")
            .nth(1)
            .expect("mandatory fallback store must exist")
            .split("\nfn open_timeshift_store")
            .next()
            .expect("fallback store function must be delimited");
        assert!(fallback.squashed_contains("188 * 70_000"));
        assert!(fallback.squashed_contains("\n        2,"));
        assert!(!fallback.squashed_contains("validate_timeshift_disk_capacity"));
    }
}

#[cfg(test)]
mod startup_video_grace_tests {
    use super::{StreamRecoveryCause, startup_video_grace_active};
    use std::time::Duration;

    #[test]
    fn grace_covers_only_video_stalls_before_the_first_frame() {
        assert!(startup_video_grace_active(
            StreamRecoveryCause::VideoStopped,
            true,
            Some(Duration::from_secs(8)),
        ));
        assert!(!startup_video_grace_active(
            StreamRecoveryCause::VideoStopped,
            true,
            Some(Duration::from_secs(31)),
        ));
        assert!(!startup_video_grace_active(
            StreamRecoveryCause::VideoStopped,
            false,
            Some(Duration::from_secs(8)),
        ));
        assert!(!startup_video_grace_active(
            StreamRecoveryCause::RtpStopped,
            true,
            Some(Duration::from_secs(8)),
        ));
    }
}

#[cfg(test)]
mod first_tune_timing_tests {
    use super::{FirstTuneTiming, advance_first_tune_timing};
    use std::time::{Duration, Instant};

    fn fresh(started: Instant) -> FirstTuneTiming {
        FirstTuneTiming {
            started,
            ready_at: None,
            live_at_ready: None,
            rtp: None,
            timeshift: None,
            frame: None,
        }
    }

    #[test]
    fn milestones_count_only_after_this_tune_is_ready() {
        let start = Instant::now();
        let at = |secs: f64| start + Duration::from_secs_f64(secs);
        let (timing, lines, done) =
            advance_first_tune_timing(fresh(start), at(0.5), false, None, 0, false);
        assert!(lines.is_empty() && !done);

        let (timing, lines, done) =
            advance_first_tune_timing(timing, at(1.0), true, None, 100, false);
        assert!(lines.is_empty() && !done);

        let (timing, lines, done) =
            advance_first_tune_timing(timing, at(1.4), true, Some(at(1.3)), 200, false);
        assert!(lines[0].contains("first RTP packet after 1300 ms"));
        assert!(lines[1].contains("first timeshift write observed after 1400 ms"));
        assert!(!done);

        let (timing, lines, done) =
            advance_first_tune_timing(timing, at(2.0), true, Some(at(1.9)), 200, true);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("first video frame observed after 2000 ms"))
        );
        assert!(done);
        assert_eq!(timing.rtp, Some(Duration::from_millis(1300)));
    }

    #[test]
    fn traffic_from_before_this_tune_is_ignored() {
        let start = Instant::now();
        let at = |secs: f64| start + Duration::from_secs_f64(secs);
        // Another receiver delivers RTP and grows the store before this tune is ready.
        let (timing, lines, _) =
            advance_first_tune_timing(fresh(start), at(0.1), false, Some(at(0.1)), 500, false);
        assert!(lines.is_empty());
        // Once ready, the earlier RTP timestamp and the existing store data still do not count.
        let (timing, lines, _) =
            advance_first_tune_timing(timing, at(1.0), true, Some(at(0.1)), 500, false);
        assert!(timing.rtp.is_none());
        assert!(timing.timeshift.is_none());
        assert!(lines.is_empty());
    }

    #[test]
    fn timing_stops_after_the_limit_and_reports_what_was_seen() {
        let start = Instant::now();
        let (_, lines, done) = advance_first_tune_timing(
            fresh(start),
            start + Duration::from_secs(61),
            false,
            None,
            0,
            false,
        );
        assert!(done);
        assert_eq!(
            lines.last().map(String::as_str),
            Some(
                "First tune: timing stopped after 60 s (RTP not seen, timeshift write not seen, first frame not seen)"
            )
        );
    }
}

#[cfg(test)]
mod timeshift_label_tests {
    use super::timeshift_position_label;

    #[test]
    fn the_mandatory_live_delay_is_not_shown_as_an_offset() {
        assert_eq!(timeshift_position_label(44, 3), "BUFFER 00:44");
        assert_eq!(timeshift_position_label(44, 0), "BUFFER 00:44");
    }

    #[test]
    fn a_real_rewind_still_shows_its_offset() {
        assert_eq!(
            timeshift_position_label(44, 4),
            "BUFFER 00:44  ·  −00:04 LIVE"
        );
        assert_eq!(
            timeshift_position_label(3_700, 125),
            "BUFFER 1:01:40  ·  −02:05 LIVE"
        );
    }
}
