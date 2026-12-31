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
    TsInput, VideoFrame,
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
    Settings,
    Log,
}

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
    StartPip(usize),
    StopPip,
    GuideSelectChannel(usize),
    ReconnectChannel(Page, usize),
    StartChannelDrag(Page, usize),
    DropChannel(Page, usize),
    HoverChannelDrop(Page, usize),
    FavoriteRightPress(Page, String),
    FavoriteRightRelease(Page, String),
    ToggleFavoritesOnly,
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
    VideoBrightnessChanged(f32),
    VideoContrastChanged(f32),
    VideoGammaChanged(f32),
    VideoZoomChanged(f32),
    VideoAspectRatioChanged(String),
    TimeshiftDirectoryChanged(String),
    TimeshiftCapacityChanged(String),
    SetTimeshiftRam(bool),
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
    favorites_only: bool,
    drag_source: Option<(Page, usize)>,
    drag_target: Option<(Page, usize)>,
    favorite_right_press: Option<(Page, String, Instant)>,
    pip_channel: Option<usize>,
    pip_frame: Option<VideoFrame>,
    pip_last_frame_update: Option<Instant>,
    pip_player: Option<Player>,
    pip_task: Option<tokio::task::JoinHandle<()>>,
    pip_stop: Option<oneshot::Sender<()>>,
    pip_error: Option<Arc<Mutex<Option<String>>>>,
    player: Option<Player>,
    timeshift_store: Option<TimeshiftStore>,
    timeshift_cursor: Arc<Mutex<Option<TimeshiftCursor>>>,
    timeshift_directory: String,
    timeshift_capacity_gib: String,
    timeshift_ram: bool,
    video_frame: Option<VideoFrame>,
    teletext_frame: Option<VideoFrame>,
    teletext_image: Option<VideoImageAllocation>,
    pending_teletext_frame: Option<VideoFrame>,
    teletext_upload_generation: u64,
    teletext_visible: bool,
    teletext_enabled: bool,
    playback_engine: String,
    video_brightness: f32,
    video_contrast: f32,
    video_gamma: f32,
    video_zoom: f32,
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
    recording_reader_stop: Option<Arc<AtomicBool>>,
    recording_reader_paused: Arc<AtomicBool>,
    recording_reader_task:
        Option<std::thread::JoinHandle<Result<(), fritz_tv_playback::PlaybackError>>>,
    recording_playback_input: Option<TsInput>,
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
    signal_bad_since: Option<Instant>,
    signal_good_since: Option<Instant>,
    last_video_frame_at: Option<Instant>,
    last_video_decode_progress_at: Option<Instant>,
    rebuffer_count: u64,
    rebuffering_active: bool,
    last_video_decoded_frames: u64,
    last_recovery_attempt: Option<Instant>,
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
                "GStreamer ready. Import an M3U playlist to get started.".to_owned(),
            ),
            Err(error) => (
                None,
                format!("GStreamer unavailable: {error}. Playlist management remains available."),
            ),
        };
        let timeshift_ram = load_timeshift_ram();
        let timeshift_directory = if timeshift_ram {
            "/dev/shm/cosmic-fritz-tv-timeshift".to_owned()
        } else {
            load_timeshift_directory()
        };
        let timeshift_capacity_gib = load_timeshift_capacity_gib();
        let timeshift_store = open_timeshift_store(&timeshift_directory, &timeshift_capacity_gib).ok();
        let favorite_urls = load_favorite_urls();
        let favorites_only = !favorite_urls.is_empty();
        let log_tab_visible = load_log_tab_visible();
        let page_tab_model = build_page_tab_model(log_tab_visible);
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
            favorites_only,
            drag_source: None,
            drag_target: None,
            favorite_right_press: None,
            pip_channel: None,
            pip_frame: None,
            pip_last_frame_update: None,
            pip_player: None,
            pip_task: None,
            pip_stop: None,
            pip_error: None,
            player,
            timeshift_store,
            timeshift_cursor: Arc::new(Mutex::new(None)),
            timeshift_directory,
            timeshift_capacity_gib,
            timeshift_ram,
            video_frame: None,
            teletext_frame: None,
            teletext_image: None,
            pending_teletext_frame: None,
            teletext_upload_generation: 0,
            teletext_visible: false,
            teletext_enabled: load_teletext_enabled(),
            playback_engine: load_playback_engine(),
            video_brightness: load_f32_preference("video-brightness", 0.0, -0.5, 0.5),
            video_contrast: load_f32_preference("video-contrast", 1.0, 0.5, 1.5),
            video_gamma: load_f32_preference("video-gamma", 1.0, 0.5, 2.0),
            video_zoom: load_f32_preference("video-zoom", 1.0, 1.0, 2.0),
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
            recording_reader_stop: None,
            recording_reader_paused: Arc::new(AtomicBool::new(false)),
            recording_reader_task: None,
            recording_playback_input: None,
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
            signal_bad_since: None,
            signal_good_since: None,
            last_video_frame_at: None,
            last_video_decode_progress_at: None,
            rebuffer_count: 0,
            rebuffering_active: false,
            last_video_decoded_frames: 0,
            last_recovery_attempt: None,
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
                && self
                    .last_video_decode_progress_at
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
        if self.programme_info_visible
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
        let bottom_overlay = widget::container(controls)
            .width(Length::Fill)
            .style(|_| {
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
        if self.playback_active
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
        if let Some(frame) = &self.pip_frame {
            let pip_content = video_shader_view(frame, false, self.video_adjustments());
            let pip_label = self
                .pip_channel
                .and_then(|index| self.tv_channels.get(index))
                .map(|channel| channel.name.clone())
                .unwrap_or_else(|| "PiP".into());
            let pip_panel: Element<'_, Message> = widget::container(
                widget::column::with_capacity(2)
                    .push(
                        widget::row::with_capacity(2)
                            .push(widget::text::caption(pip_label).width(Length::Fill))
                            .push(widget::button::text("×").on_press(Message::StopPip))
                            .align_y(Alignment::Center),
                    )
                    .push(
                        widget::container(pip_content)
                            .width(Length::Fixed(320.0))
                            .height(Length::Fixed(180.0)),
                    )
                    .spacing(4),
            )
            .padding(6)
            .style(|_| {
                widget::container::Style::default().background(cosmic::iced::Background::Color(
                    cosmic::iced::Color::from_rgba(0.10, 0.12, 0.14, 0.42),
                ))
            })
            .into();
            right = right.push(widget::container(pip_panel).width(Length::Fill));
        }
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
                    if self.favorites_only && !self.favorite_urls.contains(&channel.url) {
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
                                .push(
                                    widget::button::text("● Rec")
                                        .on_press(Message::ScheduleRecording(programme_index, 900)),
                                )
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

        let playback = widget::column::with_capacity(3)
            .push(widget::row::with_capacity(2)
                .push(widget::text::body("Playback engine"))
                .push(cosmic::iced::widget::pick_list(
                    vec!["GStreamer".to_owned(), "VLC".to_owned(), "Automatic".to_owned()],
                    Some(self.playback_engine.clone()),
                    Message::PlaybackEngineChanged,
                ).width(Length::Fixed(180.0)))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::text::caption("VLC uses embedded libVLC for playlist streams, DVB-C timeshift playback, PiP and recordings, including growing files. Automatic selects VLC for ordinary playlist URLs and GStreamer for DVB-C. Both engines support teletext page selection and transparency; GStreamer additionally supports subpage selection and teletext zoom."))
            .push(widget::text::title3("Timeshift"))
            .push(widget::text::body("Mandatory 3-second delayed timeshift playback"))
            .push(widget::row::with_capacity(2)
                .push(widget::checkbox(self.timeshift_ram).on_toggle(Message::SetTimeshiftRam))
                .push(widget::text::body("Use RAM-backed timeshift (/dev/shm)"))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::row::with_capacity(2)
                .push(timeshift_location)
                .push(widget::text_input("2", &self.timeshift_capacity_gib)
                    .on_input(Message::TimeshiftCapacityChanged)
                    .width(Length::Fixed(80.0)))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::button::text("Apply timeshift storage settings")
                .on_press(Message::ApplyTimeshiftSettings))
            .push(widget::text::caption(if self.timeshift_ram { "Every DVB-C channel starts after a 3-second capture delay. RAM timeshift uses a bounded temporary cache in /dev/shm; it is lost when the app or system stops. Ensure /dev/shm has enough free space." } else { "Every DVB-C channel starts after a 3-second capture delay. Disk timeshift uses a bounded circular cache; old transport data is overwritten as the ring fills. Changes apply on the next channel tune." }))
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
                    let Some(pixels) = bytes.get(
                        self.frame.offset..self.frame.offset.saturating_add(required),
                    ) else {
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
        let source_aspect = (width as f32 * self.frame.par_n.max(1) as f32
            / self.frame.par_d.max(1) as f32)
            / height as f32;
        let image_aspect = match self.adjustments.aspect_mode {
            1 => 4.0 / 3.0,
            2 => 16.0 / 9.0,
            3 => screen_aspect,
            _ => source_aspect,
        };
        let mut uniform = Vec::with_capacity(32);
        for value in [
            screen_aspect,
            image_aspect,
            if self.top_aligned { 1.0_f32 } else { 0.0_f32 },
            self.adjustments.zoom,
            self.adjustments.brightness,
            self.adjustments.contrast,
            self.adjustments.gamma,
            0.0_f32,
        ] {
            uniform.extend_from_slice(&value.to_ne_bytes());
        }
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
            size: 32,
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
        "playback", "rebuffer", "recovery", "rtp", "gstreamer", "video",
        "decoder", "continuity", "tuner", "stream", "appsink", "buffer",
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

fn build_page_tab_model(log_visible: bool) -> cosmic::widget::segmented_button::SingleSelectModel {
    let mut model = cosmic::widget::segmented_button::Model::builder();
    let mut pages = vec![
        ("video-display-symbolic", "Live TV", Page::Tv),
        ("x-office-calendar-symbolic", "Guide", Page::Guide),
        ("media-record-symbolic", "Recordings", Page::Recordings),
        ("text-x-generic-symbolic", "TXT", Page::Teletext),
        ("preferences-system-symbolic", "Settings", Page::Settings),
    ];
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
        || normalized_channel_identity(programme_id)
            == normalized_channel_identity(&channel.name)
        || normalize_epg_channel_name(programme_id)
            == normalize_epg_channel_name(&channel.name)
        || channel.tvg_id.as_deref().is_some_and(|tvg_id| {
            programme_id == tvg_id
                || normalized_channel_identity(programme_id)
                    == normalized_channel_identity(tvg_id)
                || normalize_epg_channel_name(programme_id)
                    == normalize_epg_channel_name(tvg_id)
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
        .as_chunks::<2>().0.iter()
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
/// has not delivered any valid media RTP yet. The latter gets the longer
/// startup grace period and must not be reported as a mid-stream transport loss.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamRecoveryCause {
    RtpStopped,
    NoRtpObserved,
    VideoStopped,
}

fn stream_recovery_decision(
    video_age: Duration,
    rtp_age: Option<Duration>,
    cooldown_age: Option<Duration>,
) -> Option<(StreamRecoveryCause, Duration)> {
    let (cause, threshold) = match rtp_age {
        Some(age) if age >= Duration::from_secs(5) => {
            (StreamRecoveryCause::RtpStopped, Duration::from_secs(5))
        }
        Some(_) => (StreamRecoveryCause::VideoStopped, Duration::from_secs(8)),
        None => (StreamRecoveryCause::NoRtpObserved, Duration::from_secs(8)),
    };
    let cooled_down = cooldown_age.is_none_or(|age| age >= Duration::from_secs(30));
    (video_age >= threshold && cooled_down).then_some((cause, threshold))
}

#[cfg(test)]
mod stream_recovery_decision_tests {
    use super::{StreamRecoveryCause, stream_recovery_decision};
    use std::time::Duration;

    #[test]
    fn transport_silence_recovers_after_five_seconds_only_after_rtp_was_seen() {
        assert!(
            stream_recovery_decision(Duration::from_secs(4), Some(Duration::from_secs(5)), None)
                .is_none()
        );
        assert_eq!(
            stream_recovery_decision(Duration::from_secs(5), Some(Duration::from_secs(5)), None),
            Some((StreamRecoveryCause::RtpStopped, Duration::from_secs(5)))
        );
    }

    #[test]
    fn session_without_any_rtp_gets_eight_second_startup_grace() {
        assert!(stream_recovery_decision(Duration::from_secs(7), None, None).is_none());
        assert_eq!(
            stream_recovery_decision(Duration::from_secs(8), None, None),
            Some((StreamRecoveryCause::NoRtpObserved, Duration::from_secs(8)))
        );
    }

    #[test]
    fn decoder_stall_with_recent_rtp_keeps_eight_second_grace_period() {
        assert!(
            stream_recovery_decision(Duration::from_secs(7), Some(Duration::from_secs(1)), None)
                .is_none()
        );
        assert_eq!(
            stream_recovery_decision(Duration::from_secs(8), Some(Duration::from_secs(1)), None),
            Some((StreamRecoveryCause::VideoStopped, Duration::from_secs(8)))
        );
    }

    #[test]
    fn skipped_ui_frames_do_not_recover_while_decoded_progress_is_fresh() {
        // The watchdog age is measured from decoded frames reaching appsink,
        // not from the last frame the UI happened to present.
        assert!(
            stream_recovery_decision(Duration::from_secs(1), Some(Duration::from_secs(10)), None)
                .is_none()
        );
    }

    #[test]
    fn recovery_cooldown_prevents_repeated_retunes() {
        assert!(
            stream_recovery_decision(Duration::from_secs(20), None, Some(Duration::from_secs(29)),)
                .is_none()
        );
        assert!(
            stream_recovery_decision(Duration::from_secs(20), None, Some(Duration::from_secs(30)),)
                .is_some()
        );
    }
}

/// Keep the remaining-time label readable instead of compressing it into
/// the filled portion of the programme progress bar near the end.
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
        .filter(|gib| (1..=16).contains(gib))
        .unwrap_or(2)
        .to_string()
}

fn save_timeshift_capacity_gib(gib: u32) -> Result<(), String> {
    if !(1..=16).contains(&gib) {
        return Err("Timeshift capacity must be between 1 and 16 GiB.".into());
    }
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("timeshift-capacity-gib"), gib.to_string())
        .map_err(|error| error.to_string())
}

fn reconfigure_timeshift_store(
    store: &TimeshiftStore,
    directory: &str,
    capacity_gib: &str,
) -> Result<(), String> {
    let path = Path::new(directory.trim());
    if !path.is_absolute() {
        return Err("Timeshift directory must be an absolute path.".into());
    }
    let gib = capacity_gib
        .trim()
        .parse::<u32>()
        .map_err(|_| "Timeshift capacity must be a whole number from 1 to 16 GiB.".to_owned())?;
    if !(1..=16).contains(&gib) {
        return Err("Timeshift capacity must be between 1 and 16 GiB.".into());
    }
    const SEGMENT_BYTES: u64 = 188 * 89_240; // 16 MiB rounded down to whole MPEG-TS packets.
    store
        .reconfigure(path, SEGMENT_BYTES, gib as usize * 64)
        .map_err(|error| error.to_string())
}

fn configure_timeshift_store(
    store: &mut Option<TimeshiftStore>,
    directory: &str,
    capacity_gib: &str,
) -> Result<(), String> {
    if let Some(existing) = store.as_ref() {
        reconfigure_timeshift_store(existing, directory, capacity_gib)
    } else {
        *store = Some(open_timeshift_store(directory, capacity_gib)?);
        Ok(())
    }
}

fn open_timeshift_store(directory: &str, capacity_gib: &str) -> Result<TimeshiftStore, String> {
    let path = Path::new(directory.trim());
    if !path.is_absolute() {
        return Err("Timeshift directory must be an absolute path.".into());
    }
    let gib = capacity_gib
        .trim()
        .parse::<u32>()
        .map_err(|_| "Timeshift capacity must be a whole number from 1 to 16 GiB.".to_owned())?;
    if !(1..=16).contains(&gib) {
        return Err("Timeshift capacity must be between 1 and 16 GiB.".into());
    }
    const SEGMENT_BYTES: u64 = 188 * 89_240; // 16 MiB rounded down to whole MPEG-TS packets.
    let segment_count = (gib as usize) * 64;
    TimeshiftStore::open(path, SEGMENT_BYTES, segment_count).map_err(|error| error.to_string())
}

fn load_playback_engine() -> String {
    app_data_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("playback-engine")).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| matches!(value.as_str(), "GStreamer" | "VLC" | "Automatic"))
        .unwrap_or_else(|| "GStreamer".to_owned())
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
            let mut service_names = HashMap::<u16, String>::new();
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
                                                service_names
                                                    .insert(service.service_id, service.name);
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
                                                if let Some(service_name) =
                                                    service_names.get(&event.service_id)
                                                    && let Some(channel_name) = channel_names.get(
                                                        &normalize_epg_channel_name(service_name),
                                                    )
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
    input: Option<TsInput>,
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
    timeshift_writer: Option<TimeshiftWriter>,
    timeshift_store: Option<TimeshiftStore>,
    timeshift_cursor: Arc<Mutex<Option<TimeshiftCursor>>>,
) -> Result<(), String> {
    let store = timeshift_store
        .clone()
        .ok_or_else(|| "Mandatory timeshift storage is unavailable; refusing direct playback".to_owned())?;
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
    // A channel can be superseded while the tuner pool is acquiring an idle
    // slot. Keep this phase cancellable too, otherwise rapid selections can
    // leave obsolete tune requests queued behind an earlier session.
    let lease = tokio::select! {
        result = pool.tune(&params) => result.map_err(|error| format!("DVB-C tune failed: {error}"))?,
        _ = &mut stop => return Ok(()),
    };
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
        entries.push(format!(
            "RTP socket receive buffer: {} KiB actual (32 MiB requested by the app).",
            lease.session().rtp_receive_buffer_bytes / 1024
        ));
        entries.push(format!("Accepting RTP only from {expected_rtp} and RTCP only from {expected_rtcp}; other session packets will be discarded."));
    }
    if let Ok(mut slot) = progress.lock() {
        *slot = Some(format!(
            "SAT>IP tuner {} on local RTP port {client_port}; negotiated: {negotiated_transport}",
            lease.session().stream_id()
        ));
    }
    let mut received_packets = 0u64;
    let mut timeshift_sequence = 0u64;
    let mut timeshift_queue_drops = 0u64;
    let mut reported_timeshift_error: Option<String> = None;
    let mut last_timeshift_error_check = Instant::now();
    // Delayed playback runs on its own thread. It waits for a measured three-second
    // capture window and maintains that delay while feeding the bounded appsrc
    // queue. SAT>IP reception and timeshift writing remain independent.
    let reader_stop = Arc::new(AtomicBool::new(false));
    let cursor = TimeshiftCursor::at_oldest(store.clone())
        .map_err(|error| format!("Could not initialise timeshift cursor: {error}"))?;
    if let Ok(mut slot) = timeshift_cursor.lock() {
        *slot = Some(cursor);
    }
    if input.is_some() {
        let reader_input = input.clone().expect("GStreamer reader requires an input");
        let reader_progress = progress.clone();
        let reader_stop_thread = reader_stop.clone();
        let reader_cursor = timeshift_cursor.clone();
        std::thread::Builder::new()
            .name("fritz-tv-timeshift-reader".into())
            .spawn(move || {
                const START_DELAY: Duration = Duration::from_secs(3);
                const READ_CHUNK_BYTES: usize = 64 * 1024;
                let mut last_sample_at = Instant::now();
                let mut last_sample_offset = 0u64;
                let mut estimated_bytes_per_second = 0.0f64;
                let mut first_data_at: Option<Instant> = None;
                let mut started = false;
                while !reader_stop_thread.load(Ordering::Acquire) {
                    let now = Instant::now();
                    let window = match store.window() {
                        Ok(window) => window,
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(20));
                            continue;
                        }
                    };
                    if window.live_offset > 0 && first_data_at.is_none() {
                        first_data_at = Some(now);
                    }
                    if now.duration_since(last_sample_at) >= Duration::from_millis(250) {
                        let elapsed = now.duration_since(last_sample_at).as_secs_f64();
                        let received = window.live_offset.saturating_sub(last_sample_offset);
                        if received > 0 && elapsed > 0.0 {
                            let sample_rate = received as f64 / elapsed;
                            estimated_bytes_per_second = if estimated_bytes_per_second == 0.0 {
                                sample_rate
                            } else if sample_rate >= estimated_bytes_per_second {
                                estimated_bytes_per_second * 0.75 + sample_rate * 0.25
                            } else {
                                // Short transport gaps must not collapse the target
                                // delay and make playback chase the live edge.
                                estimated_bytes_per_second * 0.98 + sample_rate * 0.02
                            };
                        }
                        last_sample_offset = window.live_offset;
                        last_sample_at = now;
                    }
                    if estimated_bytes_per_second <= 0.0 {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    let cursor_offset = reader_cursor
                        .lock()
                        .ok()
                        .and_then(|slot| slot.as_ref().map(TimeshiftCursor::offset));
                    let Some(cursor_offset) = cursor_offset else {
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    };
                    let buffered_bytes = window.live_offset.saturating_sub(cursor_offset);
                    let required_delay_bytes =
                        (estimated_bytes_per_second * START_DELAY.as_secs_f64()) as u64;
                    if !started {
                        let capture_age = first_data_at.map(|at| now.duration_since(at));
                        if capture_age.is_none_or(|age| age < START_DELAY)
                            || buffered_bytes < required_delay_bytes
                        {
                            std::thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                        if let Err(error) = reader_input.start_playback() {
                            if let Ok(mut slot) = reader_progress.lock() {
                                *slot = Some(format!("Could not start delayed playback: {error}"));
                            }
                            return;
                        }
                        started = true;
                        if let Ok(mut slot) = reader_progress.lock() {
                            *slot = Some("3-second timeshift delay ready; delayed playback started.".into());
                        }
                    }
                    // Pace from the capture edge, not by draining disk as fast as
                    // possible. This keeps the decoder input approximately 3 seconds
                    // behind live while preserving the transport stream's native rate.
                    if buffered_bytes <= required_delay_bytes {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    if !reader_input.can_accept_ts_bytes(READ_CHUNK_BYTES) {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    let next = reader_cursor.lock().ok().and_then(|mut slot| {
                        let cursor = slot.as_mut()?;
                        match cursor.read_next(READ_CHUNK_BYTES) {
                            Ok(Some(bytes)) => Some(
                                reader_input
                                    .push_ts_owned(bytes)
                                    .map(|_| true)
                                    .map_err(|error| error.to_string()),
                            ),
                            Ok(None) => Some(Ok(false)),
                            Err(error) => {
                                *slot = TimeshiftCursor::at_oldest(store.clone()).ok();
                                Some(Err(error.to_string()))
                            }
                        }
                    });
                    match next {
                        Some(Ok(true)) => {}
                        Some(Ok(false)) => std::thread::sleep(Duration::from_millis(5)),
                        Some(Err(_)) => std::thread::sleep(Duration::from_millis(10)),
                        None => std::thread::sleep(Duration::from_millis(20)),
                    }
                }
            })
            .map_err(|error| format!("Could not start timeshift playback reader: {error}"))?;
    }
    let mut rtp_reorder = RtpReorderBuffer::new(64);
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
    let mut service_names = HashMap::<u16, String>::new();
    let mut keepalive = tokio::time::interval(Duration::from_secs(25));
    keepalive.tick().await;
    let mut requested_stop = false;
    let receive_result = loop {
        match tokio::select! {
            result = lease.session().receive_rtp_timeout(&mut buffer) => result,
            // RTCP status packets can arrive continuously even when RTP has
            // stopped. Keep the RTSP session alive on an independent timer;
            // tying OPTIONS to an RTP receive timeout lets RTCP traffic starve
            // keepalives until the FRITZ!Box's 60-second session expires.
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
            result = lease.session().receive_rtcp(&mut rtcp_buffer) => {
                match result {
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
                if let Some(input) = &input {
                    input.observe_rtp_arrival(&buffer[..length]);
                }
                received_packets += 1;
                window_packets += 1;
                window_bytes += length as u64;
                *packet_sizes.entry(length).or_default() += 1;
                if packet_samples.len() < 3 {
                    let sample = buffer[..length.min(16)]
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<Vec<_>>()
                        .join(" ");
                    packet_samples.push(format!("{source} ({length} bytes): {sample}"));
                }
                if last_rate_update.elapsed() >= Duration::from_secs(2) {
                    let elapsed = last_rate_update.elapsed().as_secs_f64().max(0.001);
                    let packets_per_second = window_packets as f64 / elapsed;
                    let bits_per_second = (window_bytes as f64 * 8.0) / elapsed;
                    timeshift_bitrate_bps.store(bits_per_second.max(1.0) as u64, Ordering::Relaxed);
                    let kilobits_per_second = bits_per_second / 1_000.0;
                    let megabits_per_second = bits_per_second / 1_000_000.0;
                    if let Ok(mut slot) = bitrate.lock() {
                        *slot = Some(if megabits_per_second >= 1.0 {
                            format!("{megabits_per_second:.2} Mbit/s")
                        } else {
                            format!("{kilobits_per_second:.0} kbit/s")
                        });
                    }
                    let average_packet_bytes = window_bytes as f64 / window_packets.max(1) as f64;
                    if let Ok(mut slot) = progress.lock() {
                        *slot = Some(format!(
                            "SAT>IP: {packets_per_second:.1} UDP packets/s · {kilobits_per_second:.2} kbit/s ({megabits_per_second:.4} Mbit/s) · avg {average_packet_bytes:.0} bytes/packet · {received_packets} total · {valid_rtp_packets} valid RTP · {valid_ts_packets} MPEG-TS packets · source {source}"
                        ));
                    }
                    window_packets = 0;
                    window_bytes = 0;
                    last_rate_update = Instant::now();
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
                        if last_timeshift_error_check.elapsed() >= Duration::from_secs(2) {
                            last_timeshift_error_check = Instant::now();
                            if let Some(writer) = &timeshift_writer {
                                let current_error = writer.last_error().ok().flatten();
                                if current_error != reported_timeshift_error {
                                    if let Some(error) = &current_error {
                                        if let Ok(mut entries) = satip_log.lock() {
                                            entries.push(format!(
                                                "Timeshift disk writer error: {error}"
                                            ));
                                        }
                                        if let Ok(mut slot) = progress.lock() {
                                            *slot =
                                                Some(format!("Timeshift storage error: {error}"));
                                        }
                                    }
                                    reported_timeshift_error = current_error;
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
                // Track valid media RTP independently of MPEG-TS inspection:
                // parser/demux errors must not be mistaken for a dead UDP link.
                if packet.payload_type == 33
                    && let Ok(mut activity) = rtp_activity.lock()
                {
                    *activity = Some(Instant::now());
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
                // Persist validated MPEG-TS payloads on a dedicated bounded
                // worker. A slow disk or full queue never blocks RTP reception;
                // missing chunks remain local discontinuities and do not erase
                // previously captured rewind history.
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
                            Ok(false) => {
                                timeshift_queue_drops = timeshift_queue_drops.saturating_add(1);
                                if (timeshift_queue_drops == 1
                                    || timeshift_queue_drops.is_multiple_of(100))
                                    && let Ok(mut entries) = satip_log.lock()
                                {
                                    entries.push(format!("Timeshift writer queue full; {timeshift_queue_drops} capture chunks dropped. Previously retained rewind history is preserved."));
                                }
                            }
                            Err(error) => {
                                if let Ok(mut entries) = satip_log.lock() {
                                    entries.push(format!("Timeshift capture unavailable: {error}"));
                                }
                            }
                        }
                    }
                }
                if timeshift_store.is_none()
                    && let Some(input) = &input
                    && let Err(error) = input.push_rtp(&buffer[..length])
                {
                    // Channel changes stop the receiver and replace the shared
                    // GStreamer pipeline immediately. The old appsrc can therefore
                    // return "Pad is flushing" before the stop branch wins the
                    // select above. That is an expected teardown race.
                    match stop.try_recv() {
                        Ok(()) | Err(oneshot::error::TryRecvError::Closed) => {
                            requested_stop = true;
                            break Ok(());
                        }
                        Err(oneshot::error::TryRecvError::Empty) => {
                            break Err(error.to_string());
                        }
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
                                        service_names.insert(service.service_id, service.name);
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
                                    if let Some(service_name) = service_names.get(&event.service_id)
                                        && let Some(channel_name) = channel_names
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
    reader_stop.store(true, Ordering::Release);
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
        assert!(is_playback_related_log("Recovery: video stalled (video 8.0s, RTP 0.2s, limit 8s)."));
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
            APP_SOURCE.contains("if (video_uniforms.top_aligned > 0.5) {\n            uv.y = uv.y / content_height;"),
            "the shader must anchor the image to the top instead of vertically centring it"
        );
    }
}
