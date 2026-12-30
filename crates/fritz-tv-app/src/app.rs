use cosmic::iced::{Alignment, Length, Subscription};
use cosmic::prelude::*;
use cosmic::widget;
use fritz_tv_core::{DvbCParams, Playlist, Programme, RtpPacket, RtpReorderBuffer, SatIpError, SatIpRtcpStatus, TunerPool, XmltvGuide};
use fritz_tv_playback::{PlaybackStats, Player, RecordingCursor, TimeshiftCursor, TimeshiftStore, TimeshiftWriter, TsInput, VideoFrame};
use fritz_tv_store::{RecordingRule, ScheduledRecording, Store};
use std::{borrow::Cow, collections::{BTreeMap, HashMap, HashSet}, path::{Path, PathBuf}, net::{IpAddr, SocketAddr}, sync::{atomic::{AtomicBool, AtomicU64, Ordering}, Arc, Mutex}};
use std::time::{Duration, Instant};
use chrono::Datelike;
use tokio::sync::oneshot;
use url::Url;

fn glass_background(alpha: f32) -> cosmic::iced::Background {
    // Keep glass surfaces simple and neutral. A flat translucent fill is
    // easier to read over moving video than decorative gradients.
    cosmic::iced::Background::Color(
        cosmic::iced::Color::from_rgba(0.12, 0.15, 0.19, alpha.clamp(0.0, 1.0))
    )
}

fn contrasting_text_color(background: cosmic::iced::Color) -> cosmic::iced::Color {
    // Compare WCAG relative luminance so progress text stays legible against
    // whichever accent colour the active COSMIC theme uses for the filled bar.
    let linear = |channel: f32| {
        if channel <= 0.04045 { channel / 12.92 } else { ((channel + 0.055) / 1.055).powf(2.4) }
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
pub enum Page { Tv, Guide, Recordings, Settings, Log }

pub type ChannelData = (String, String, String, Option<String>, Option<String>, Option<String>, Option<String>, Option<bool>);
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
    EditRecording(String),
    RecordingEditTitleChanged(String),
    SaveRecordingTitle,
    CancelRecordingEdit,
    ToggleMute,
    VolumeDown,
    VolumeUp,
    ToggleTeletext,
    TeletextPageChanged(String),
    TeletextSubpageChanged(String),
    SetTeletextPage(u16),
    ApplyTeletextSubpage,
    TeletextPreviousPage,
    TeletextNextPage,
    TeletextAllSubpages,
    SetTeletextEnabled(bool),
    SetEpgScanDuringLive(bool),
    DiscoverFritzBox,
    FritzBoxAddressChanged(String),
    FritzBoxUsernameChanged(String),
    FritzBoxPasswordChanged(String),
    ImportFritzBox,
    ClearChannelImports,
    ClearChannelsOnImportChanged(bool),
    SetStatusBarVisible(bool),
    SetLogTabVisible(bool),
    NetworkBufferChanged(String),
    DeinterlaceModeChanged(String),
    DeinterlaceMethodChanged(String),
    DeinterlaceFieldOrderChanged(String),
    VideoEdgeCropChanged(u8),
    TimeshiftDirectoryChanged(String),
    TimeshiftCapacityChanged(String),
    SetTimeshiftEnabled(bool),
    SetTimeshiftInMemory(bool),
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
    DeleteRecording(String),
    ShowRecordingInFiles(String),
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
    CopyLog,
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
    favorite_feedback: Option<(String, bool, Instant)>,
    pip_channel: Option<usize>,
    pip_frame: Option<VideoFrame>,
    pip_player: Option<Player>,
    pip_task: Option<tokio::task::JoinHandle<()>>,
    pip_stop: Option<oneshot::Sender<()>>,
    pip_error: Option<Arc<Mutex<Option<String>>>>,

    player: Option<Player>,
    timeshift_store: Option<TimeshiftStore>,
    timeshift_cursor: Arc<Mutex<Option<TimeshiftCursor>>>,
    timeshift_playback_active: Arc<AtomicBool>,
    timeshift_directory: String,
    timeshift_capacity_gib: String,
    timeshift_enabled: bool,
    timeshift_in_memory: bool,
    video_frame: Option<VideoFrame>,
    teletext_frame: Option<VideoFrame>,
    teletext_image: Option<VideoImageAllocation>,
    pending_teletext_frame: Option<VideoFrame>,
    teletext_upload_generation: u64,
    teletext_visible: bool,
    teletext_enabled: bool,
    network_buffer_ms: String,
    deinterlace_mode: String,
    deinterlace_method: String,
    deinterlace_field_order: String,
    video_edge_crop_px: u8,
    teletext_page: String,
    teletext_subpage: String,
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
    epg_scan_during_live: bool,
    epg_scan_during_live_shared: Arc<AtomicBool>,
    playback_active: bool,
    playback_paused: bool,
    prefer_hd: bool,
    fullscreen_video: bool,
    fullscreen_infobar_visible: bool,
    fullscreen_infobar_until: Option<Instant>,
    programme_info_visible: bool,
    programme_info_until: Option<Instant>,
    programme_info_sidecar: Arc<AtomicBool>,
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
    recording_playback_filename: Option<String>,
    recording_playback_cursor: Arc<Mutex<Option<RecordingCursor>>>,
    recording_reader_stop: Option<Arc<AtomicBool>>,
    recording_reader_paused: Arc<AtomicBool>,
    recording_reader_task: Option<std::thread::JoinHandle<Result<(), fritz_tv_playback::PlaybackError>>>,
    recording_playback_input: Option<TsInput>,
    recording_playback_bitrate: u64,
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
    last_playback_stats_log_at: Option<Instant>,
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
}

fn keyboard_shortcut(event: cosmic::iced::keyboard::Event) -> Option<Message> {
    use cosmic::iced::keyboard::{Event, Key, key::Named};
    let Event::KeyPressed { key, modifiers, .. } = event else { return None; };
    let control = modifiers.control();
    let alt = modifiers.alt();
    let shift = modifiers.shift();

    if let Key::Named(named) = key {
        return match named {
            Named::Escape => Some(Message::ExitFullscreen),
            Named::F11 => Some(if shift { Message::ExitFullscreen } else { Message::ToggleFullscreen }),
            Named::ArrowUp | Named::PageUp => Some(Message::ChannelStep(-1)),
            Named::ArrowDown | Named::PageDown => Some(Message::ChannelStep(1)),
            Named::Home => Some(Message::ChannelFirst),
            Named::End => Some(Message::ChannelLast),
            Named::ArrowLeft if alt => Some(Message::ChannelStep(-1)),
            Named::ArrowRight if alt => Some(Message::ChannelStep(1)),
            _ => None,
        };
    }

    let Key::Character(character) = key else { return None; };
    let key = character.to_ascii_lowercase();
    if control {
        return match key.as_str() {
            "1" => Some(Message::SelectPage(Page::Tv)),
            "2" => Some(Message::SelectPage(Page::Guide)),
            "3" => Some(Message::SelectPage(Page::Recordings)),
            "4" => Some(Message::SelectPage(Page::Settings)),
            "5" => Some(Message::SelectPage(Page::Log)),
            _ => None,
        };
    }
    if alt { return None; }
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

    fn core(&self) -> &cosmic::Core { &self.core }
    fn core_mut(&mut self) -> &mut cosmic::Core { &mut self.core }

    fn init(core: cosmic::Core, _flags: ()) -> (Self, Task<cosmic::Action<Message>>) {
        let (player, status) = match Player::new() {
            Ok(player) => (Some(player), "GStreamer ready. Import an M3U playlist to get started.".to_owned()),
            Err(error) => (None, format!("GStreamer unavailable: {error}. Playlist management remains available.")),
        };
        let timeshift_directory = load_timeshift_directory();
        let timeshift_capacity_gib = load_timeshift_capacity_gib();
        let timeshift_enabled = load_timeshift_enabled();
        let timeshift_in_memory = load_timeshift_in_memory();
        let timeshift_store = if timeshift_enabled {
            open_timeshift_store(&timeshift_directory, &timeshift_capacity_gib, timeshift_in_memory).ok()
        } else { None };
        let favorite_urls = load_favorite_urls();
        let favorites_only = !favorite_urls.is_empty();
        let log_tab_visible = load_log_tab_visible();
        let page_tab_model = build_page_tab_model(log_tab_visible);
        let scheduled_recordings = app_data_dir().ok().and_then(|dir| {
            std::fs::create_dir_all(&dir).ok()?;
            let store = Store::open(dir.join("tv.sqlite3")).ok()?;
            let _ = store.recover_interrupted_recordings();
            store.load_scheduled_recordings().ok()
        }).unwrap_or_default();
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
            favorite_feedback: None,
            pip_channel: None,
            pip_frame: None,
            pip_player: None,
            pip_task: None,
            pip_stop: None,
            pip_error: None,

            player,
            timeshift_store,
            timeshift_cursor: Arc::new(Mutex::new(None)),
            timeshift_playback_active: Arc::new(AtomicBool::new(false)),
            timeshift_directory,
            timeshift_capacity_gib,
            timeshift_enabled,
            timeshift_in_memory,
            video_frame: None,
            teletext_frame: None,
            teletext_image: None,
            pending_teletext_frame: None,
            teletext_upload_generation: 0,
            teletext_visible: false,
            teletext_enabled: load_teletext_enabled(),
            network_buffer_ms: load_network_buffer_ms(),
            deinterlace_mode: load_deinterlace_mode(),
            deinterlace_method: load_deinterlace_method(),
            deinterlace_field_order: load_deinterlace_field_order(),
            video_edge_crop_px: load_video_edge_crop_px(),
            teletext_page: "100".into(),
            teletext_subpage: String::new(),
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
            epg_scan_during_live: load_bool_preference("epg-scan-during-live", true),
            epg_scan_during_live_shared: Arc::new(AtomicBool::new(load_bool_preference("epg-scan-during-live", true))),
            playback_active: false,
            playback_paused: false,
            prefer_hd: true,
            fullscreen_video: false,
            fullscreen_infobar_visible: true,
            fullscreen_infobar_until: None,
            programme_info_visible: true,
            programme_info_until: None,
            programme_info_sidecar: Arc::new(AtomicBool::new(false)),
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
            recording_playback_filename: None,
            recording_playback_cursor: Arc::new(Mutex::new(None)),
            recording_reader_stop: None,
            recording_reader_paused: Arc::new(AtomicBool::new(false)),
            recording_reader_task: None,
            recording_playback_input: None,
            recording_playback_bitrate: 8_000_000,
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
            last_playback_stats_log_at: None,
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
            log_entries: vec![format!("{}  {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), status)],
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
        let title_task = app.core.main_window_id()
            .map(|id| app.set_window_title("COSMIC FRITZ! TV".to_owned(), id))
            .unwrap_or_else(Task::none);
        let maximize_task = app.core.main_window_id()
            .map(|id| cosmic::iced::window::maximize(id, true)
                .map(|_: ()| cosmic::Action::App(Message::Noop)))
            .unwrap_or_else(Task::none);
        let library_task = cosmic::task::future(async {
            Message::LibraryLoaded(load_saved_channels().await)
        });
        let logo_task = cosmic::task::future(async {
            Message::SavedChannelLogosLoaded(download_all_channel_logos(Arc::new(Mutex::new((0, 0)))).await)
        });
        let epg_task = cosmic::task::future(async {
            Message::EpgLoaded(load_saved_programmes().await)
        });
        let auto_sync_task = match crate::fritzbox::validate_manual_address(&app.fritzbox_address) {
            Ok(address) => cosmic::task::future(async move {
                Message::FritzBoxAutoSyncLoaded(import_fritzbox_playlist(address, String::new(), String::new(), false).await)
            }),
            Err(_) => Task::none(),
        };
        (app, Task::batch(vec![title_task, maximize_task, library_task, logo_task, epg_task, auto_sync_task]))
    }

    fn view(&self) -> Element<'_, Message> {
        if self.fullscreen_video {
            // Native fullscreen video with the EPG panel layered over the
            // picture. The info panel is shown briefly after channel changes,
            // then FrameTick hides it automatically.
            let video: Element<'_, Message> = if let Some(frame) = &self.video_frame {
                video_shader_view(frame, true, self.video_edge_crop_px)
            } else {
                widget::container(widget::text::title2("Waiting for live video…"))
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill)
                    .style(|_| widget::container::Style::default()
                        .background(cosmic::iced::Background::Color(
                            cosmic::iced::Color::from_rgba(0.10, 0.12, 0.15, 0.48)
                        )))
                    .into()
            };
            let mut fullscreen = cosmic::iced::widget::Stack::new()
                .push(video)
                .width(Length::Fill)
                .height(Length::Fill);
            if self.playback_active
                && self.selected_channel_page == Some(Page::Tv)
                && (self.video_frame.is_none()
                    || self.last_video_frame_at.is_none_or(|at| at.elapsed() >= Duration::from_secs(3)))
            {
                let channel = self.selected_channel.and_then(|index| self.tv_channels.get(index));
                const BUFFER_SPINNER: [&str; 8] = ["◐", "◓", "◑", "◒", "◐", "◓", "◑", "◒"];
                let paused = self.playback_paused;
                let mut indicator = widget::column::with_capacity(3).spacing(8)
                    .align_x(Alignment::Center)
                    .push(widget::text::title1(if paused { "Ⅱ" } else { BUFFER_SPINNER[self.buffering_animation_frame % BUFFER_SPINNER.len()] }))
                    .push(widget::text::title3(if paused { "Paused" } else if self.video_frame.is_some() { "Rebuffering…" } else { "Buffering…" }));
                if let Some(path) = channel.and_then(|channel| channel.logo.as_ref()) {
                    indicator = indicator.push(widget::image(cosmic::iced::widget::image::Handle::from_path(path.clone()))
                        .width(Length::Fixed(180.0)).height(Length::Fixed(102.0)));
                } else if let Some(channel) = channel {
                    indicator = indicator.push(widget::text::title2(&channel.name));
                }
                let logo_panel = widget::container(indicator)
                    .padding([18, 24])
                    .width(Length::Shrink)
                    .style(|_| {
                        widget::container::Style::default()
                            .background(glass_background(0.66))
                            .border(cosmic::iced::Border {
                                color: cosmic::iced::Color::from_rgba(0.72, 0.78, 0.84, 0.24),
                                width: 1.0,
                                radius: 0.0.into(),
                            })
                    });
                let overlay: Element<'_, Message> = widget::container(logo_panel)
                    .width(Length::Fill).height(Length::Fill)
                    .center_x(Length::Fill).center_y(Length::Fill)
                    .into();
                fullscreen = fullscreen.push(overlay);
            }
            if let Some(frame) = &self.pip_frame {
            let pip_content = video_shader_view(frame, true, self.video_edge_crop_px);
            let pip_label = self.pip_channel.and_then(|index| self.tv_channels.get(index))
                .map(|channel| channel.name.clone()).unwrap_or_else(|| "PiP".into());
            let pip_panel: Element<'_, Message> = widget::container(
                widget::column::with_capacity(2)
                    .push(widget::row::with_capacity(2)
                        .push(widget::text::caption(pip_label).width(Length::Fill))
                        .push(widget::button::text("×").on_press(Message::StopPip))
                        .align_y(Alignment::Center))
                    .push(widget::container(pip_content).width(Length::Fixed(320.0)).height(Length::Fixed(180.0)))
                    .spacing(4)
            ).padding(6).style(|_| widget::container::Style::default()
                .background(cosmic::iced::Background::Color(cosmic::iced::Color::from_rgba(0.10,0.12,0.15,0.48)))
                .border(cosmic::iced::Border { color: cosmic::iced::Color::from_rgba(1.0,1.0,1.0,0.30), width: 1.0, radius: 0.0.into() })).into();
            let pip_overlay: Element<'_, Message> = widget::container(pip_panel)
                .width(Length::Fill).height(Length::Fill)
                .align_x(Alignment::End).align_y(Alignment::Start).padding(12).into();
            fullscreen = fullscreen.push(pip_overlay);
        }
        if self.volume_indicator_until.is_some_and(|deadline| Instant::now() < deadline) {
                let percent = (self.volume * 100.0).round() as u32;
                let filled = ((percent as usize * 16) / 100).min(16);
                let meter = format!("{}{}", "▰".repeat(filled), "▱".repeat(16 - filled));
                let indicator: Element<'_, Message> = widget::container(
                    widget::text::title3(format!("{}  {percent}%  {meter}", if self.muted { "🔇" } else { "🔊" }))
                )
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
            if self.fullscreen_infobar_visible && self.playback_active && self.selected_channel_page == Some(Page::Tv) {
                let selected_channel = self.selected_channel.and_then(|index| self.tv_channels.get(index));
                let now = chrono::Utc::now().timestamp();
                let playback_time = self.timeshift_playback_timestamp(now);
                let current_show = selected_channel.and_then(|channel| {
                    self.programme_candidates(channel).into_iter()
                        .filter_map(|index| self.programmes.get(index))
                        .filter(|programme| programme_matches_channel(programme, channel) && programme.contains(playback_time))
                        .max_by_key(|programme| {
                            let description = programme.description.as_deref().unwrap_or_default().trim();
                            let subtitle = programme.subtitle.as_deref().unwrap_or_default().trim();
                            (description.len(), subtitle.len())
                        })
                });
                let duration_label = |seconds: i64| {
                    let seconds = seconds.max(0);
                    let hours = seconds / 3600;
                    let minutes = (seconds % 3600) / 60;
                    let secs = seconds % 60;
                    if hours > 0 { format!("{hours}:{minutes:02}:{secs:02}") }
                    else { format!("{minutes}:{secs:02}") }
                };
                let mut programme_bar = widget::column::with_capacity(2).spacing(4);
                if let Some(programme) = current_show {
                    let duration = programme.duration_seconds().max(1);
                    let elapsed = playback_time.saturating_sub(programme.start).clamp(0, duration);
                    let remaining = programme.end.saturating_sub(playback_time).max(0);
                    let progress = (elapsed as f32 / duration as f32).clamp(0.0, 1.0);
                    let accent: cosmic::iced::Color = cosmic::theme::active().cosmic().accent_color().into();
                    let elapsed_label = if progress >= 0.12 {
                        widget::text::caption(duration_label(elapsed))
                            .class(cosmic::theme::Text::from(contrasting_text_color(accent)))
                    } else {
                        widget::text::caption("")
                    };
                    let remaining_label = if progress < 1.0 {
                        widget::text::caption(format!("−{}", duration_label(remaining)))
                            .class(cosmic::theme::Text::from(contrasting_text_color(
                                cosmic::iced::Color::from_rgb(0.08, 0.10, 0.12)
                            )))
                    } else {
                        widget::text::caption("")
                    };
                    let elapsed_width = if progress >= 1.0 {
                        Length::Fill
                    } else {
                        Length::FillPortion((progress * 10_000.0).round().clamp(1.0, 9_999.0) as u16)
                    };
                    let remaining_width = if progress < 1.0 {
                        Length::FillPortion(((1.0 - progress) * 10_000.0).round().clamp(1.0, 10_000.0) as u16)
                    } else {
                        Length::Shrink
                    };
                    let time_labels = widget::row::with_capacity(2)
                        .push(widget::container(elapsed_label)
                            .width(elapsed_width)
                            .align_x(Alignment::End)
                            .padding([0, 6]))
                        .push(widget::container(remaining_label)
                            .width(remaining_width)
                            .align_x(Alignment::End)
                            .padding([0, 6]))
                        .align_y(Alignment::Center)
                        .width(Length::Fill)
                        .height(Length::Fixed(22.0));
                    let progress_with_times = widget::container(cosmic::iced::widget::Stack::new()
                        .push(widget::container(
                            widget::row::with_capacity(2)
                                .push(widget::container(cosmic::iced::widget::Space::new())
                                    .width(Length::FillPortion((progress * 10_000.0).round().clamp(1.0, 10_000.0) as u16))
                                    .height(Length::Fill)
                                    .style(move |_| widget::container::Style::default()
                                        .background(cosmic::iced::Background::Color(accent))))
                                .push(widget::container(cosmic::iced::widget::Space::new())
                                    .width(if progress < 1.0 {
                                        Length::FillPortion(((1.0 - progress) * 10_000.0).round().clamp(1.0, 10_000.0) as u16)
                                    } else {
                                        Length::Shrink
                                    })
                                    .height(Length::Fill)
                                    .style(|_| widget::container::Style::default()
                                        .background(cosmic::iced::Background::Color(
                                            cosmic::iced::Color::from_rgba(0.08, 0.10, 0.12, 0.42)
                                        ))))
                                .height(Length::Fill)
                        ).width(Length::Fill).height(Length::Fixed(22.0)))
                        .push(widget::container(time_labels)
                            .width(Length::Fill)
                            .height(Length::Fixed(22.0))))
                        .width(Length::Fill)
                        .height(Length::Fixed(22.0))
                        .style(|_| widget::container::Style::default()
                            .background(cosmic::iced::Background::Color(
                                cosmic::iced::Color::from_rgba(0.08, 0.10, 0.12, 0.42)
                            ))
                            .border(cosmic::iced::Border {
                                color: cosmic::iced::Color::from_rgba(1.0, 1.0, 1.0, 0.18),
                                width: 1.0,
                                radius: 0.0.into(),
                            }));
                    programme_bar = programme_bar
                        .push(widget::text::body(&programme.title))
                        .push(progress_with_times);
                } else {
                    let idle_progress = cosmic::iced::widget::Stack::new()
                        .push(widget::container(cosmic::iced::widget::progress_bar(0.0..=1.0, 0.0))
                            .width(Length::Fill).height(Length::Fixed(22.0)))
                        .push(widget::container(widget::text::caption("LIVE · programme timing unavailable"))
                            .width(Length::Fill).height(Length::Fixed(22.0))
                            .center_x(Length::Fill).center_y(Length::Fill))
                        .width(Length::Fill).height(Length::Fixed(22.0));
                    programme_bar = programme_bar
                        .push(widget::text::body(selected_channel.map(|channel| channel.name.as_str()).unwrap_or("Live TV")))
                        .push(idle_progress);
                }
                let timeshift_active = self.timeshift_cursor.lock()
                    .map(|cursor| cursor.is_some()).unwrap_or(false);
                let mut left = widget::row::with_capacity(9);
                if timeshift_active {
                    left = left
                        .push(widget::button::text("⏪").on_press(Message::TimeshiftSeekBackward))
                        .push(widget::button::text("⏩").on_press(Message::TimeshiftSeekForward))
                        .push(widget::button::text("⏮").on_press(Message::TimeshiftGoStart))
                        .push(widget::button::text("●").on_press(Message::TimeshiftGoLive));
                }
                left = left
                    .push(widget::button::text(if self.playback_paused { "▶  Play" } else { "Ⅱ  Pause" })
                        .on_press(Message::TogglePlaybackPause))
                    .push(widget::button::text(if self.recording_active { "■  Stop recording" } else { "●  Record" })
                    .on_press(if self.recording_active { Message::StopRecording } else { Message::StartRecording }))
                    .push(widget::button::text("Stop").on_press(Message::StopPlayback))
                    .push(widget::button::text("−").on_press(Message::VolumeDown))
                    .push(widget::button::text(if self.muted { "Unmute" } else { "Mute" }).on_press(Message::ToggleMute))
                    .push(widget::button::text("+").on_press(Message::VolumeUp))
                    .spacing(8);
                    let left = if self.teletext_enabled && !self.teletext_visible {
                        left.push(widget::button::text("Teletext").on_press(Message::ToggleTeletext))
                    } else { left };
                    let left = if let Some(status) = self.timeshift_status_text() {
                        left.push(widget::text::caption(status))
                    } else { left };
                let left = left.align_y(Alignment::Center);
                let has_quality = selected_channel
                    .is_some_and(|channel| channel.hd_url.is_some() && channel.sd_url.is_some());
                let mut right = widget::row::with_capacity(3)
                    .push(widget::button::text(if self.programme_info_visible { "Info on" } else { "Info" })
                        .on_press(Message::ToggleProgrammeInfo));
                if has_quality {
                    right = right.push(widget::button::text(if self.prefer_hd { "HD" } else { "SD" })
                        .on_press(Message::ToggleChannelQuality));
                }
                right = right
                    .push(widget::button::text("Exit fullscreen")
                        .on_press(Message::ExitFullscreen)).spacing(8);
                let controls = widget::row::with_capacity(3)
                    .push(left)
                    .push(cosmic::iced::widget::Space::new().width(Length::Fill))
                    .push(right)
                    .spacing(8)
                    .align_y(Alignment::Center);
                let mut playbar = widget::column::with_capacity(3)
                    .push(programme_bar)
                    .push(controls);
                if self.teletext_enabled && self.teletext_visible {
                    playbar = playbar.push(self.teletext_navigation_controls());
                }
                let playbar = playbar.padding([10, 14]).spacing(8);
                let overlay: Element<'_, Message> = widget::container(playbar)
                    .width(Length::Fill)
                    .style(|_| widget::container::Style::default()
                        .background(glass_background(0.68))
                        .border(cosmic::iced::Border {
                            color: cosmic::iced::Color::from_rgba(1.0, 1.0, 1.0, 0.22),
                            width: 1.0,
                            radius: 0.0.into(),
                        }))
                    .into();
                let overlay: Element<'_, Message> = widget::container(overlay)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .align_y(Alignment::End)
                    .padding(24)
                    .into();
                fullscreen = fullscreen.push(overlay);
            }
            if self.fullscreen_infobar_visible
                && self.programme_info_visible
                && self.video_frame.is_some()
                && self.last_video_frame_at.is_some_and(|at| at.elapsed() < Duration::from_secs(3))
            {
                // Hide programme overlays while buffering/reconnecting, but keep
                // the selected channel's EPG information in the header.
                // Keep the information panel at its natural content height.
                let overlay: Element<'_, Message> = widget::container(
                    self.programme_info_overlay()
                )
                .width(Length::Fill)
                .height(Length::Fill)
                .align_y(Alignment::End)
                .into();
                fullscreen = fullscreen.push(overlay);
            }
            return fullscreen.into();
        }
        // Main application navigation uses the native COSMIC tab bar.
        let mut toolbar = widget::row::with_capacity(4)
            .push(widget::text::title3("FRITZ! TV"));
        let channel_filter_toggle = widget::button::text(
            if self.favorites_only { "★ Favourites" } else { "☆ Favourites" }
        )
        .on_press(Message::ToggleFavoritesOnly);
        toolbar = toolbar.push(
            widget::container(channel_filter_toggle)
                .padding(0)
                .center_y(Length::Fill)
        );
        let page_tabs = widget::tab_bar::horizontal(&self.page_tab_model)
            .button_height(36)
            .button_spacing(4)
            .on_activate(Message::ActivatePageTab)
            .width(Length::Fill);
        toolbar = toolbar
            .push(widget::container(page_tabs).width(Length::Fill))
            .spacing(10)
            .align_y(Alignment::Center);
        // Keep navigation at the tab controls' natural height; never let
        // the full-height workspace stretch the strip vertically.
        let toolbar: Element<'_, Message> = widget::container(
            toolbar.height(Length::Fixed(36.0)).align_y(Alignment::Center)
        )
        .width(Length::Fill)
        .height(Length::Fixed(36.0))
        .align_y(Alignment::Start)
        .into();
        let playbar: Option<Element<'_, Message>> = if self.playback_active && self.selected_channel_page == Some(Page::Tv) {
            let has_quality = self.selected_channel.and_then(|index| self.tv_channels.get(index))
                .is_some_and(|channel| channel.hd_url.is_some() && channel.sd_url.is_some());
            let now = chrono::Utc::now().timestamp();
            let playback_time = self.timeshift_playback_timestamp(now);
            let selected_channel = self.selected_channel.and_then(|index| self.tv_channels.get(index));
            let current_show = selected_channel.and_then(|channel| {
                self.programme_candidates(channel).into_iter()
                    .filter_map(|index| self.programmes.get(index))
                    .filter(|programme| programme_matches_channel(programme, channel) && programme.contains(playback_time))
                    .max_by_key(|programme| {
                        let description = programme.description.as_deref().unwrap_or_default().trim();
                        let subtitle = programme.subtitle.as_deref().unwrap_or_default().trim();
                        (description.len(), subtitle.len())
                    })
            });
            let duration_label = |seconds: i64| {
                let seconds = seconds.max(0);
                let hours = seconds / 3600;
                let minutes = (seconds % 3600) / 60;
                let secs = seconds % 60;
                if hours > 0 { format!("{hours}:{minutes:02}:{secs:02}") }
                else { format!("{minutes}:{secs:02}") }
            };
            let clock = |timestamp: i64| {
                chrono::DateTime::from_timestamp(timestamp, 0)
                    .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                    .unwrap_or_else(|| "--:--".into())
            };
            let next_show = selected_channel.and_then(|channel| {
                self.programme_candidates(channel).into_iter()
                    .filter_map(|index| self.programmes.get(index))
                    .filter(|programme| programme_matches_channel(programme, channel) && programme.start >= playback_time)
                    .min_by_key(|programme| programme.start)
            });
            let mut programme_bar = widget::column::with_capacity(4).spacing(4);
            if let Some(programme) = current_show {
                let duration = programme.duration_seconds().max(1);
                let elapsed = playback_time.saturating_sub(programme.start).clamp(0, duration);
                let remaining = programme.end.saturating_sub(playback_time).max(0);
                let progress = (elapsed as f32 / duration as f32).clamp(0.0, 1.0);
                let accent: cosmic::iced::Color = cosmic::theme::active().cosmic().accent_color().into();
                let elapsed_label = if progress >= 0.12 {
                    widget::text::caption(duration_label(elapsed))
                        .class(cosmic::theme::Text::from(contrasting_text_color(accent)))
                } else {
                    widget::text::caption("")
                };
                let remaining_label = if progress < 1.0 {
                    widget::text::caption(format!("−{}", duration_label(remaining)))
                        .class(cosmic::theme::Text::from(contrasting_text_color(
                            cosmic::iced::Color::from_rgb(0.08, 0.10, 0.12)
                        )))
                } else {
                    widget::text::caption("")
                };
                let elapsed_width = if progress >= 1.0 {
                    Length::Fill
                } else {
                    Length::FillPortion((progress * 10_000.0).round().clamp(1.0, 9_999.0) as u16)
                };
                let remaining_width = if progress < 1.0 {
                    Length::FillPortion(((1.0 - progress) * 10_000.0).round().clamp(1.0, 10_000.0) as u16)
                } else {
                    Length::Shrink
                };
                let time_labels = widget::row::with_capacity(2)
                    .push(widget::container(elapsed_label)
                        .width(elapsed_width)
                        .align_x(Alignment::End)
                        .padding([0, 6]))
                    .push(widget::container(remaining_label)
                        .width(remaining_width)
                        .align_x(Alignment::End)
                        .padding([0, 6]))
                    .align_y(Alignment::Center)
                    .width(Length::Fill)
                    .height(Length::Fixed(22.0));
                let progress_with_times = widget::container(cosmic::iced::widget::Stack::new()
                    .push(widget::container(
                        widget::row::with_capacity(2)
                                .push(widget::container(cosmic::iced::widget::Space::new())
                                    .width(Length::FillPortion((progress * 10_000.0).round().clamp(1.0, 10_000.0) as u16))
                                    .height(Length::Fill)
                                    .style(move |_| widget::container::Style::default()
                                        .background(cosmic::iced::Background::Color(accent))))
                                .push(widget::container(cosmic::iced::widget::Space::new())
                                    .width(if progress < 1.0 {
                                        Length::FillPortion(((1.0 - progress) * 10_000.0).round().clamp(1.0, 10_000.0) as u16)
                                    } else {
                                        Length::Shrink
                                    })
                                    .height(Length::Fill)
                                    .style(|_| widget::container::Style::default()
                                        .background(cosmic::iced::Background::Color(
                                            cosmic::iced::Color::from_rgba(0.08, 0.10, 0.12, 0.42)
                                        ))))
                                .height(Length::Fill)
                    ).width(Length::Fill).height(Length::Fixed(22.0)))
                    .push(widget::container(time_labels)
                        .width(Length::Fill)
                        .height(Length::Fixed(22.0))))
                    .width(Length::Fill)
                    .height(Length::Fixed(22.0))
                    .style(|_| widget::container::Style::default()
                        .background(cosmic::iced::Background::Color(
                            cosmic::iced::Color::from_rgba(0.08, 0.10, 0.12, 0.42)
                        ))
                        .border(cosmic::iced::Border {
                            color: cosmic::iced::Color::from_rgba(1.0, 1.0, 1.0, 0.18),
                            width: 1.0,
                            radius: 0.0.into(),
                        }));
                programme_bar = programme_bar
                    .push(widget::text::body(&programme.title))
                    .push(progress_with_times)
                    .push(widget::row::with_capacity(2)
                        .push(widget::text::caption(format!(
                            "Started {} · Ends {}",
                            clock(programme.start), clock(programme.end)
                        )))
                        .push(cosmic::iced::widget::Space::new().width(Length::Fill))
                        .push(widget::text::caption(next_show.map(|next| format!(
                            "Next: {} · starts {}",
                            next.title, clock(next.start)
                        )).unwrap_or_else(|| "Next: unavailable".into())))
                        .align_y(Alignment::Center));
            } else {
                let idle_progress = cosmic::iced::widget::Stack::new()
                    .push(widget::container(cosmic::iced::widget::progress_bar(0.0..=1.0, 0.0))
                        .width(Length::Fill).height(Length::Fixed(22.0)))
                    .push(widget::container(widget::text::caption("LIVE · programme timing unavailable"))
                        .width(Length::Fill).height(Length::Fixed(22.0))
                        .center_x(Length::Fill).center_y(Length::Fill))
                    .width(Length::Fill).height(Length::Fixed(22.0));
                programme_bar = programme_bar
                    .push(widget::text::body(selected_channel.map(|channel| channel.name.as_str()).unwrap_or("Live TV")))
                    .push(idle_progress);
                if let Some(next) = next_show {
                    programme_bar = programme_bar.push(widget::text::caption(format!(
                        "Next: {} · starts {}", next.title, clock(next.start)
                    )));
                }
            }
            let timeshift_active = self.timeshift_cursor.lock()
                .map(|cursor| cursor.is_some()).unwrap_or(false);
            let mut left = widget::row::with_capacity(9);
            if timeshift_active {
                left = left
                    .push(widget::button::text("⏪").on_press(Message::TimeshiftSeekBackward))
                    .push(widget::button::text("⏩").on_press(Message::TimeshiftSeekForward))
                    .push(widget::button::text("⏮").on_press(Message::TimeshiftGoStart))
                        .push(widget::button::text("●").on_press(Message::TimeshiftGoLive));
            }
            left = left
                .push(widget::button::text(if self.playback_paused { "▶  Play" } else { "Ⅱ  Pause" })
                    .on_press(Message::TogglePlaybackPause))
                .push(widget::button::text(if self.recording_active { "■  Stop recording" } else { "●  Record" })
                    .on_press(if self.recording_active { Message::StopRecording } else { Message::StartRecording }))
                .push(widget::button::text("Stop").on_press(Message::StopPlayback))
                .push(widget::button::text("−").on_press(Message::VolumeDown))
                .push(widget::button::text(if self.muted { "Unmute" } else { "Mute" }).on_press(Message::ToggleMute))
                .push(widget::button::text("+").on_press(Message::VolumeUp))
                .spacing(8);
                let left = if self.teletext_enabled && !self.teletext_visible {
                    left.push(widget::button::text("Teletext").on_press(Message::ToggleTeletext))
                } else { left };
                let left = if let Some(status) = self.timeshift_status_text() {
                    left.push(widget::text::caption(status))
                } else { left };
            let left = left.align_y(Alignment::Center);
            let mut right = widget::row::with_capacity(3)
                .push(widget::button::text(if self.programme_info_visible { "Info on" } else { "Info" })
                    .on_press(Message::ToggleProgrammeInfo));
            if has_quality {
                right = right.push(widget::button::text(if self.prefer_hd { "HD" } else { "SD" })
                    .on_press(Message::ToggleChannelQuality));
            }
            right = right
                .push(widget::button::text("⛶  Fullscreen").on_press(Message::EnterFullscreen)).spacing(8);
            let controls = widget::row::with_capacity(3)
                .push(left)
                .push(cosmic::iced::widget::Space::new().width(Length::Fill))
                .push(right)
                .spacing(8)
                .align_y(Alignment::Center);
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
                    widget::container(widget::text::title3("TV"))
                        .width(Length::Fixed(64.0))
                        .height(Length::Fixed(64.0))
                        .center_x(Length::Fill)
                        .center_y(Length::Fill)
                        .into()
                });
            let programme_section = widget::row::with_capacity(2)
                .push(channel_logo)
                .push(widget::container(programme_bar).width(Length::Fill))
                .spacing(12)
                .align_y(Alignment::Center);
            let mut playbar = widget::column::with_capacity(3)
                .push(programme_section)
                .push(controls);
            if self.teletext_enabled && self.teletext_visible {
                playbar = playbar.push(self.teletext_navigation_controls());
            }
            let playbar = playbar.padding([8, 12]).spacing(8);
            Some(widget::container(playbar)
                .width(Length::Fill)
                .style(|_| widget::container::Style::default()
                    .background(glass_background(0.68))
                    .border(cosmic::iced::Border {
                        color: cosmic::iced::Color::from_rgba(1.0, 1.0, 1.0, 0.22),
                        width: 1.0,
                        radius: 0.0.into(),
                    }))
                .into())
        } else { None };
        // Respect the visibility preference everywhere, including while the
        // temporary programme-info overlay is active.
        let status: Option<Element<'_, Message>> = if self.status_bar_visible {
            let buffer_state = if !self.playback_active { "Stopped" }
                else if self.playback_paused { "Paused" }
                else if self.last_video_frame_at.is_some_and(|at| at.elapsed() >= Duration::from_secs(3)) { "Rebuffering" }
                else if self.video_frame.is_none() { "Buffering" }
                else { "Live" };
            let active_player = self.player.as_ref();
            let stats = active_player.and_then(Player::playback_stats);
            let buffer_detail = self.timeshift_buffer_status_text()
                .or_else(|| stats.as_ref().map(format_playback_buffer))
                .unwrap_or_else(|| "Buffer: unavailable".to_owned());
            let frame_detail = stats.as_ref().map(format_playback_frame_stats)
                .unwrap_or_else(|| "Frames: waiting for decoded video".to_owned());
            let status_text = self.status.clone();
            let bitrate = self.playback_bitrate.clone().unwrap_or_else(|| "Unavailable".to_owned());
            let buffer_state = buffer_state.to_owned();
            let buffer_detail = buffer_detail;
            let frame_detail = frame_detail;
            let frame = self.buffering_animation_frame;
            let pip_active = self.pip_channel.is_some();
            Some(widget::container(widget::responsive(move |size| {
                status_row(
                    &status_text, &buffer_state, frame, &bitrate,
                    &buffer_detail, &frame_detail, size.width, pip_active,
                )
            }))
                .height(Length::Shrink)
                .padding([6, 12])
                .width(Length::Fill).into())
        } else { None };

        let content: Element<'_, Message> = if self.page == Page::Guide {
            // The guide is a full-height glass layer over the already-running
            // TV frame. Reuse the current renderer output: opening EPG must not
            // create, pause, retune or otherwise disturb the playback pipeline.
            let video: Element<'_, Message> = if self.playback_active
                && self.selected_channel_page == Some(Page::Tv)
            {
                if let Some(frame) = &self.video_frame {
                    video_shader_view(frame, true, self.video_edge_crop_px)
                } else {
                    widget::container(cosmic::iced::widget::Space::new())
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .style(|_| widget::container::Style::default()
                            .background(cosmic::iced::Background::Color(
                                cosmic::iced::Color::from_rgba(0.10, 0.12, 0.15, 0.48)
                            )))
                        .into()
                }
            } else {
                widget::container(cosmic::iced::widget::Space::new())
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .style(|_| widget::container::Style::default()
                        .background(cosmic::iced::Background::Color(
                            cosmic::iced::Color::from_rgba(0.10, 0.12, 0.15, 0.48)
                        )))
                    .into()
            };
            let guide_panel = widget::container(self.guide_page())
                .width(Length::Fill)
                .height(Length::Fill)
                .padding(0)
                .style(|_| widget::container::Style::default()
                    .background(cosmic::iced::Background::Color(
                        cosmic::iced::Color::from_rgba(0.12, 0.15, 0.19, 0.58)
                    )));
            let guide_layer = cosmic::iced::widget::Stack::new()
                .push(video)
                .push(guide_panel)
                .width(Length::Fill)
                .height(Length::Fill);
            widget::column::with_capacity(2)
                .push(toolbar)
                .push(guide_layer)
                .spacing(0)
                .height(Length::Fill)
                .into()
        } else if self.page == Page::Tv && !self.recording_playback_active {
            self.channel_page(&self.tv_channels, toolbar, playbar, status)
        } else {
            // Content tabs use the same full-height glass overlay as the Guide.
            // Keep the existing decoded frame behind the UI; never create,
            // pause, retune or restart a playback session when changing tabs.
            let main: Element<'_, Message> = match self.page {
                Page::Tv => self.recordings_page(),
                Page::Guide => self.guide_page(),
                Page::Recordings => self.recordings_page(),
                Page::Settings => self.settings_page(),
                Page::Log => self.log_page(),
            };
            let content = widget::container(main)
                .width(Length::Fill)
                .height(Length::Fill)
                .padding(0)
                .align_y(Alignment::Start)
                .style(|_| widget::container::Style::default()
                    .background(cosmic::iced::Background::Color(
                        cosmic::iced::Color::from_rgba(0.12, 0.15, 0.19, 0.58)
                    )));
            let has_live_video = self.playback_active
                && (self.selected_channel_page == Some(Page::Tv) || self.recording_playback_active);
            let live_video: Element<'_, Message> = if has_live_video {
                if let Some(frame) = &self.video_frame {
                    video_shader_view(frame, true, self.video_edge_crop_px)
                } else {
                    widget::container(cosmic::iced::widget::Space::new())
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .style(|_| widget::container::Style::default()
                            .background(cosmic::iced::Background::Color(
                                cosmic::iced::Color::from_rgba(0.10, 0.12, 0.15, 0.48)
                            )))
                        .into()
                }
            } else {
                widget::container(cosmic::iced::widget::Space::new())
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .style(|_| widget::container::Style::default()
                        .background(cosmic::iced::Background::Color(
                            cosmic::iced::Color::from_rgba(0.10, 0.12, 0.15, 0.48)
                        )))
                    .into()
            };
            let workspace = cosmic::iced::widget::Stack::new()
                .push(live_video)
                .push(content)
                .width(Length::Fill)
                .height(Length::Fill);
            // Navigation remains above the adaptive workspace in every section.
            let right = widget::column::with_capacity(2)
                .push(toolbar)
                .push(workspace)
                .spacing(0)
                .align_x(Alignment::Start)
                .height(Length::Fill);
            widget::row::with_capacity(2)
                .push(widget::container(self.channel_list(&self.tv_channels, Page::Tv))
                    .width(Length::Fixed(196.0))
                    .height(Length::Fill))
                .push(widget::container(right)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .padding([0, 0, 0, 12]))
                .spacing(0)
                .height(Length::Fill)
                .into()
        };
        let content: Element<'_, Message> = widget::container(content)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_y(Alignment::Start)
            .into();
        widget::container(content)
            .padding(0)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_y(Alignment::Start)
            .into()
    }

    fn subscription(&self) -> Subscription<Self::Message> {
        let mut subscriptions = vec![
            cosmic::iced::time::every(Duration::from_secs(30)).map(|_| Message::ReminderTick),
            cosmic::iced::time::every(Duration::from_secs(1)).map(|_| Message::RecordingSchedulerTick),
            cosmic::iced::time::every(Duration::from_secs(5)).map(|_| Message::EpgTick),
            cosmic::iced::keyboard::listen().filter_map(keyboard_shortcut),
        ];
        if self.playback_active && self.selected_channel_page == Some(Page::Tv) {
            subscriptions.push(cosmic::iced::event::listen_with(|event, _status, _window| {
                match event {
                    cosmic::iced::Event::Mouse(
                        cosmic::iced::mouse::Event::CursorMoved { .. }
                        | cosmic::iced::mouse::Event::ButtonPressed(_)
                        | cosmic::iced::mouse::Event::WheelScrolled { .. }
                    ) => Some(Message::FullscreenActivity),
                    cosmic::iced::Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed { .. }) => {
                        Some(Message::FullscreenActivity)
                    }
                    _ => None,
                }
            }));
            subscriptions.push(cosmic::iced::time::every(Duration::from_millis(250))
                .map(|_| Message::FullscreenIdleTick));
        }
        if self.fritzbox_discovery_active {
            subscriptions.push(cosmic::iced::time::every(Duration::from_millis(250))
                .map(|_| Message::FritzBoxDiscoveryTick));
        }
        if self.logo_download_active {
            subscriptions.push(cosmic::iced::time::every(Duration::from_millis(250))
                .map(|_| Message::ChannelLogoProgressTick));
        }
        // Time long right-clicks even when no stream is playing.
        if self.favorite_right_press.is_some() || self.favorite_feedback.is_some() {
            subscriptions.push(cosmic::iced::time::every(Duration::from_millis(50))
                .map(|_| Message::FrameTick));
        }
        if self.playback_active || self.recording_active {
            // Recording completion must be observed even after live playback is stopped.
            // Video remains on its decoded frame cadence only while it is actually playing.
            let active_player = self.player.as_ref();
            // The live picture remains visible above every non-TV workspace
            // while a TV channel is playing. Keep its frame handoff on the
            // decoded cadence there too; a one-second timer made those
            // workspaces display only occasional still frames.
            let video_visible = self.playback_active
                && (self.selected_channel_page == Some(Page::Tv) || self.recording_playback_active);
            let frame_interval = if !video_visible {
                Duration::from_secs(1)
            } else { active_player
                .and_then(Player::latest_frame)
                .filter(|frame| frame.fps_n > 0 && frame.fps_d > 0)
                .map(|frame| Duration::from_nanos(
                    (1_000_000_000u64.saturating_mul(frame.fps_d as u64) / frame.fps_n as u64)
                        .clamp(10_000_000, 100_000_000)
                ))
                .unwrap_or(Duration::from_millis(40)) };
            subscriptions.push(cosmic::iced::time::every(frame_interval).map(|_| Message::FrameTick));
        }
        Subscription::batch(subscriptions)
    }

    fn update(&mut self, message: Message) -> Task<cosmic::Action<Message>> {
        let previous_status = self.status.clone();
        match message {
            Message::CopyStatus => {
                return cosmic::iced::clipboard::write(self.status.clone())
                    .map(|_: ()| cosmic::Action::App(Message::Noop));
            }
            Message::CopyLog => {
                let contents = self.log_entries.join("\n");
                return cosmic::iced::clipboard::write(contents)
                    .map(|_: ()| cosmic::Action::App(Message::Noop));
            }
            Message::Noop => {}
            Message::FullscreenActivity => {
                if self.playback_active && self.selected_channel_page == Some(Page::Tv) {
                    self.fullscreen_infobar_visible = true;
                    self.fullscreen_infobar_until = Some(Instant::now() + Duration::from_secs(5));
                }
            }
            Message::FullscreenIdleTick => {
                if self.playback_active
                    && self.selected_channel_page == Some(Page::Tv)
                    && self.fullscreen_infobar_until.is_some_and(|deadline| Instant::now() >= deadline)
                {
                    self.fullscreen_infobar_visible = false;
                    self.fullscreen_infobar_until = None;
                }
            }
            Message::EnterFullscreen => {
                if !self.fullscreen_video {
                    self.programme_info_sidecar.store(false, Ordering::Release);
                    self.fullscreen_video = true;
                    self.fullscreen_infobar_visible = true;
                    self.fullscreen_infobar_until = Some(Instant::now() + Duration::from_secs(5));
                    if let Some(id) = self.core.main_window_id() {
                        return Task::batch([
                            cosmic::iced::window::set_mode(id, cosmic::iced::window::Mode::Fullscreen)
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
                            cosmic::iced::window::set_mode(id, cosmic::iced::window::Mode::Windowed)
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
            Message::StartPip(index) => {
                if !self.playback_active || self.selected_channel_page != Some(Page::Tv) {
                    self.status = "Start the main TV channel before opening PiP.".into();
                    return Task::none();
                }
                if self.selected_channel == Some(index) {
                    self.status = "PiP needs a different channel from the main picture.".into();
                    return Task::none();
                }
                if let Some(stop) = self.pip_stop.take() { let _ = stop.send(()); }
                self.pip_task.take();
                self.pip_player.take();
                self.pip_frame = None;
                self.pip_channel = None;
                self.pip_error = None;
                let Some(mut channel) = self.tv_channels.get(index).cloned() else { return Task::none(); };
                if self.prefer_hd { if let Some(url) = &channel.hd_url { channel.url = url.clone(); } }
                else if let Some(url) = &channel.sd_url { channel.url = url.clone(); }
                let parsed = Url::parse(&channel.url).ok();
                let params = parsed.as_ref().map(DvbCParams::from_satip_url).transpose();
                match (params, Player::new()) {
                    (Ok(Some(Some(params))), Ok(mut pip_player)) => {
                        let buffer_ms = self.network_buffer_ms.parse::<u32>().ok()
                            .filter(|ms| (200..=5_000).contains(ms)).unwrap_or(900);
                        pip_player.set_deinterlacing(&self.deinterlace_mode, &self.deinterlace_method);
                        pip_player.set_deinterlace_field_order(&self.deinterlace_field_order);
                        match pip_player.start_mpeg_ts(buffer_ms) {
                            Ok(input) => {
                                pip_player.set_volume(0.0);
                                pip_player.set_muted(true);
                                let host = parsed.as_ref().and_then(Url::host_str).unwrap_or_default().to_owned();
                                let port = parsed.as_ref().and_then(Url::port).unwrap_or(554);
                                let (stop_sender, stop_receiver) = oneshot::channel();
                                let pip_progress = Arc::new(Mutex::new(None));
                                let pip_bitrate = Arc::new(Mutex::new(None));
                                let pip_activity = Arc::new(Mutex::new(None));
                                let pip_quality = Arc::new(Mutex::new(None));
                                let pip_ready = Arc::new(AtomicBool::new(false));
                                let pip_generation = Arc::new(AtomicU64::new(1));
                                let pip_error = Arc::new(Mutex::new(None));
                                self.pip_error = Some(pip_error.clone());
                                let names: HashMap<String, String> = self.tv_channels.iter()
                                    .map(|entry| (normalize_epg_channel_name(&entry.name), entry.name.clone())).collect();
                                let eit_queue = self.eit_queue.clone();
                                let satip_log = self.satip_log.clone();
                                let tuner_pools = self.tuner_pools.clone();
                                let cursor = Arc::new(Mutex::new(None));
                                self.pip_task = Some(tokio::spawn(async move {
                                    let result = run_satip_stream(host, port, params, input, stop_receiver,
                                        names, eit_queue, pip_progress, pip_bitrate, satip_log, tuner_pools,
                                        pip_quality, pip_activity, pip_ready, pip_generation, 1, true,
                                        None, None, cursor, Arc::new(AtomicBool::new(false))).await;
                                    if let Err(error) = result {
                                        if let Ok(mut slot) = pip_error.lock() { *slot = Some(error); }
                                    }
                                }));
                                self.pip_stop = Some(stop_sender);
                                self.pip_player = Some(pip_player);
                                self.pip_channel = Some(index);
                                self.status = format!("Opening PiP: {}…", channel.name);
                            }
                            Err(error) => self.status = format!("Could not start PiP playback: {error}"),
                        }
                    }
                    (Ok(Some(None)), Ok(_)) => self.status = "PiP supports SAT>IP channels only.".into(),
                    (Err(error), _) => self.status = format!("Invalid PiP channel: {error}"),
                    (_, Err(error)) => self.status = format!("Could not create PiP player: {error}"),
                    _ => self.status = "PiP channel is not a SAT>IP stream.".into(),
                }
            }
            Message::StopPip => {
                if let Some(stop) = self.pip_stop.take() { let _ = stop.send(()); }
                self.pip_task.take();
                self.pip_player.take();
                self.pip_channel = None;
                self.pip_frame = None;
                self.pip_error = None;
                self.status = "PiP closed; main channel continues.".into();
            }
            Message::TimeshiftSeekBackward => self.seek_timeshift(-30),
            Message::TimeshiftSeekForward => self.seek_timeshift(30),
            Message::TimeshiftGoStart => self.seek_timeshift_start(),
            Message::TimeshiftGoLive => self.seek_timeshift_live(),
            Message::TogglePlaybackPause => {
                if self.playback_active {
                    self.playback_paused = !self.playback_paused;
                    let pause_result = self.player.as_ref().map(|player| player.set_paused(self.playback_paused));
                    if let Some(Err(error)) = pause_result {
                        self.status = format!("Playback pause failed: {error}");
                        self.playback_paused = !self.playback_paused;
                    } else {
                        if self.recording_playback_active {
                            self.recording_reader_paused.store(self.playback_paused, Ordering::Release);
                        }
                        self.status = if self.playback_paused {
                            if self.recording_playback_active {
                                "Recording playback paused; capture continues independently.".into()
                            } else {
                                "Playback paused; SAT>IP capture continues into the disk timeshift ring.".into()
                            }
                        } else {
                            if self.recording_playback_active { "Recording playback resumed.".into() }
                            else { "Timeshift playback resumed.".into() }
                        };
                    }
                }
            }
            Message::ToggleChannelQuality => {
                if let Some(index) = self.selected_channel {
                    let channels = &self.tv_channels;
                    if channels.get(index).is_some_and(|channel| channel.hd_url.is_some() && channel.sd_url.is_some()) {
                        self.prefer_hd = !self.prefer_hd;
                        self.status = format!("Switching to {} quality…", if self.prefer_hd { "HD" } else { "SD" });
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
                let visible: Vec<usize> = channels.iter().enumerate()
                    .filter(|(_, channel)| !self.favorites_only || self.favorite_urls.contains(&channel.url))
                    .map(|(index, _)| index)
                    .collect();
                if !visible.is_empty() {
                    let current = if self.selected_channel_page == Some(page) { self.selected_channel } else { None };
                    let position = current.and_then(|index| visible.iter().position(|visible_index| *visible_index == index));
                    let next_position = position.map_or_else(
                        || if delta < 0 { visible.len() - 1 } else { 0 },
                        |position| (position as i32 + delta).rem_euclid(visible.len() as i32) as usize,
                    );
                    return self.update(Message::SelectChannel(visible[next_position]));
                }
            }
            Message::ChannelFirst => {
                let page = Page::Tv;
                self.page = page;
                let channels = &self.tv_channels;
                if let Some(index) = channels.iter().position(|channel| !self.favorites_only || self.favorite_urls.contains(&channel.url)) {
                    return self.update(Message::SelectChannel(index));
                }
            }
            Message::ChannelLast => {
                let page = Page::Tv;
                self.page = page;
                let channels = &self.tv_channels;
                if let Some(index) = channels.iter().rposition(|channel| !self.favorites_only || self.favorite_urls.contains(&channel.url)) {
                    return self.update(Message::SelectChannel(index));
                }
            }
            Message::TeletextImagePrepared(sequence, handle) => {
                if self.teletext_upload_generation == sequence && self.pending_teletext_frame.is_some() {
                    if let Some(handle) = handle {
                        return iced_runtime::image::allocate(handle).map(move |result| {
                            cosmic::Action::App(Message::TeletextImageAllocated(sequence, result.ok()))
                        });
                    }
                    self.pending_teletext_frame = None;
                }
            }
            Message::TeletextImageAllocated(sequence, allocation) => {
                if self.teletext_upload_generation == sequence && self.pending_teletext_frame.is_some() {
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
                    self.status = format!("Could not save watched-recording cleanup preference: {error}");
                } else {
                    self.status = if enabled { "Watched-recording cleanup preference saved; automatic deletion is not active yet.".into() }
                        else { "Automatic deletion of watched recordings is disabled.".into() };
                }
            }
            Message::SetAutoDeleteOlder(enabled) => {
                self.auto_delete_older = enabled;
                if let Err(error) = save_bool_preference("auto-delete-older", enabled) {
                    self.status = format!("Could not save recording retention preference: {error}");
                } else {
                    self.status = if enabled { format!("Age-based cleanup preference saved ({} days); automatic deletion is not active yet.", self.recording_retention_days) }
                        else { "Age-based automatic recording deletion is disabled.".into() };
                }
            }
            Message::RecordingRetentionDaysChanged(value) => {
                if value.is_empty() || value.chars().all(|character| character.is_ascii_digit()) {
                    self.recording_retention_days = value.clone();
                    if let Ok(days) = value.parse::<u32>() {
                        if (1..=3650).contains(&days) {
                            if let Err(error) = save_recording_retention_days(days) {
                                self.status = format!("Could not save recording retention period: {error}");
                            }
                        }
                    }
                }
            }
            Message::RecordingBitrateChanged(value) => {
                if value.is_empty() || value.chars().all(|character| character.is_ascii_digit() || character == '.') {
                    self.recording_bitrate_mbps = value.clone();
                    if let Ok(rate) = value.parse::<f64>() {
                        if (0.5..=100.0).contains(&rate) {
                            if let Err(error) = save_recording_bitrate_mbps(rate) {
                                self.status = format!("Could not save estimated recording bitrate: {error}");
                            }
                        }
                    }
                }
            }
            Message::SetKeepRecordingsForever(enabled) => {
                self.keep_recordings_forever = enabled;
                if let Err(error) = save_bool_preference("keep-recordings-forever", enabled) {
                    self.status = format!("Could not save recording-list retention preference: {error}");
                } else {
                    self.status = if enabled {
                        "Completed recording files remain on disk until manually deleted.".into()
                    } else {
                        format!("The {}-day list-retention preference is saved; file cleanup is not active yet.", self.recording_list_retention_days)
                    };
                }
            }
            Message::RecordingListRetentionDaysChanged(value) => {
                if value.is_empty() || value.chars().all(|character| character.is_ascii_digit()) {
                    self.recording_list_retention_days = value.clone();
                    if let Ok(days) = value.parse::<u32>() {
                        if (1..=3650).contains(&days) {
                            if let Err(error) = save_recording_list_retention_days(days) {
                                self.status = format!("Could not save recordings-list retention period: {error}");
                            }
                        }
                    }
                }
            }
            Message::NetworkBufferChanged(value) => {
                if value.is_empty() || value.chars().all(|character| character.is_ascii_digit()) {
                    self.network_buffer_ms = value.clone();
                    if let Ok(milliseconds) = value.parse::<u32>() {
                        if (200..=5_000).contains(&milliseconds) {
                            if let Err(error) = save_network_buffer_ms(milliseconds) {
                                self.status = format!("Could not save network buffer: {error}");
                            } else {
                                self.status = format!("RTP jitter delay set to {milliseconds} ms; it will apply on the next channel tune.");
                            }
                        }
                    }
                }
            }
            Message::DeinterlaceModeChanged(value) => {
                if ["auto", "interlaced", "disabled", "auto-strict"].contains(&value.as_str()) {
                    self.deinterlace_mode = value.clone();
                    match save_deinterlace_mode(&value) {
                        Ok(()) => self.status = "Deinterlacing mode saved; it will apply on the next channel tune.".into(),
                        Err(error) => self.status = format!("Could not save deinterlacing mode: {error}"),
                    }
                }
            }
            Message::DeinterlaceMethodChanged(value) => {
                if ["yadif", "tomsmocomp", "greedyh", "greedyl", "linear", "scalerbob"].contains(&value.as_str()) {
                    self.deinterlace_method = value.clone();
                    match save_deinterlace_method(&value) {
                        Ok(()) => self.status = "Deinterlacing method saved; it will apply on the next channel tune.".into(),
                        Err(error) => self.status = format!("Could not save deinterlacing method: {error}"),
                    }
                }
            }
            Message::DeinterlaceFieldOrderChanged(value) => {
                if ["auto", "tff", "bff"].contains(&value.as_str()) {
                    self.deinterlace_field_order = value.clone();
                    match save_deinterlace_field_order(&value) {
                        Ok(()) => self.status = "Field order saved; it will apply on the next channel tune.".into(),
                        Err(error) => self.status = format!("Could not save field order: {error}"),
                    }
                }
            }
            Message::VideoEdgeCropChanged(value) => {
                if [0, 2, 4, 6, 8].contains(&value) {
                    self.video_edge_crop_px = value;
                    match save_video_edge_crop_px(value) {
                        Ok(()) => self.status = format!("Video edge crop set to {value} pixels per edge."),
                        Err(error) => self.status = format!("Could not save video edge crop: {error}"),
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
            Message::SetTimeshiftEnabled(enabled) => {
                self.timeshift_enabled = enabled;
            }
            Message::SetTimeshiftInMemory(enabled) => {
                self.timeshift_in_memory = enabled;
            }
            Message::ApplyTimeshiftSettings => {
                let capacity = self.timeshift_capacity_gib.parse::<u32>();
                let maximum_gib = if self.timeshift_in_memory { 8 } else { 16 };
                match capacity {
                    Ok(gib) if (1..=maximum_gib).contains(&gib) => {
                        let saved = (if self.timeshift_in_memory { Ok(()) } else { save_timeshift_directory(&self.timeshift_directory) })
                            .and_then(|_| save_timeshift_capacity_gib(gib))
                            .and_then(|_| save_timeshift_enabled(self.timeshift_enabled))
                            .and_then(|_| save_timeshift_in_memory(self.timeshift_in_memory));
                        match saved {
                            Err(error) => self.status = format!("Could not save timeshift storage settings: {error}"),
                            Ok(()) if self.playback_active => {
                                self.status = format!("Timeshift storage settings saved. They will be applied safely on the next channel tune.");
                            }
                            Ok(()) => {
                                if self.timeshift_enabled {
                                    match configure_timeshift_store(
                                        &mut self.timeshift_store,
                                        &self.timeshift_directory,
                                        &self.timeshift_capacity_gib,
                                        self.timeshift_in_memory,
                                    ) {
                                        Ok(()) => self.status = if self.timeshift_in_memory {
                                            format!("RAM-backed timeshift enabled (up to {gib} GiB in /dev/shm). It starts on the next channel tune.")
                                        } else {
                                            format!("Disk timeshift enabled at {} with a {} GiB circular limit. It starts on the next channel tune.", self.timeshift_directory, gib)
                                        },
                                        Err(error) => self.status = format!("Could not apply timeshift storage settings: {error}"),
                                    }
                                } else {
                                    self.timeshift_store = None;
                                    self.status = "Disk timeshift disabled. Live TV will no longer be continuously written to disk after the next channel tune.".into();
                                }
                            }
                        }
                    }
                    _ => self.status = format!("Timeshift capacity must be a whole number from 1 to {maximum_gib} GiB for the selected storage mode."),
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
                self.page_tab_model = build_page_tab_model(visible);
                if !visible && self.page == Page::Log {
                    self.page = Page::Settings;
                }
                let active_entity = {
                    self.page_tab_model.iter()
                        .find(|entity| self.page_tab_model.data::<Page>(*entity) == Some(&self.page))
                };
                if let Some(entity) = active_entity {
                    self.page_tab_model.activate(entity);
                }
                if let Err(error) = save_log_tab_visible(visible) {
                    self.status = format!("Could not save Log-tab preference: {error}");
                }
            }
            Message::ActivatePageTab(entity) => {
                let Some(page) = self.page_tab_model.data::<Page>(entity).copied() else { return Task::none(); };
                self.page_tab_model.activate(entity);
                return self.update(Message::SelectPage(page));
            }
            Message::GuideSelectChannel(index) => {
                let active_entity = {
                    self.page_tab_model.iter()
                        .find(|entity| self.page_tab_model.data::<Page>(*entity) == Some(&Page::Tv))
                };
                if let Some(entity) = active_entity {
                    self.page_tab_model.activate(entity);
                }
                self.page = Page::Tv;
                return self.update(Message::SelectChannel(index));
            }
            Message::SelectPage(page) => {
                let active_entity = {
                    self.page_tab_model.iter()
                        .find(|entity| self.page_tab_model.data::<Page>(*entity) == Some(&page))
                };
                if let Some(entity) = active_entity {
                    self.page_tab_model.activate(entity);
                }
                self.page = page;
            }
            Message::ToggleFavoritesOnly => {
                self.favorites_only = !self.favorites_only;
            }
            Message::StartChannelDrag(page, index) => {
                self.drag_source = Some((page, index));
                self.drag_target = Some((page, index));
            }
            Message::HoverChannelDrop(page, index) => {
                if self.drag_source.is_some_and(|(source_page, _)| source_page == page) {
                    self.drag_target = Some((page, index));
                }
            }
            Message::DropChannel(page, target) => {
                self.drag_target = None;
                if let Some((source_page, source)) = self.drag_source.take() {
                    if source_page == page {
                        if source == target {
                            self.page = page;
                            return Task::done(cosmic::Action::App(Message::SelectChannel(target)));
                        }
                        self.move_channel_to(page, source, target);
                    }
                }
            }
            Message::FavoriteRightPress(page, url) => {
                self.favorite_right_press = Some((page, url, Instant::now()));
            }
            Message::FavoriteRightRelease(page, url) => {
                if let Some((pressed_page, pressed_url, started)) = self.favorite_right_press.take() {
                    if pressed_page == page && pressed_url == url && started.elapsed() >= Duration::from_millis(550) {
                        self.toggle_favorite_url(&url);
                    }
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
                self.status = "Connecting to FRITZ!Box and downloading HD and SD channel lists…".into();
                self.record_status();
                return cosmic::task::future(async move {
                    Message::PlaylistLoaded(import_fritzbox_playlist(address, username, password, clear_existing).await)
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
                        self.timeshift_playback_active.store(false, Ordering::Release);
                        self.satip_generation.fetch_add(1, Ordering::AcqRel);
                        if let Some(stop) = self.satip_stop.take() { let _ = stop.send(()); }
                        if let Some(task) = self.epg_scan_task.take() { task.abort(); }
                        if let Some(player) = &mut self.player { let _ = player.stop(); }
                        self.tv_channels.clear();
                        self.selected_channel = None;
                        self.selected_channel_page = None;
                        self.playback_active = false;
                self.playback_paused = false;
                        self.video_frame = None;
                        self.teletext_frame = None;
                        self.teletext_image = None;
                        self.pending_teletext_frame = None;
                        self.teletext_upload_generation = self.teletext_upload_generation.wrapping_add(1);
                        self.teletext_visible = false;
                        self.programme_info_visible = false;
                        self.programme_info_until = None;
                        self.status = "All imported channel sources and channels have been cleared.".into();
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
                            self.status = format!("Saved FRITZ!Box SAT>IP server at {address}. Import its exported M3U channel list to add channels.");
                        }
                        Err(error) => self.status = format!("Could not save FRITZ!Box address: {error}"),
                    },
                    Err(error) => self.status = error,
                }
            }
            Message::DiscoverFritzBox => {
                self.fritzbox_discovery_active = true;
                if let Ok(mut progress) = self.fritzbox_discovery_progress.lock() {
                    *progress = Some("Preparing SSDP multicast discovery…".into());
                }
                self.status = "Searching the LAN for a FRITZ!Box SAT>IP server…".into();
                self.record_status();
                let progress = self.fritzbox_discovery_progress.clone();
                return cosmic::task::future(async move {
                    Message::FritzBoxDiscovered(crate::fritzbox::discover_server_with_progress(progress).await)
                });
            }
            Message::FritzBoxDiscoveryTick => {
                if self.fritzbox_discovery_active {
                    if let Ok(progress) = self.fritzbox_discovery_progress.lock() {
                        if let Some(message) = progress.as_ref() {
                            self.status = message.clone();
                        }
                    }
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
                                self.status = format!("Found FRITZ!Box at {address}. The Settings address field is now populated; use “Import channels + logos from FRITZ!Box” to load the channel lists.");
                            }
                            Err(_) => self.status = format!("Discovery returned {address}, but it is not a usable private LAN IPv4 address. Enter it manually below."),
                        }
                    }
                    Err(error) => self.status = format!("FRITZ!Box discovery failed: {error}"),
                }
            },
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
                    self.status = format!("Loaded {} programme entries into the guide.", self.programmes.len());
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
                        // Keep the existing all-days default; the weekday is editable.
                        weekday: "Every day".into(),
                    });
                    return self.update(Message::SelectPage(Page::Recordings));
                }
            }
            Message::EditSeriesRecording(channel_id, identity_title) => {
                if let Some(rule) = self.recording_rules.iter().find(|rule|
                    rule.channel_id == channel_id && rule.title == identity_title
                ) {
                    self.series_rule_draft = Some(SeriesRuleDraft {
                        channel_id: rule.channel_id.clone(),
                        identity_title: rule.title.clone(),
                        search_title: rule.search_title.clone(),
                        weekday: rule.weekday.map(weekday_name).unwrap_or("Every day").to_owned(),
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
                let Some(draft) = self.series_rule_draft.clone() else { return Task::none(); };
                if draft.search_title.trim().is_empty() {
                    self.status = "Enter a search title before saving the series rule.".into();
                    return Task::none();
                }
                let weekday = weekday_from_label(&draft.weekday);
                let exists = self.recording_rules.iter().any(|rule|
                    rule.channel_id == draft.channel_id && rule.title == draft.identity_title
                );
                let result = app_data_dir().and_then(|dir| {
                    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
                    let store = Store::open(dir.join("tv.sqlite3")).map_err(|error| error.to_string())?;
                    if exists {
                        store.clear_pending_series_occurrences(&draft.channel_id, &draft.identity_title)
                            .map_err(|error| error.to_string())?;
                        store.update_recording_rule(&draft.channel_id, &draft.identity_title, &draft.search_title, weekday)
                    } else {
                        store.add_recording_rule_with_options(&draft.channel_id, &draft.identity_title, &draft.search_title, weekday)
                    }.map_err(|error| error.to_string())?;
                    store.load_recording_rules().map_err(|error| error.to_string())
                });
                match result {
                    Ok(rules) => {
                        self.recording_rules = rules;
                        self.series_rule_draft = None;
                        self.last_series_schedule_scan = None;
                        self.status = format!("Series rule saved: “{}” · {}.", draft.search_title.trim(), draft.weekday);
                    }
                    Err(error) => self.status = format!("Could not save series rule: {error}"),
                }
            }
            Message::CancelSeriesRule => {
                self.series_rule_draft = None;
            }
            Message::RemoveSeriesRecording(channel_id, title) => {
                let result = app_data_dir().and_then(|dir| {
                    let store = Store::open(dir.join("tv.sqlite3")).map_err(|error| error.to_string())?;
                    store.clear_pending_series_occurrences(&channel_id, &title).map_err(|error| error.to_string())?;
                    store.remove_recording_rule(&channel_id, &title).map_err(|error| error.to_string())?;
                    store.load_recording_rules().map_err(|error| error.to_string())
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
                        let store = Store::open(dir.join("tv.sqlite3")).map_err(|e| e.to_string())?;
                        store.set_reminder(&programme.id, &programme.channel_id, notify_at).map_err(|e| e.to_string())
                    }) {
                        Ok(()) => self.status = format!("Reminder set for {} (5 minutes before start).", programme.title),
                        Err(error) => self.status = format!("Could not save reminder: {error}"),
                    }
                }
            }
            Message::ScheduleRecording(index, pre_roll_seconds) => {
                if pre_roll_seconds != 900 {
                    self.status = "Scheduled recordings use a 15-minute pre-roll and 30-minute post-roll.".into();
                } else if let Some(programme) = self.programmes.get(index).cloned() {
                    let now = chrono::Utc::now().timestamp();
                    if programme.end <= now {
                        self.status = "This programme has already ended.".into();
                    } else if let Some(channel) = self.tv_channels.iter().find(|channel| programme_matches_channel(&programme, channel)) {
                        let raw_url = if self.prefer_hd {
                            channel.hd_url.as_deref().unwrap_or(&channel.url)
                        } else { channel.sd_url.as_deref().unwrap_or(&channel.url) }.to_owned();
                        let is_supported_satip = Url::parse(&raw_url).ok()
                            .and_then(|url| DvbCParams::from_satip_url(&url).ok().flatten())
                            .is_some();
                        if !is_supported_satip {
                            self.status = "Scheduled recording currently requires a SAT>IP DVB-C channel.".into();
                            return Task::none();
                        }
                        let job = ScheduledRecording {
                            programme_id: programme.id.clone(), channel_id: programme.channel_id.clone(),
                            title: programme.title.clone(), raw_url, starts_at: programme.start, ends_at: programme.end,
                            pre_roll_seconds: 900, post_roll_seconds: 1800, status: "pending".into(),
                            recording_path: None, error: None,
                        };
                        let result = app_data_dir().and_then(|dir| {
                            std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
                            let store = Store::open(dir.join("tv.sqlite3")).map_err(|error| error.to_string())?;
                            store.schedule_recording(&job).map_err(|error| error.to_string())?;
                            store.load_scheduled_recordings().map_err(|error| error.to_string())
                        });
                        match result {
                            Ok(jobs) => {
                                self.scheduled_recordings = jobs;
                                self.status = format!("Recording scheduled: {} · starts 5 minutes before and ends 10 minutes after the programme. Keep the app running.", programme.title);
                                let _ = notify_rust::Notification::new().summary("Recording scheduled")
                                    .body(&format!("{} · 15 minutes early, 30 minutes late", programme.title))
                                    .appname("COSMIC FRITZ! TV").show();
                            }
                            Err(error) => self.status = format!("Could not schedule recording: {error}"),
                        }
                    } else {
                        self.status = format!("No imported TV channel matches EPG channel ‘{}’.", programme.channel_id);
                    }
                }
            }
            Message::CancelScheduledRecording(programme_id) => {
                let result = app_data_dir().and_then(|dir| {
                    let store = Store::open(dir.join("tv.sqlite3")).map_err(|error| error.to_string())?;
                    let removed = store.cancel_scheduled_recording(&programme_id).map_err(|error| error.to_string())?;
                    let jobs = store.load_scheduled_recordings().map_err(|error| error.to_string())?;
                    Ok((removed, jobs))
                });
                match result {
                    Ok((true, jobs)) => { self.scheduled_recordings = jobs; self.status = "Scheduled recording cancelled.".into(); }
                    Ok((false, jobs)) => { self.scheduled_recordings = jobs; self.status = "This recording has already started and cannot be cancelled from the schedule list.".into(); }
                    Err(error) => self.status = format!("Could not cancel scheduled recording: {error}"),
                }
            }
            Message::RecordingSchedulerTick => {
                let now = chrono::Utc::now().timestamp();
                if let Ok(dir) = app_data_dir() {
                    let database = dir.join("tv.sqlite3");
                    if let Ok(store) = Store::open(&database) {
                        // Materialize series rules at a low cadence. The scheduler
                        // itself still checks due jobs every second, while EPG
                        // refreshes can add new future occurrences without
                        // repeatedly rewriting the same rows.
                        let scan_series = self.last_series_schedule_scan
                            .is_none_or(|last| last.elapsed() >= Duration::from_secs(60));
                        if scan_series {
                            self.last_series_schedule_scan = Some(Instant::now());
                            let rules = store.load_recording_rules().unwrap_or_default();
                            let mut added = 0usize;
                            let mut unsupported = 0usize;
                            for programme in self.programmes.iter().filter(|programme| programme.end > now) {
                                let Some(matching_rule) = rules.iter().find(|rule|
                                    recording_title_matches(&rule.search_title, &programme.title)
                                        && rule.weekday.is_none_or(|day| local_weekday(programme.start) == day)
                                        && normalize_epg_channel_name(&rule.channel_id)
                                            == normalize_epg_channel_name(&programme.channel_id)
                                ) else { continue; };
                                let Some(channel) = self.tv_channels.iter().find(|channel|
                                    programme_matches_channel(programme, channel)
                                ) else { continue; };
                                let raw_url = if self.prefer_hd {
                                    channel.hd_url.as_deref().unwrap_or(&channel.url)
                                } else {
                                    channel.sd_url.as_deref().unwrap_or(&channel.url)
                                }.to_owned();
                                let supported = Url::parse(&raw_url).ok()
                                    .and_then(|url| DvbCParams::from_satip_url(&url).ok().flatten())
                                    .is_some();
                                if !supported {
                                    unsupported += 1;
                                    continue;
                                }
                                let job = ScheduledRecording {
                                    programme_id: programme.id.clone(),
                                    channel_id: programme.channel_id.clone(),
                                    title: programme.title.clone(),
                                    raw_url,
                                    starts_at: programme.start,
                                    ends_at: programme.end,
                                    pre_roll_seconds: 900,
                                    post_roll_seconds: 1800,
                                    status: "pending".into(),
                                    recording_path: None,
                                    error: None,
                                };
                                match store.schedule_series_recording_if_absent(
                                    &job, &matching_rule.channel_id, &matching_rule.title,
                                ) {
                                    Ok(true) => added += 1,
                                    Ok(false) => {},
                                    Err(error) => {
                                        self.status = format!("Could not schedule series occurrence: {error}");
                                        break;
                                    }
                                }
                            }
                            if added > 0 {
                                self.status = format!("Series rules scheduled {added} new recording(s) with 15-minute pre-roll and 30-minute post-roll.");
                                let _ = notify_rust::Notification::new()
                                    .summary("Series recordings scheduled")
                                    .body(&format!("{added} future programme occurrence(s) added to the recording schedule."))
                                    .appname("COSMIC FRITZ! TV").show();
                            } else if unsupported > 0 {
                                self.status = format!("{unsupported} series occurrence(s) could not be scheduled because they are not SAT>IP DVB-C channels.");
                            }
                        }
                        if let Err(error) = crate::recording_scheduler::start_due(
                            database.clone(), self.tuner_pools.clone(), now,
                        ) {
                            self.status = format!("Recording scheduler error: {error}");
                        }
                        self.scheduled_recordings = store.load_scheduled_recordings().unwrap_or_default();
                    } else if let Err(error) = Store::open(database) {
                        self.status = format!("Could not open recording schedule: {error}");
                    }
                }
            }
            Message::EpgTick => {
                if self.playback_active
                    && self.selected_channel_page == Some(Page::Tv)
                    && self.video_frame.is_some()
                    && self.last_video_frame_at.is_some_and(|at| at.elapsed() < Duration::from_secs(3))
                {
                    if let Some(channel) = self.selected_channel.and_then(|index| self.tv_channels.get(index)) {
                        let now = chrono::Utc::now().timestamp();
                        let current_id = self.programme_candidates(channel).iter()
                            .filter_map(|index| self.programmes.get(*index))
                            .find(|programme| programme_matches_channel(programme, channel) && programme.contains(now))
                            .map(|programme| programme.id.clone());
                        if let Some(current_id) = current_id {
                            if self.last_current_programme_id.as_ref().is_some_and(|previous| previous != &current_id) {
                                self.programme_info_visible = true;
                                self.programme_info_until = Some(Instant::now() + Duration::from_secs(15));
                            }
                            self.last_current_programme_id = Some(current_id);
                        }
                    }
                }
                if let Some(task) = self.persist_incoming_eit() { return task; }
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
            Message::ReminderTick => {
                let now = chrono::Utc::now().timestamp();
                if let Ok(dir) = app_data_dir() {
                    if let Ok(store) = Store::open(dir.join("tv.sqlite3")) {
                        if let Ok(due) = store.due_reminders(now) {
                            for programme in due {
                                let summary = format!("Programme starting soon: {}", programme.title);
                                let start = chrono::DateTime::from_timestamp(programme.start, 0)
                                    .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                                    .unwrap_or_else(|| "soon".into());
                                let body = format!("{} · starts at {} · {}", programme.channel_id, start, programme.description.as_deref().unwrap_or("Programme reminder"));
                                if notify_rust::Notification::new().summary(&summary).body(&body).appname("COSMIC FRITZ! TV").show().is_ok() {
                                    let _ = store.mark_reminder_notified(&programme.id, now);
                                }
                            }
                        }
                    }
                }
            }
            Message::DownloadAllChannelLogos => {
                if self.logo_download_active { return Task::none(); }
                self.logo_download_active = true;
                if let Ok(mut progress) = self.logo_download_progress.lock() { *progress = (0, 0); }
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
                    if total > 0 {
                        self.status = format!("Downloading channel logos… {done}/{total} channels checked ({}%).", done.saturating_mul(100) / total);
                    }
                }
            }
            Message::ChannelLogosDownloaded(result) => {
                self.logo_download_active = false;
                match result {
                Ok((tv, downloaded, total)) => {
                    self.tv_channels = tv.into_iter().map(|(name, detail, url, logo, tvg_id, hd_url, sd_url, _variant_hint)| ChannelEntry { name, detail, url, logo, tvg_id, hd_url, sd_url }).collect();
                    self.apply_saved_channel_order();
                    self.status = format!("Channel logo download finished: {downloaded} of {total} logos available.");
                    self.record_status();
                }
                Err(error) => self.status = format!("Could not download channel logos: {error}"),
                }
            },
            Message::SavedChannelLogosLoaded(result) => match result {
                Ok((tv, downloaded, total)) => {
                    let tv_by_url: HashMap<String, Option<String>> = tv.into_iter().map(|entry| (entry.2, entry.3)).collect();
                    // Background resolution must never replace artwork already
                    // displayed from the local cache, nor clear it on a miss.
                    for channel in &mut self.tv_channels {
                        if channel.logo.is_none() {
                            if let Some(Some(logo)) = tv_by_url.get(&channel.url) { channel.logo = Some(logo.clone()); }
                        }
                    }
                    if total > 0 { self.status = format!("Loaded cached channel list; resolved logos for {downloaded} of {total} channels."); }
                }
                Err(error) => self.status = format!("Loaded cached channel list; background logo refresh failed: {error}"),
            },
            Message::LibraryLoaded(result) => match result {
                Ok(tv) => {
                    self.tv_channels = tv.into_iter().map(|(name, detail, url, logo, tvg_id, hd_url, sd_url, _variant_hint)| ChannelEntry { name, detail, url, logo, tvg_id, hd_url, sd_url }).collect();
                    self.apply_saved_channel_order();
                    self.start_background_epg_scan();
                    if !self.tv_channels.is_empty() {
                        self.status = format!("Loaded {} TV channels from the local library.", self.tv_channels.len());
                    }
                    return self.restore_last_channel();
                }
                Err(error) => self.status = format!("Could not load the local library: {error}"),
            },
            Message::FritzBoxAutoSyncLoaded(result) => match result {
                Ok((tv, source)) => {
                    self.tv_channels = tv.into_iter().map(|(name, detail, url, logo, tvg_id, hd_url, sd_url, _variant_hint)| ChannelEntry { name, detail, url, logo, tvg_id, hd_url, sd_url }).collect();
                    self.apply_saved_channel_order();
                    self.start_background_epg_scan();
                    self.status = format!("Automatically synchronized {} TV channels from {}.", self.tv_channels.len(), source);
                    self.record_status();
                    return self.restore_last_channel();
                }
                Err(error) => {
                    // Keep the last known local channel library when the box is
                    // offline or its firmware does not expose the playlist URL.
                    self.status = format!("FRITZ!Box automatic channel sync unavailable; using saved channels. {error}");
                    self.record_status();
                }
            },
            Message::PlaylistLoaded(result) => match result {
                Ok((tv, source)) => {
                    if self.clear_channels_on_import {
                        if let Some(stop) = self.satip_stop.take() { let _ = stop.send(()); }
                        if let Some(task) = self.epg_scan_task.take() { task.abort(); }
                        if let Some(player) = &mut self.player { let _ = player.stop(); }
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
                    self.tv_channels = tv.into_iter().map(|(name, detail, url, logo, tvg_id, hd_url, sd_url, _variant_hint)| ChannelEntry { name, detail, url, logo, tvg_id, hd_url, sd_url }).collect();
                    self.apply_saved_channel_order();
                    self.start_background_epg_scan();
                    self.status = format!("Imported {} TV channels from {}", self.tv_channels.len(), source);
                }
                Err(error) if error == "Import cancelled" => {}
                Err(error) => self.status = format!("Playlist import failed: {error}"),
            },
            Message::SelectChannel(index) | Message::ReconnectChannel(_, index) => {
                if self.recording_playback_active { self.stop_recording_playback(); }
                if let Ok(mut cursor) = self.timeshift_cursor.lock() { *cursor = None; }
                let target_page = match &message {
                    Message::ReconnectChannel(page, _) => *page,
                    _ => self.page,
                };
                let remembered_url = (target_page == Page::Tv)
                    .then(|| self.tv_channels.get(index).map(|channel| channel.url.as_str()))
                    .flatten();
                if let Some(url) = remembered_url {
                    if let Err(error) = save_last_channel(target_page, url) {
                        self.status = format!("Could not remember the last channel: {error}");
                    }
                }
                let selected = if target_page == Page::Tv { self.tv_channels.get(index).cloned() } else { None };
                if let Some(mut channel) = selected {
                    if target_page == Page::Tv {
                        self.fullscreen_infobar_visible = true;
                        self.fullscreen_infobar_until = Some(Instant::now() + Duration::from_secs(5));
                    }
                    if self.prefer_hd {
                        if let Some(url) = &channel.hd_url { channel.url = url.clone(); }
                    } else if let Some(url) = &channel.sd_url { channel.url = url.clone(); }
                    // Signal the old receiver to tear down, but do not wait for
                    // its RTSP acknowledgement before preparing the next service.
                    // A second idle tuner can carry the new stream while the old
                    // lease is released in the background. If all tuner slots are
                    // occupied, TunerPool::tune naturally waits for a slot.
                    self.satip_tuner_ready.store(false, Ordering::Release);
                    self.timeshift_playback_active.store(false, Ordering::Release);
                    let watch_generation = self.satip_generation.fetch_add(1, Ordering::AcqRel) + 1;
                    if self.satip_task.take().is_some() {
                        if let Some(stop) = self.satip_stop.take() { let _ = stop.send(()); }
                    }
                    self.selected_channel = Some(index);
                    self.playback_bitrate = None;
                    self.selected_channel_page = Some(target_page);
                    let now = chrono::Utc::now().timestamp();
                    self.last_current_programme_id = self.programmes.iter()
                        .find(|programme| programme_matches_channel(programme, &channel) && programme.contains(now))
                        .map(|programme| programme.id.clone());
                    self.signal_bad_since = None;
                    self.signal_good_since = None;
                    self.last_video_frame_at = Some(Instant::now());
                    self.last_recovery_attempt = None;
                    if let Ok(mut quality) = self.satip_quality.lock() { *quality = None; }
                    self.programme_info_visible = true;
                    self.programme_info_until = Some(Instant::now() + Duration::from_secs(10));
                    self.video_frame = None;
                    self.teletext_frame = None;
                    self.teletext_image = None;
                    self.pending_teletext_frame = None;
                    self.teletext_visible = false;
                    self.teletext_page = "100".into();
                    self.teletext_subpage.clear();
                    self.status = format!("Opening {}…", channel.name);
                    if let Ok(url) = Url::parse(&channel.url) {
                        if url.scheme().eq_ignore_ascii_case("rtsp") {
                            self.log_entries.push(format!("{}  RTSP request: {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), url));
                            if self.log_entries.len() > 500 {
                                self.log_entries.drain(..self.log_entries.len() - 500);
                            }
                        }
                    }
                    if let Ok(mut slot) = self.satip_progress.lock() { *slot = None; }
                    if let Ok(mut slot) = self.satip_bitrate.lock() { *slot = None; }
                    self.playback_bitrate = None;
                    if let Ok(mut slot) = self.satip_error.lock() { *slot = None; }
                    let parsed_url = Url::parse(&channel.url).ok();
                    let satip_params = parsed_url.as_ref()
                        .map(DvbCParams::from_satip_url)
                        .transpose();
                    if let Some(player) = &mut self.player {
                        // A fresh SETUP/PLAY pair is deliberately used for every
                        // service change. Reusing an RTSP session while replacing
                        // the MPEG-TS decoder graph caused intermittent stale-stream
                        // frames and failed channel changes on the FRITZ!Box.
                        match satip_params {
                            Ok(Some(Some(params))) => {
                                // Every tune owns a distinct RTSP session and
                                // releases it cleanly before the next service starts.
                                let network_buffer_ms = self.network_buffer_ms.parse::<u32>()
                                    .ok().filter(|ms| (200..=5_000).contains(ms)).unwrap_or(900);
                                if self.timeshift_enabled {
                                    if let Err(error) = configure_timeshift_store(
                                        &mut self.timeshift_store,
                                        &self.timeshift_directory,
                                        &self.timeshift_capacity_gib,
                                        self.timeshift_in_memory,
                                    ) {
                                        self.status = format!("Timeshift storage unavailable; using direct live playback: {error}");
                                        self.timeshift_store = None;
                                    }
                                } else {
                                    self.timeshift_store = None;
                                }
                                let timeshift_store = self.timeshift_store.clone();
                                let timeshift_writer = match timeshift_store.as_ref() {
                                    Some(store) => match TimeshiftWriter::spawn(store.clone(), 512) {
                                        Ok(writer) => Some(writer),
                                        Err(error) => {
                                            self.status = format!("Timeshift storage unavailable; using direct live playback: {error}");
                                            None
                                        }
                                    },
                                    None => None,
                                };
                                let active_timeshift_store = if timeshift_writer.is_some() { timeshift_store } else { None };
                                // Live playback always consumes RTP directly. The
                                // timeshift writer subscribes independently; disk is
                                // read only after the user explicitly seeks backwards.
                                player.set_deinterlacing(&self.deinterlace_mode, &self.deinterlace_method);
                                player.set_deinterlace_field_order(&self.deinterlace_field_order);
                                let start_result = player.start_mpeg_ts(network_buffer_ms);
                                match start_result {
                                    Ok(input) => {
                                        player.set_volume(self.volume);
                                        player.set_muted(self.muted);
                                        let url = parsed_url.expect("parsed SAT>IP URL exists");
                                        let host = url.host_str().unwrap_or_default().to_owned();
                                        let port = url.port().unwrap_or(554);
                                        let error_slot = self.satip_error.clone();
                                        let progress = self.satip_progress.clone();
                                        let bitrate = self.satip_bitrate.clone();
                                        let signal_quality = self.satip_quality.clone();
                                        let rtp_activity = self.satip_rtp_activity.clone();
                                        let watch_ready = self.satip_tuner_ready.clone();
                                        let generation_counter = self.satip_generation.clone();
                                        if let Ok(mut activity) = rtp_activity.lock() { *activity = None; }
                                        let satip_log = self.satip_log.clone();
                                        let eit_queue = self.eit_queue.clone();
                                        let tuner_pools = self.tuner_pools.clone();
                                        let channel_names: HashMap<String, String> = self.tv_channels.iter()
                                            .map(|entry| (normalize_epg_channel_name(&entry.name), entry.name.clone()))
                                            .collect();
                                        if let Ok(mut slot) = progress.lock() { *slot = Some("Connecting to SAT>IP tuner…".into()); }
                                        let (stop_sender, stop_receiver) = oneshot::channel();
                                        self.satip_stop = Some(stop_sender);
                                        let timeshift_cursor = self.timeshift_cursor.clone();
                                        let timeshift_playback_active = self.timeshift_playback_active.clone();
                                        self.satip_task = Some(tokio::spawn(async move {
                                            let result = run_satip_stream(host, port, params, input, stop_receiver, channel_names, eit_queue, progress, bitrate, satip_log, tuner_pools, signal_quality, rtp_activity, watch_ready, generation_counter, watch_generation, false, timeshift_writer, active_timeshift_store, timeshift_cursor, timeshift_playback_active).await;
                                            if let Err(error) = result {
                                                if let Ok(mut slot) = error_slot.lock() { *slot = Some(error); }
                                            }
                                        }));
                                        self.playback_active = true;
                                    }
                                    Err(error) => {
                                        self.playback_active = false;
                                        self.status = format!("Could not start SAT>IP playback: {error}");
                                    }
                                }
                            }
                            Ok(Some(None)) | Ok(None) => {
                                match player.play_uri(&channel.url) {
                                    Ok(()) => self.playback_active = true,
                                    Err(error) => {
                                        self.playback_active = false;
                                        self.status = format!("Could not play {}: {error}", channel.name);
                                    }
                                }
                            }
                            Err(error) => {
                                self.playback_active = false;
                                self.status = format!("Invalid SAT>IP tuning URL: {error}");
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
                    self.status = "Wait until the live SAT>IP stream has acquired its tuner before recording.".into();
                } else if let (Some(index), Some(Page::Tv)) = (self.selected_channel, self.selected_channel_page) {
                    if let Some(channel) = self.tv_channels.get(index) {
                        let raw_url = if self.prefer_hd {
                            channel.hd_url.as_deref().unwrap_or(&channel.url)
                        } else {
                            channel.sd_url.as_deref().unwrap_or(&channel.url)
                        }.to_owned();
                        let title = channel.name.clone();
                        let (stop, receiver) = oneshot::channel();
                        let pools = self.tuner_pools.clone();
                        let status = self.recording_status.clone();
                        let active_path = self.recording_current_path.clone();
                        let growing = self.recording_growing.clone();
                        growing.store(true, Ordering::Release);
                        if let Ok(mut value) = status.lock() {
                            *value = format!("Starting recording: {title}");
                        }
                        self.recording_stop = Some(stop);
                        self.recording_active = true;
                        self.recording_task = Some(tokio::spawn(async move {
                            let result = crate::recording::record(raw_url, title, pools, receiver, status.clone(), active_path.clone()).await;
                            growing.store(false, Ordering::Release);
                            if let Ok(mut path) = active_path.lock() { *path = None; }
                            if let Ok(mut value) = status.lock() {
                                *value = match result {
                                    Ok(path) => format!("Recording saved: {}", path.display()),
                                    Err(error) => format!("Recording stopped: {error}"),
                                };
                            }
                        }));
                        self.status = "Recording started on a separate SAT>IP tuner.".into();
                    } else {
                        self.status = "Select a TV channel before recording.".into();
                    }
                } else {
                    self.status = "Select a SAT>IP TV channel before recording.".into();
                }
            }
            Message::PlayRecording(filename) => {
                if self.playback_active && !self.recording_playback_active {
                    let _ = self.update(Message::StopPlayback);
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
                let bitrate = self.recording_bitrate_mbps.trim().parse::<f64>()
                    .ok().filter(|rate| (0.5..=100.0).contains(rate))
                    .map(|rate| (rate * 1_000_000.0) as u64).unwrap_or(8_000_000);
                let cursor = match RecordingCursor::open(&path, bitrate) {
                    Ok(cursor) => cursor,
                    Err(error) => {
                        self.status = format!("Could not read recording: {error}");
                        return Task::none();
                    }
                };
                if self.player.is_none() {
                    self.player = Player::new().ok();
                }
                let Some(player) = self.player.as_mut() else {
                    self.status = "GStreamer is unavailable. Install the GStreamer runtime packages to play recordings.".into();
                    return Task::none();
                };
                let input = match player.start_timeshift_ts() {
                    Ok(input) => input,
                    Err(error) => {
                        self.status = format!("Could not start recording playback: {error}");
                        return Task::none();
                    }
                };
                player.set_volume(self.volume);
                player.set_muted(self.muted);
                let cursor = Arc::new(Mutex::new(Some(cursor)));
                let paused = Arc::new(AtomicBool::new(false));
                let stop = Arc::new(AtomicBool::new(false));
                let is_active_capture = self.recording_current_path.lock().ok()
                    .and_then(|path| path.as_ref().and_then(|path| path.file_name())
                        .and_then(|name| name.to_str()).map(|name| name == filename.as_str()))
                    .unwrap_or(false);
                let growing = if is_active_capture {
                    self.recording_growing.clone()
                } else {
                    Arc::new(AtomicBool::new(false))
                };
                let reader = match fritz_tv_playback::recording::spawn_recording_reader(
                    cursor.clone(), input.clone(), bitrate, growing.clone(), paused.clone(), stop.clone()
                ) {
                    Ok(reader) => reader,
                    Err(error) => {
                        let _ = player.stop();
                        self.status = format!("Could not start recording reader: {error}");
                        return Task::none();
                    }
                };
                self.recording_playback_cursor = cursor;
                self.recording_playback_input = Some(input);
                self.recording_playback_bitrate = bitrate;
                self.recording_playback_growing = growing;
                self.recording_reader_paused = paused;
                self.recording_reader_stop = Some(stop);
                self.recording_reader_task = Some(reader);
                self.recording_playback_filename = Some(filename.clone());
                self.recording_playback_active = true;
                self.playback_active = true;
                self.playback_paused = false;
                self.selected_channel = None;
                self.selected_channel_page = None;
                self.video_frame = None;
                self.last_video_frame_at = None;
                self.teletext_frame = None;
                self.teletext_visible = false;
                self.page = Page::Recordings;
                self.status = format!("Playing recording: {}", filename);
            }
            Message::StopRecordingPlayback => {
                self.stop_recording_playback();
                self.status = "Recording playback stopped. Any recording capture continues.".into();
            }
            Message::SeekRecording(seconds) => self.seek_recording(seconds),
            Message::RecordingGoLive => self.recording_go_live(),
            Message::ShowRecordingInFiles(filename) => {
                match crate::recording::recording_path(&filename) {
                    Ok(path) => {
                        if let Some(directory) = path.parent() {
                            match std::process::Command::new("xdg-open").arg(directory).spawn() {
                                Ok(_) => self.status = format!("Opened recordings folder for {filename}."),
                                Err(error) => self.status = format!("Could not open recordings folder: {error}"),
                            }
                        } else {
                            self.status = "Could not locate the recordings folder.".into();
                        }
                    }
                    Err(error) => self.status = format!("Could not locate recording: {error}"),
                }
            }
            Message::DeleteRecording(filename) => {
                let active = self.recording_current_path.lock().ok()
                    .and_then(|path| path.as_ref().and_then(|path| path.file_name())
                        .and_then(|name| name.to_str()).map(|name| name == filename))
                    .unwrap_or(false);
                if active {
                    self.status = "The active recording cannot be deleted.".into();
                } else {
                    let playing_file = self.recording_playback_filename.as_deref().is_some_and(|playing| {
                        playing == filename
                            || playing.strip_suffix(".part").is_some_and(|stem| {
                                filename == format!("{stem}.ts") || filename == format!("{stem}.partial.ts")
                            })
                    });
                    if playing_file {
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
                }
            }
            Message::EditRecording(filename) => {
                self.recording_edit_title = filename.strip_suffix(".ts").unwrap_or(&filename).to_owned();
                self.recording_editing = Some(filename);
            }
            Message::RecordingEditTitleChanged(value) => self.recording_edit_title = value,
            Message::CancelRecordingEdit => {
                self.recording_editing = None;
                self.recording_edit_title.clear();
            }
            Message::SaveRecordingTitle => {
                if let Some(filename) = self.recording_editing.clone() {
                    if self.recording_playback_filename.as_deref() == Some(filename.as_str()) {
                        self.stop_recording_playback();
                    }
                    match crate::recording::rename_recording(&filename, &self.recording_edit_title) {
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
                    self.status = "Stopping recording and finalizing the transport-stream file…".into();
                    if let Ok(mut value) = self.recording_status.lock() {
                        *value = "Stopping and finalizing recording…".into();
                    }
                }
            }
            Message::StopPlayback => {
                self.stop_recording_playback();
                self.timeshift_playback_active.store(false, Ordering::Release);
                if let Ok(mut cursor) = self.timeshift_cursor.lock() { *cursor = None; }
                self.satip_tuner_ready.store(false, Ordering::Release);
                self.satip_generation.fetch_add(1, Ordering::AcqRel);
                self.signal_bad_since = None;
                self.signal_good_since = None;
                if let Ok(mut quality) = self.satip_quality.lock() { *quality = None; }
                if let Ok(mut slot) = self.satip_progress.lock() { *slot = None; }
                if let Ok(mut slot) = self.satip_bitrate.lock() { *slot = None; }
                if let Ok(mut slot) = self.satip_error.lock() { *slot = None; }
                if let Some(stop) = self.satip_stop.take() { let _ = stop.send(()); }
                if let Some(player) = &mut self.player { let _ = player.stop(); }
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
                if let Some(player) = &self.player { player.set_muted(self.muted); }
                self.status = if self.muted { "Audio muted.".into() } else { "Audio unmuted.".into() };
            }
            Message::VolumeDown => {
                self.volume = (self.volume - 0.05).max(0.0);
                if let Some(player) = &self.player { player.set_volume(self.volume); }
                self.volume_indicator_until = Some(Instant::now() + Duration::from_secs(2));
                self.status = format!("Volume: {}%", (self.volume * 100.0).round() as u32);
            }
            Message::VolumeUp => {
                self.volume = (self.volume + 0.05).min(1.0);
                if let Some(player) = &self.player { player.set_volume(self.volume); }
                self.volume_indicator_until = Some(Instant::now() + Duration::from_secs(2));
                self.status = format!("Volume: {}%", (self.volume * 100.0).round() as u32);
            }
            Message::SetEpgScanDuringLive(enabled) => {
                self.epg_scan_during_live = enabled;
                self.epg_scan_during_live_shared.store(enabled, Ordering::Release);
                if let Err(error) = save_bool_preference("epg-scan-during-live", enabled) {
                    self.status = format!("Could not save background EPG preference: {error}");
                } else {
                    self.status = if enabled {
                        "Background EPG scanning during live playback enabled (requires at least three tuners).".into()
                    } else {
                        "Background EPG scanning during live playback disabled.".into()
                    };
                }
            }
            Message::SetTeletextEnabled(enabled) => {
                self.teletext_enabled = enabled;
                if !enabled { self.teletext_visible = false; }
                if let Err(error) = save_teletext_enabled(enabled) {
                    self.status = format!("Could not save Teletext preference: {error}");
                } else {
                    self.status = if enabled { "Teletext controls enabled.".into() } else { "Teletext controls hidden.".into() };
                }
            }
            Message::ToggleTeletext => {
                if !self.teletext_enabled { return Task::none(); }
                let is_satip = self.selected_channel
                    .and_then(|index| self.tv_channels.get(index))
                    .and_then(|channel| Url::parse(&channel.url).ok())
                    .is_some_and(|url| url.scheme().eq_ignore_ascii_case("rtsp"));
                if !is_satip {
                    self.status = "DVB Teletext is available on SAT>IP DVB-C channels.".into();
                } else {
                    self.teletext_visible = !self.teletext_visible;
                    if self.teletext_visible {
                        if let Some(player) = &self.player {
                            player.set_teletext_page(self.teletext_page.parse::<u16>().unwrap_or(100));
                            let subpage = self.teletext_subpage.trim().parse::<i32>().unwrap_or(-1);
                            player.set_teletext_subpage(subpage);
                        }
                    }
                    self.status = if self.teletext_visible {
                        "Teletext view enabled. Waiting for the broadcast page; use page and subpage controls to navigate.".into()
                    } else {
                        "Live TV view restored.".into()
                    };
                }
            }
            Message::TeletextPageChanged(page) => self.teletext_page = page,
            Message::TeletextSubpageChanged(subpage) => self.teletext_subpage = subpage,
            Message::SetTeletextPage(page) => {
                if (100..=899).contains(&page) {
                    self.teletext_page = page.to_string();
                    if let Some(player) = &self.player { player.set_teletext_page(page); }
                    self.status = format!("Teletext page {page:03}.");
                } else {
                    self.status = "Teletext page must be between 100 and 899.".into();
                }
            }
            Message::ApplyTeletextSubpage => {
                let subpage = if self.teletext_subpage.trim().is_empty() {
                    Some(-1)
                } else {
                    self.teletext_subpage.trim().parse::<i32>().ok().filter(|value| (0..=9999).contains(value))
                };
                if let Some(subpage) = subpage {
                    if let Some(player) = &self.player { player.set_teletext_subpage(subpage); }
                    self.status = if subpage < 0 { "Showing all available Teletext subpages.".into() }
                        else { format!("Teletext subpage {subpage:04}.") };
                } else {
                    self.status = "Enter a Teletext subpage from 0000 to 9999, or leave it blank for all.".into();
                }
            }
            Message::TeletextPreviousPage => {
                let page = self.teletext_page.parse::<u16>().unwrap_or(100).saturating_sub(1).max(100);
                self.teletext_page = page.to_string();
                if let Some(player) = &self.player { player.set_teletext_page(page); }
                self.status = format!("Teletext page {page:03}.");
            }
            Message::TeletextNextPage => {
                let page = self.teletext_page.parse::<u16>().unwrap_or(100).saturating_add(1).min(899);
                self.teletext_page = page.to_string();
                if let Some(player) = &self.player { player.set_teletext_page(page); }
                self.status = format!("Teletext page {page:03}.");
            }
            Message::TeletextAllSubpages => {
                self.teletext_subpage.clear();
                if let Some(player) = &self.player { player.set_teletext_subpage(-1); }
                self.status = "Showing all available Teletext subpages.".into();
            }
            Message::FrameTick => {
                let mut frame_tasks = Vec::new();
                if let Some((_, url, started)) = self.favorite_right_press.clone() {
                    if started.elapsed() >= Duration::from_millis(550) {
                        self.favorite_right_press = None;
                        self.toggle_favorite_url(&url);
                    }
                }
                if self.favorite_feedback.as_ref().is_some_and(|(_, _, shown)|
                    shown.elapsed() >= Duration::from_millis(1800)) {
                    self.favorite_feedback = None;
                }
                if self.recording_task.as_ref().is_some_and(|task| task.is_finished()) {
                    self.recording_task.take();
                    self.recording_stop = None;
                    self.recording_active = false;
                    self.recording_growing.store(false, Ordering::Release);
                    if let Ok(mut path) = self.recording_current_path.lock() { *path = None; }
                    if let Ok(value) = self.recording_status.lock() {
                        self.status = value.clone();
                    }
                }
                if !self.recording_growing.load(Ordering::Acquire)
                    && self.recording_playback_active
                    && self.recording_playback_filename.as_deref().is_some_and(|name| name.ends_with(".part"))
                {
                    let stem = self.recording_playback_filename.as_deref()
                        .and_then(|name| name.strip_suffix(".part")).map(str::to_owned);
                    if let Some(stem) = stem {
                        let completed_name = format!("{stem}.ts");
                        let partial_name = format!("{stem}.partial.ts");
                        if let Some((finished_name, _)) = crate::recording::list_recordings().into_iter()
                            .find(|(name, _)| name == &completed_name || name == &partial_name)
                        {
                            self.recording_playback_filename = Some(finished_name);
                        }
                    }
                }

                if self.recording_playback_active
                    && self.recording_reader_task.as_ref().is_some_and(|task| task.is_finished())
                {
                    if let Some(task) = self.recording_reader_task.take() {
                        match task.join() {
                            Ok(Ok(())) => self.status = "Reached the end of the recording. Seek back or jump to the end again.".into(),
                            Ok(Err(error)) => self.status = format!("Recording playback stopped: {error}"),
                            Err(_) => self.status = "Recording playback reader thread panicked.".into(),
                        }
                    }
                }

                let pip_failure = self.pip_error.as_ref()
                    .and_then(|slot| slot.lock().ok()?.take());
                if let Some(error) = pip_failure {
                    self.status = format!("PiP unavailable: {error}");
                    if let Some(stop) = self.pip_stop.take() { let _ = stop.send(()); }
                    self.pip_task.take();
                    self.pip_player.take();
                    self.pip_channel = None;
                    self.pip_frame = None;
                    self.pip_error = None;
                } else if let Some(player) = self.pip_player.as_ref() {
                    self.pip_frame = player.latest_frame();
                    if let Some(error) = player.poll_error() {
                        self.status = format!("PiP playback error: {error}");
                    }
                }
                if self.playback_active && !self.playback_paused {
                    // Treat short decoder/UI scheduling gaps as frame jitter, not
                    // a full rebuffer. The recovery watchdog remains independently
                    // conservative and does not retune on these brief gaps.
                    let rebuffering = self.video_frame.is_none()
                        || self.last_video_frame_at.is_none_or(|at| at.elapsed() >= Duration::from_secs(6));
                    if rebuffering && self.selected_channel_page == Some(Page::Tv)
                        && !self.programme_info_sidecar.load(Ordering::Acquire) {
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
                    && self.fullscreen_infobar_until.is_some_and(|deadline| Instant::now() >= deadline)
                {
                    self.fullscreen_infobar_visible = false;
                    self.fullscreen_infobar_until = None;
                }
                if !self.programme_info_sidecar.load(Ordering::Acquire)
                    && self.programme_info_until.is_some_and(|deadline| Instant::now() >= deadline) {
                    self.programme_info_visible = false;
                    self.programme_info_until = None;
                }
                if self.volume_indicator_until.is_some_and(|deadline| Instant::now() >= deadline) {
                    self.volume_indicator_until = None;
                }
                let diagnostic_entries = self.satip_log.lock()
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
                if let Ok(slot) = self.satip_progress.lock() {
                    if let Some(progress) = slot.as_ref() {
                        self.status = progress.clone();
                    }
                }
                if let Ok(slot) = self.satip_bitrate.lock() {
                    self.playback_bitrate = slot.clone();
                }
                if let Ok(mut slot) = self.satip_error.lock() {
                    if let Some(error) = slot.take() {
                        self.status = format!("SAT>IP playback interrupted: {error}");
                        let is_satip = self.selected_channel
                            .and_then(|index| self.tv_channels.get(index))
                            .is_some_and(|channel| Url::parse(&channel.url).is_ok_and(|url| url.scheme().eq_ignore_ascii_case("rtsp")));
                        self.playback_active = is_satip;
                        if is_satip {
                            // An explicit receiver/RTSP error means this session is
                            // no longer trustworthy. Make the watchdog eligible to
                            // reconnect as soon as transport activity is also gone.
                            self.last_video_frame_at = Some(Instant::now() - Duration::from_secs(3));
                            self.log_entries.push(format!("{}  SAT>IP stream interrupted; automatic reconnect is pending.", chrono::Local::now().format("%Y-%m-%d %H:%M:%S")));
                        }
                    }
                }
                // Recover the channel actually playing on the selected tuner.
                // The primary channel selection is independent of secondary tabs.
                let active_channel = self.selected_channel;
                let last_rtp_activity = self.satip_rtp_activity.lock().ok().and_then(|activity| *activity);
                let last_rtp_age = last_rtp_activity.map(|at| at.elapsed());
                let recovery_channel = active_channel.and_then(|index| {
                    if self.selected_channel_page != Some(Page::Tv) || !self.playback_active { return None; }
                    let Some(channel) = self.tv_channels.get(index) else { return None; };
                    if !Url::parse(&channel.url).is_ok_and(|url| url.scheme().eq_ignore_ascii_case("rtsp")) { return None; }
                    // Do not tear down a stream for a brief decoder or UI stall.
                    // Give the larger transport and decoder queues time to absorb
                    // transient load before deciding that the video path is stuck.
                    let video_age = self.last_video_frame_at.map(|at| at.elapsed()).unwrap_or_default();
                    // Distinguish a transport that never starts delivering media
                    // from a decoder that stops after a healthy stream is running.
                    // Header-only RTP keepalives do not count as media activity.
                    let rtp_stalled = last_rtp_age
                        .is_none_or(|age| age >= Duration::from_secs(5));
                    // A silent/unlocked tuner should not leave the user waiting for
                    // FRITZ!Box frontend acquisition can take around nine seconds
                    // on a cold transponder. Do not restart a healthy tune before
                    // the tuner has had time to lock and begin sending media.
                    // Once media is arriving, retain the longer decoder-stall grace.
                    let recovery_delay = if rtp_stalled {
                        Duration::from_secs(15)
                    } else {
                        Duration::from_secs(45)
                    };
                    let stale = video_age >= recovery_delay;
                    // Keep a long cooldown so a channel with a persistent
                    // broadcaster/codec problem is not retuned in a tight loop.
                    let cooled_down = self.last_recovery_attempt.is_none_or(|at| at.elapsed() >= Duration::from_secs(60));
                    // Recover both transport loss and decoder stalls. RTP activity
                    // proves packets arrive, not that a picture is being decoded.
                    if stale && cooled_down { Some((index, rtp_stalled, recovery_delay)) } else { None }
                });
                if let Some((index, rtp_stalled, recovery_delay)) = recovery_channel {
                    // Reconnect the selected TV service in the background without
                    // changing the page the user is currently viewing (for example Guide).
                    let page = self.selected_channel_page.unwrap_or(Page::Tv);
                    let recovery_reason = if rtp_stalled {
                        "RTP transport is silent"
                    } else {
                        "RTP is arriving but the decoder has produced no video frame"
                    };
                    self.status = if rtp_stalled {
                        "SAT>IP stream stopped; reconnecting automatically…".into()
                    } else {
                        "Video decoder stalled; restarting the channel…".into()
                    };
                    let playback_snapshot = self.player.as_ref().and_then(Player::playback_stats)
                        .map(|stats| format!(
                            " queues appsrc={}/{}MiB ({} buffers), prebuffer={}MiB, video={}ms, audio={}ms; output video age={:?}ms, audio buffers={} ({} bytes, age={:?}ms); RTP lost/late/dup={}/{}/{}; decoded frames={}",
                            stats.input_buffer_bytes / (1024 * 1024),
                            stats.input_buffer_capacity_bytes / (1024 * 1024),
                            stats.input_buffer_buffers,
                            stats.prebuffer_queue_bytes / (1024 * 1024),
                            stats.video_queue_ns / 1_000_000,
                            stats.audio_queue_ns / 1_000_000,
                            stats.video_last_buffer_age_ms,
                            stats.audio_buffers, stats.audio_bytes, stats.audio_last_buffer_age_ms,
                            stats.jitter_lost, stats.jitter_late, stats.jitter_duplicates,
                            stats.video_rendered,
                        ))
                        .unwrap_or_else(|| " playback queue snapshot unavailable".into());
                    let rtp_age_text = last_rtp_age
                        .map(|age| format!("last RTP {:.1}s ago", age.as_secs_f64()))
                        .unwrap_or_else(|| "RTP activity not observed".into());
                    self.log_entries.push(format!(
                        "{}  Watching tuner: no decoded video for {} seconds; {recovery_reason}; {rtp_age_text};{playback_snapshot}; reconnecting channel.",
                        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                        recovery_delay.as_secs()
                    ));
                    let task = self.update(Message::ReconnectChannel(page, index));
                    // SelectChannel resets channel-local state. Set the cooldown
                    // afterwards so a failed reconnect cannot trigger a tight loop.
                    self.last_recovery_attempt = Some(Instant::now());
                    return task;
                }

                if let Some(player) = &self.player {
                    if self.last_playback_stats_log_at
                        .is_none_or(|at| at.elapsed() >= Duration::from_secs(5))
                    {
                        if let Some(stats) = player.playback_stats() {
                            self.log_entries.push(format!(
                                "{}  Video pipeline FPS: decoder={:.1}, deinterlacer={:.1}, appsink={:.1}; caps={:?}; frames={}; age={:?}ms; dropped={}; source queue={}/{} buffers {}/{} bytes {}ms; demux in={}; video queue in/out={}/{}, level={}/{} buffers; H.264 parser in/out={}/{}, decoder in={}; audio queue={}ms ({}/{} buffers), flow demux-in/decoded/convert/sink={}/{}/{}/{}; sink rendered/dropped={:?}/{:?}, gain={:?}, muted={:?}, sync={:?}, factory={:?}, caps={:?}; PCM peak/nonzero/samples={}/{}/{}, PTS/duration={:?}/{:?}; teletext queue={}/{} buffers",
                                chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                                stats.decoder_output_fps.unwrap_or(0.0),
                                stats.deinterlace_output_fps.unwrap_or(0.0),
                                stats.video_observed_fps.unwrap_or(0.0),
                                stats.video_average_fps,
                                stats.video_rendered,
                                stats.video_last_buffer_age_ms,
                                stats.video_dropped,
                                stats.source_queue_buffers,
                                stats.source_queue_capacity_buffers,
                                stats.source_queue_bytes,
                                stats.source_queue_capacity_bytes,
                                stats.source_queue_ns / 1_000_000,
                                stats.demux_input_buffers,
                                stats.video_queue_input_buffers,
                                stats.video_queue_output_buffers,
                                stats.video_queue_buffers,
                                stats.video_queue_capacity_buffers,
                                stats.h264_parser_input_buffers,
                                stats.h264_parser_output_buffers,
                                stats.video_decoder_input_buffers,
                                stats.audio_queue_ns / 1_000_000,
                                stats.audio_queue_buffers,
                                stats.audio_queue_capacity_buffers,
                                stats.audio_decode_input_buffers,
                                stats.audio_output_buffers,
                                stats.audio_convert_output_buffers,
                                stats.audio_buffers,
                                stats.audio_sink_rendered,
                                stats.audio_sink_dropped,
                                stats.audio_volume,
                                stats.audio_muted,
                                stats.audio_sink_sync,
                                stats.audio_sink_factory,
                                stats.audio_sink_caps,
                                stats.audio_last_peak,
                                stats.audio_last_nonzero_samples,
                                stats.audio_last_sample_count,
                                stats.audio_last_pts_ns,
                                stats.audio_last_duration_ns,
                                stats.teletext_queue_buffers,
                                stats.teletext_queue_capacity_buffers,
                            ));
                        }
                        self.last_playback_stats_log_at = Some(Instant::now());
                    }
                    for entry in player.take_diagnostics() {
                        self.log_entries.push(format!(
                            "{}  Watching tuner: {}",
                            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), entry
                        ));
                    }                    if let Some(error) = player.poll_error() {
                        self.status = format!("Playback error: {error}");
                        self.log_entries.push(format!(
                            "{}  GStreamer playback error: {error}",
                            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                        ));
                    } else if let Some(frame) = player.latest_frame() {
                        let is_new = self.video_frame.as_ref()
                            .map(|current| current.sequence) != Some(frame.sequence);
                        if is_new {
                            let first_frame = self.video_frame.is_none();
                            self.video_frame = Some(frame);
                            self.last_video_frame_at = Some(Instant::now());
                            if first_frame { self.status = "Live video received and decoded.".into(); }
                        }
                    }
                    if let Some(frame) = player.latest_teletext_frame() {
                        let is_new = self.teletext_frame.as_ref().map(|current| current.sequence) != Some(frame.sequence);
                        if is_new && self.pending_teletext_frame.is_none() {
                            self.teletext_upload_generation = self.teletext_upload_generation.wrapping_add(1);
                            let sequence = self.teletext_upload_generation;
                            self.pending_teletext_frame = Some(frame.clone());
                            frame_tasks.push(Task::perform(
                                async move {
                                    tokio::task::spawn_blocking(move || video_image_handle(&frame))
                                        .await.ok().flatten()
                                },
                                move |handle| cosmic::Action::App(Message::TeletextImagePrepared(sequence, handle)),
                            ));
                        }
                    }
                }
                if self.log_entries.len() > 500 {
                    let excess = self.log_entries.len() - 500;
                    self.log_entries.drain(..excess);
                }
                if self.status != previous_status { self.record_status(); }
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
    /// Wall-clock programme time corresponding to the current playback cursor.
    /// When timeshift is active, programme progress must follow the delayed
    /// cursor rather than the live broadcast clock.
    fn timeshift_playback_timestamp(&self, now: i64) -> i64 {
        // Ordinary live playback follows the broadcast wall clock. Do not
        // infer a delay from the rolling buffer's byte distance: transport
        // bitrate varies continuously and can make the displayed programme
        // position jump backwards or stall even while playback is live.
        if !self.timeshift_playback_active.load(Ordering::Acquire) {
            return now;
        }

        // Only use the cursor-derived delay after the viewer has explicitly
        // moved away from the live edge. This remains an estimate until the
        // transport stream provides a stable UTC/PCR timeline mapping.
        let bitrate = self.current_timeshift_bitrate();
        let behind = self.timeshift_cursor.lock().ok()
            .and_then(|slot| slot.as_ref().map(|cursor| cursor.behind_live_seconds(bitrate)))
            .unwrap_or(0);
        now.saturating_sub(behind.min(i64::MAX as u64) as i64)
    }

    fn current_timeshift_bitrate(&self) -> u64 {
        self.satip_bitrate.lock().ok()
            .and_then(|slot| slot.as_ref().and_then(|value| {
                let number = value.split_whitespace().next()?.parse::<f64>().ok()?;
                if value.contains("Mbit/s") {
                    Some((number * 1_000_000.0) as u64)
                } else if value.contains("kbit/s") {
                    Some((number * 1_000.0) as u64)
                } else {
                    None
                }
            }))
            .filter(|rate| *rate > 0)
            .unwrap_or(8_000_000)
    }

    fn timeshift_status_text(&self) -> Option<String> {
        let bitrate = self.current_timeshift_bitrate();
        self.timeshift_cursor.lock().ok().and_then(|slot| slot.as_ref().map(|cursor| {
            let buffered = cursor.buffered_seconds(bitrate);
            let behind = cursor.behind_live_seconds(bitrate);
            // The reader naturally trails the writer by a few packets and
            // scheduling ticks. Use a tolerance instead of exact byte equality
            // so the LIVE label does not flicker on every capture write.
            let at_live_edge = behind <= 1;
            let format = |seconds: u64| {
                let hours = seconds / 3600;
                let minutes = (seconds % 3600) / 60;
                let seconds = seconds % 60;
                if hours > 0 { format!("{hours}:{minutes:02}:{seconds:02}") }
                else { format!("{minutes:02}:{seconds:02}") }
            };
            if at_live_edge {
                format!("◷ {}   ●", format(buffered))
            } else {
                format!("◷ {}   ◀ {}", format(buffered), format(behind))
            }
        }))
    }

    /// Status-bar view of the disk-backed rolling buffer. Unlike the transport
    /// controls, this must work while playback is still at the live edge and
    /// no rewind cursor has been created yet.
    fn timeshift_buffer_status_text(&self) -> Option<String> {
        if !self.timeshift_enabled { return None; }
        let store = self.timeshift_store.as_ref()?;
        let window = store.window().ok()?;
        let bitrate = self.current_timeshift_bitrate().max(1);
        let buffered = window.live_offset.saturating_sub(window.oldest_offset)
            .saturating_mul(8) / bitrate;
        let behind = self.timeshift_cursor.lock().ok()
            .and_then(|slot| slot.as_ref().map(|cursor| cursor.behind_live_seconds(bitrate)));
        let format = |seconds: u64| {
            let hours = seconds / 3600;
            let minutes = (seconds % 3600) / 60;
            let seconds = seconds % 60;
            if hours > 0 { format!("{hours}:{minutes:02}:{seconds:02}") }
            else { format!("{minutes:02}:{seconds:02}") }
        };
        Some(match behind {
            Some(seconds) if seconds > 1 =>
                format!("Disk buffer {} · behind {}", format(buffered), format(seconds)),
            _ => format!("Disk buffer {} · LIVE", format(buffered)),
        })
    }

    fn stop_recording_playback(&mut self) {
        if let Some(stop) = self.recording_reader_stop.take() {
            stop.store(true, Ordering::Release);
        }
        self.recording_reader_task.take();
        self.recording_playback_input = None;
        self.recording_playback_growing = Arc::new(AtomicBool::new(false));
        self.recording_reader_paused.store(false, Ordering::Release);
        if let Ok(mut cursor) = self.recording_playback_cursor.lock() {
            *cursor = None;
        }
        if self.recording_playback_active {
            if let Some(player) = &mut self.player { let _ = player.stop(); }
            self.recording_playback_active = false;
            self.recording_playback_filename = None;
            self.playback_active = false;
            self.playback_paused = false;
            self.video_frame = None;
            self.last_video_frame_at = None;
        }
    }

    fn restart_recording_reader_if_finished(&mut self) {
        if self.recording_reader_task.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        if let Some(task) = self.recording_reader_task.take() {
            match task.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => self.status = format!("Recording playback reader stopped: {error}"),
                Err(_) => self.status = "Recording playback reader thread panicked.".into(),
            }
        }
        let Some(input) = self.recording_playback_input.clone() else { return; };
        let Some(stop) = self.recording_reader_stop.clone() else { return; };
        let reader = fritz_tv_playback::recording::spawn_recording_reader(
            self.recording_playback_cursor.clone(),
            input,
            self.recording_playback_bitrate,
            self.recording_playback_growing.clone(),
            self.recording_reader_paused.clone(),
            stop,
        );
        match reader {
            Ok(reader) => self.recording_reader_task = Some(reader),
            Err(error) => self.status = format!("Could not resume recording reader: {error}"),
        }
    }

    fn seek_recording(&mut self, seconds: i64) {
        if !self.recording_playback_active { return; }
        self.recording_reader_paused.store(true, Ordering::Release);
        let result = self.recording_playback_cursor.lock().ok().and_then(|mut slot| {
            let cursor = slot.as_mut()?;
            Some(cursor.seek_seconds(seconds).map(|offset| {
                let behind = cursor.behind_live_seconds().unwrap_or(0);
                (offset, behind)
            }))
        });
        match result {
            Some(Ok((offset, behind))) => {
                if let Some(player) = &self.player {
                    if let Err(error) = player.restart_timeshift_source(self.playback_paused) {
                        self.status = format!("Could not seek recording playback: {error}");
                        self.recording_reader_paused.store(self.playback_paused, Ordering::Release);
                        return;
                    }
                }
                self.restart_recording_reader_if_finished();
                self.status = format!("Recording seek complete · position {} · {} seconds behind file end.",
                    format_storage_size(offset), behind);
            }
            Some(Err(error)) => self.status = format!("Recording seek failed: {error}"),
            None => self.status = "Recording playback cursor is unavailable.".into(),
        }
        self.recording_reader_paused.store(self.playback_paused, Ordering::Release);
    }

    fn recording_go_live(&mut self) {
        if !self.recording_playback_active { return; }
        self.recording_reader_paused.store(true, Ordering::Release);
        let result = self.recording_playback_cursor.lock().ok().and_then(|mut slot| {
            slot.as_mut().map(|cursor| cursor.go_live().map(|offset| (offset, cursor.recorded_bytes().unwrap_or(offset))))
        });
        match result {
            Some(Ok((offset, length))) => {
                if let Some(player) = &self.player {
                    if let Err(error) = player.restart_timeshift_source(self.playback_paused) {
                        self.status = format!("Could not jump to the recording's live edge: {error}");
                        self.recording_reader_paused.store(self.playback_paused, Ordering::Release);
                        return;
                    }
                }
                self.restart_recording_reader_if_finished();
                self.status = format!("Moved to the latest recorded data · {} of {}.", format_storage_size(offset), format_storage_size(length));
            }
            Some(Err(error)) => self.status = format!("Could not jump to the recording's live edge: {error}"),
            None => self.status = "Recording playback cursor is unavailable.".into(),
        }
        self.recording_reader_paused.store(self.playback_paused, Ordering::Release);
    }

    fn seek_timeshift(&mut self, seconds: i64) {
        let bitrate = self.current_timeshift_bitrate();
        let result = self.timeshift_cursor.lock().ok()
            .and_then(|mut slot| slot.as_mut().map(|cursor| {
                cursor.seek_seconds(seconds, bitrate)
                    .map(|_| cursor.behind_live_seconds(bitrate))
            }));
        match result {
            Some(Ok(behind)) => {
                if let Some(player) = &self.player {
                    if let Err(error) = player.set_timeshift_source(true) {
                        self.status = format!("Could not seek timeshift playback: {error}");
                        return;
                    }
                }
                self.timeshift_playback_active.store(true, Ordering::Release);
                self.status = format!("Timeshift seek complete; approximately {behind} seconds behind live. Playback resumes at the next decodable frame.");
            }
            Some(Err(error)) => self.status = format!("Timeshift seek failed: {error}"),
            None => self.status = "Timeshift is not active for this channel.".into(),
        }
    }

    fn seek_timeshift_start(&mut self) {
        let bitrate = self.current_timeshift_bitrate();
        let result = self.timeshift_cursor.lock().ok()
            .and_then(|mut slot| slot.as_mut().map(|cursor| {
                cursor.window().and_then(|window| cursor.seek_to(window.oldest_offset))
                    .map(|_| cursor.behind_live_seconds(bitrate))
            }));
        match result {
            Some(Ok(behind)) => {
                if let Some(player) = &self.player {
                    if let Err(error) = player.set_timeshift_source(true) {
                        self.status = format!("Could not seek to the start of the buffer: {error}");
                        return;
                    }
                }
                self.timeshift_playback_active.store(true, Ordering::Release);
                self.status = format!("Timeshift moved to the start of the buffer; approximately {behind} seconds behind live.");
            }
            Some(Err(error)) => self.status = format!("Could not seek to the start of the buffer: {error}"),
            None => self.status = "Timeshift is not active for this channel.".into(),
        }
    }

    fn seek_timeshift_live(&mut self) {
        let result = self.timeshift_cursor.lock().ok()
            .and_then(|mut slot| slot.as_mut().map(|cursor| cursor.go_live()));
        match result {
            Some(Ok(_)) => {
                if let Some(player) = &self.player {
                    if let Err(error) = player.set_timeshift_source(false) {
                        self.status = format!("Could not return to live playback: {error}");
                        return;
                    }
                }
                self.timeshift_playback_active.store(false, Ordering::Release);
                self.status = "Returned to the live edge.".into();
            }
            Some(Err(error)) => self.status = format!("Could not return to live: {error}"),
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
        if page != Page::Tv { return Task::none(); }
        let channels = &self.tv_channels;
        let Some(index) = channels.iter().position(|channel| channel.url == url) else {
            return Task::none();
        };
        self.page = page;
        <Self as cosmic::Application>::update(self, Message::SelectChannel(index))
    }

    fn start_background_epg_scan(&mut self) {
        if let Some(task) = self.epg_scan_task.take() { task.abort(); }
        let mut channels = Vec::<String>::new();
        let channel_names: HashMap<String, String> = self.tv_channels.iter()
            .map(|channel| (normalize_epg_channel_name(&channel.name), channel.name.clone()))
            .collect();
        for channel in &self.tv_channels {
            for url in std::iter::once(channel.url.clone())
                .chain(channel.hd_url.iter().cloned())
                .chain(channel.sd_url.iter().cloned())
            {
                if !channels.contains(&url) { channels.push(url); }
            }
        }
        if channels.is_empty() { return; }
        let pools = self.tuner_pools.clone();
        let queue = self.eit_queue.clone();
        let live_playback_ready = self.satip_tuner_ready.clone();
        let allow_during_live = self.epg_scan_during_live_shared.clone();
        self.epg_scan_task = Some(tokio::spawn(async move {
            run_background_epg_scan(channels, channel_names, pools, queue, live_playback_ready, allow_during_live).await;
        }));
    }

    fn persist_incoming_eit(&mut self) -> Option<Task<cosmic::Action<Message>>> {
        if self.eit_persist_pending { return None; }
        let incoming = self.eit_queue.lock()
            .map(|mut queue| std::mem::take(&mut *queue))
            .unwrap_or_default();
        if incoming.is_empty() { return None; }
        self.eit_persist_pending = true;
        Some(Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let result = (|| -> Result<Vec<Programme>, String> {
                        let dir = app_data_dir().map_err(|error| error.to_string())?;
                        let store = Store::open(dir.join("tv.sqlite3")).map_err(|error| error.to_string())?;
                        for programme in &incoming {
                            store.upsert_programme(programme).map_err(|error| error.to_string())?;
                        }
                        store.load_programmes().map_err(|error| error.to_string())
                    })();
                    result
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
        if self.status.starts_with("SAT>IP:") || self.status.starts_with("SAT>IP tuner ") {
            return;
        }
        let entry = format!("{}  {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), self.status);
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
        let channel = self.selected_channel.and_then(|index| self.tv_channels.get(index));
        let candidates = channel.map(|channel| self.programme_candidates(channel)).unwrap_or_default();
        // Multiple EPG sources can provide overlapping entries for the same
        // broadcast. Prefer the matching entry with the richest synopsis rather
        // than whichever source happened to be indexed first.
        let current = candidates.iter().filter_map(|index| self.programmes.get(*index))
            .filter(|programme| channel.is_some_and(|channel| programme_matches_channel(programme, channel)) && programme.contains(now))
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
        let next = candidates.iter().filter_map(|index| self.programmes.get(*index))
            .filter(|programme| channel.is_some_and(|channel| programme_matches_channel(programme, channel)) && programme.start >= now)
            .min_by_key(|programme| programme.start);
        let clock = |timestamp: i64| {
            chrono::DateTime::from_timestamp(timestamp, 0)
                .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                .unwrap_or_else(|| "--:--".into())
        };
        let channel_name = channel.map(|entry| entry.name.as_str()).unwrap_or("No channel selected");
        let current_title = current.map(|p| p.title.as_str()).unwrap_or("Programme information unavailable");
        let current_time = current.map(|p| format!("{} – {}", clock(p.start), clock(p.end)))
            .unwrap_or_else(|| "Import an XMLTV guide or wait for DVB EIT data".into());
        // Preserve the complete EPG synopsis when the channel-change
        // information overlay is shown. Keep subtitle and description separate
        // so neither field silently replaces the other.
        let subtitle = current.and_then(|p| p.subtitle.as_deref()).unwrap_or_default().trim();
        let description = current.and_then(|p| p.description.as_deref()).unwrap_or_default().trim();
        // Some guide providers put the synopsis in subtitle instead of desc.
        let synopsis = if !description.is_empty() { description } else { subtitle };
        let next_title = next.map(|p| p.title.as_str()).unwrap_or("No further programme information");
        let next_time = next.map(|p| clock(p.start)).unwrap_or_default();

        // Show the complete schedule available for this channel before the
        // current-programme details. Keep the list independently scrollable
        // so a long EPG never pushes the live picture out of the window.
        let mut schedule_items: Vec<&Programme> = candidates.iter()
            .filter_map(|index| self.programmes.get(*index))
            .filter(|programme| channel.is_some_and(|channel| programme_matches_channel(programme, channel)))
            .collect();
        schedule_items.sort_by_key(|programme| (programme.start, programme.end, programme.id.as_str()));

        // Keep the most recently ended programme as context, but do not let
        // several hours of stale EPG history crowd out the live and upcoming
        // schedule. Current and future programmes remain visible.
        let latest_missed = schedule_items.iter()
            .enumerate()
            .filter(|(_, programme)| programme.end <= now)
            .max_by_key(|(_, programme)| (programme.end, programme.start))
            .map(|(index, _)| index);
        schedule_items = schedule_items.into_iter().enumerate()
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
                "No programme schedule available for this channel yet."
            ));
        } else {
            for programme in schedule_items {
                let is_current = programme.contains(now);
                let time_range = format!("{} – {}", clock(programme.start), clock(programme.end));
                let row = widget::row::with_capacity(3)
                    .push(widget::text::caption(if is_current { "NOW" } else { "" })
                        .width(Length::Fixed(38.0)))
                    .push(widget::text::caption(time_range)
                        .width(Length::Fixed(112.0)))
                    .push(widget::text::body(&programme.title).width(Length::Fill))
                    .spacing(8)
                    .align_y(Alignment::Center);
                schedule = schedule.push(widget::container(row)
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
                                radius: 0.0.into(),
                            })
                    }));
            }
        }
        let schedule_section = widget::column::with_capacity(2)
            .push(widget::row::with_capacity(2)
                .push(widget::text::caption("FULL PROGRAMME GUIDE"))
                .push(cosmic::iced::widget::Space::new().width(Length::Fill))
                .push(widget::text::caption(format!("{} programmes", schedule_count)))
                .align_y(Alignment::Center))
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
            .push(widget::row::with_capacity(2)
                .push(widget::text::caption(current_time))
                .push(cosmic::iced::widget::Space::new().width(Length::Fill))
                .align_y(Alignment::Center))
            .spacing(8)
            .width(Length::Fill);

        if let Some(programme) = current {
            if let Some(index) = self.programmes.iter().position(|entry| entry.id == programme.id) {
                details = details.push(
                    widget::button::text("Record all future occurrences")
                        .class(cosmic::theme::Button::Suggested)
                        .on_press(Message::AddSeriesRecording(index))
                );
            }
        }

        if !subtitle.is_empty() && !description.is_empty() && subtitle != description {
            details = details.push(widget::text::body(subtitle));
        }
        if !synopsis.is_empty() {
            details = details.push(
                widget::column::with_capacity(2)
                    .push(widget::text::caption("ABOUT THIS PROGRAMME"))
                    .push(widget::scrollable(widget::text::body(synopsis))
                        .height(Length::Fixed(120.0)))
                    .spacing(4)
                    .width(Length::Fill)
            );
        } else if current.is_some() {
            details = details.push(widget::text::caption(
                "No programme description is available in the current EPG data."
            ));
        }

        // Find other services carrying the same programme at the same time.
        // Match both normalized titles and overlapping broadcast intervals so
        // repeated episodes later in the day are not presented as simulcasts.
        if let Some(current_programme) = current {
            let normalized_title = |title: &str| {
                title.chars()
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
                    let matching = other_candidates.iter()
                        .filter_map(|index| self.programmes.get(*index))
                        .find(|programme| {
                            programme_matches_channel(programme, other_channel)
                                && programme.contains(now)
                                && normalized_title(&programme.title) == current_identity
                                && programme.start < current_programme.end
                                && current_programme.start < programme.end
                        });
                    if let Some(programme) = matching {
                        other_channels.push((channel_index, other_channel.name.as_str(), programme.start, programme.end));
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
                                name, clock(start), clock(end)
                            ))
                            .on_press(Message::SelectChannel(channel_index))
                            .width(Length::Fill)
                        );
                    }
                    details = details.push(
                        widget::column::with_capacity(2)
                            .push(widget::text::caption("ALSO ON OTHER CHANNELS"))
                            .push(channel_buttons)
                            .spacing(6)
                            .width(Length::Fill)
                    );
                }
            }
        }

        let next_card = widget::container(
            widget::row::with_capacity(3)
                .push(widget::text::caption("UP NEXT"))
                .push(widget::column::with_capacity(2)
                    .push(widget::text::body(next_title))
                    .push(widget::text::caption(next_time))
                    .spacing(2)
                    .width(Length::Fill))
                .spacing(16)
                .align_y(Alignment::Center)
        )
        .padding([10, 14])
        .width(Length::Fill)
        .style(move |_| {
            widget::container::Style::default()
                .background(glass_background(0.48))
                .border(cosmic::iced::Border {
                    color: accent.scale_alpha(0.28),
                    width: 1.0,
                    radius: 0.0.into(),
                })
        });

        details = details.push(next_card);

        widget::container(details)
            .padding([18, 22])
            .width(Length::Fill)
            .style(move |_| {
                widget::container::Style::default()
                    .background(glass_background(0.62))
                    .border(cosmic::iced::Border {
                        color: accent.scale_alpha(0.34),
                        width: 1.0,
                        radius: 0.0.into(),
                    })
            })
            .into()
    }

    fn recordings_page(&self) -> Element<'_, Message> {
        let now = chrono::Utc::now().timestamp();
        let bitrate_mbps = self.recording_bitrate_mbps.trim().parse::<f64>()
            .ok().filter(|rate| (0.5..=100.0).contains(rate)).unwrap_or(8.0);
        const START_MARGIN: i64 = 5 * 60;
        const END_MARGIN: i64 = 10 * 60;
        let mut rule_rows = widget::column::with_capacity(self.recording_rules.len().max(1)).spacing(10);
        let mut upcoming_rows = widget::column::with_capacity(32).spacing(10);
        let mut count = 0usize;
        let mut total_bytes = 0u128;

        for rule in &self.recording_rules {
            let matching: Vec<_> = self.programmes.iter().filter(|programme|
                programme.start > now
                    && recording_title_matches(&rule.search_title, &programme.title)
                    && rule.weekday.is_none_or(|day| local_weekday(programme.start) == day)
                    && normalize_epg_channel_name(&programme.channel_id) == normalize_epg_channel_name(&rule.channel_id)
            ).collect();
            rule_rows = rule_rows.push(widget::container(
                widget::row::with_capacity(4)
                    .push(widget::column::with_capacity(3)
                        .push(widget::text::body(&rule.search_title))
                        .push(widget::text::caption(format!("EPG source title: {}", rule.title)))
                        .push(widget::text::caption(format!("{} · {}", rule.channel_id, rule.weekday.map(weekday_name).unwrap_or("Every day"))))
                        .width(Length::Fill).spacing(2))
                    .push(widget::text::caption(format!("{} future match(es)", matching.len())))
                    .push(widget::button::text("Edit")
                        .on_press(Message::EditSeriesRecording(rule.channel_id.clone(), rule.title.clone())))
                    .push(widget::button::text("Remove")
                        .on_press(Message::RemoveSeriesRecording(rule.channel_id.clone(), rule.title.clone())))
                    .spacing(10).align_y(Alignment::Center)
            ).padding([10, 12]));

            for programme in matching {
                count += 1;
                let padded_duration = programme.end.saturating_sub(programme.start)
                    .saturating_add(START_MARGIN + END_MARGIN).max(0) as f64;
                let estimated_bytes = (padded_duration * bitrate_mbps * 1_000_000.0 / 8.0)
                    .max(0.0).min(u64::MAX as f64) as u64;
                total_bytes = total_bytes.saturating_add(estimated_bytes as u128);
                let estimated_size = format_storage_size(estimated_bytes);
                let start = chrono::DateTime::from_timestamp(programme.start.saturating_sub(START_MARGIN), 0)
                    .map(|dt| dt.with_timezone(&chrono::Local).format("%a %d %b · %H:%M").to_string())
                    .unwrap_or_else(|| "Time unavailable".into());
                let end = chrono::DateTime::from_timestamp(programme.end.saturating_add(END_MARGIN), 0)
                    .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                    .unwrap_or_else(|| "--:--".into());
                upcoming_rows = upcoming_rows.push(widget::container(
                    widget::row::with_capacity(2)
                        .push(widget::column::with_capacity(3)
                            .push(widget::text::body(&programme.title))
                            .push(widget::text::caption(format!("{} · {start}–{end}", rule.channel_id)))
                            .push(widget::text::caption("15 min early · 30 min late"))
                            .width(Length::Fill).spacing(2))
                        .push(widget::text::caption(format!("~{estimated_size}")))
                        .spacing(16).align_y(Alignment::Center)
                ).padding(10));
            }
        }

        let mut scheduled_rows = widget::column::with_capacity(self.scheduled_recordings.len().max(1)).spacing(10);
        if self.scheduled_recordings.is_empty() {
            scheduled_rows = scheduled_rows.push(widget::text::caption("No one-off scheduled recordings."));
        } else {
            for job in &self.scheduled_recordings {
                let start = chrono::DateTime::from_timestamp(job.starts_at, 0)
                    .map(|dt| dt.with_timezone(&chrono::Local).format("%a %d %b · %H:%M").to_string())
                    .unwrap_or_else(|| "Time unavailable".into());
                let recording_start = job.starts_at.saturating_sub(job.pre_roll_seconds);
                let countdown = recording_start.saturating_sub(now);
                let countdown_label = if countdown > 0 {
                    format!("Starts in {:02}:{:02}", countdown / 60, countdown % 60)
                } else { "Starting now".into() };
                let state = match job.status.as_str() {
                    "pending" => format!("{countdown_label} · {} min lead-in", job.pre_roll_seconds / 60),
                    "starting" => format!("Starting recording · {} min lead-in", job.pre_roll_seconds / 60),
                    "recording" => format!("Recording · {} min lead-in", job.pre_roll_seconds / 60),
                    "completed" => "Completed".into(),
                    "missed" => "Missed · app was not running".into(),
                    "interrupted" => "Interrupted · app closed during recording".into(),
                    "failed" => format!("Failed · {}", job.error.as_deref().unwrap_or("unknown error")),
                    other => other.to_owned(),
                };
                let mut row = widget::row::with_capacity(2)
                    .push(widget::column::with_capacity(3)
                        .push(widget::text::body(&job.title))
                        .push(widget::text::caption(format!("{} · {start}", job.channel_id)))
                        .push(widget::text::caption(state))
                        .width(Length::Fill).spacing(2));
                if job.status == "pending" {
                    row = row.push(widget::button::text("Cancel")
                        .on_press(Message::CancelScheduledRecording(job.programme_id.clone())));
                }
                scheduled_rows = scheduled_rows.push(widget::container(row.align_y(Alignment::Center)
                    .spacing(12)).padding([10, 12]));
            }
        }

        let saved_recordings = crate::recording::list_recordings();
        let saved_recording_count = saved_recordings.len();
        let mut saved_rows = widget::column::with_capacity(saved_recordings.len().max(1)).spacing(10);
        if saved_recordings.is_empty() {
            saved_rows = saved_rows.push(widget::text::caption("No saved recordings yet."));
        } else {
            for (filename, bytes) in saved_recordings {
                let active = self.recording_current_path.lock().ok()
                    .and_then(|path| path.as_ref().and_then(|path| path.file_name())
                        .and_then(|name| name.to_str()).map(|name| name == filename.as_str()))
                    .unwrap_or(false);
                let partial = filename.ends_with(".partial.ts")
                    || (filename.ends_with(".part") && !active);
                let title = filename.strip_suffix(".partial.ts")
                    .or_else(|| filename.strip_suffix(".part"))
                    .or_else(|| filename.strip_suffix(".ts")).unwrap_or(&filename);
                let row: Element<'_, Message> = if self.recording_editing.as_deref() == Some(filename.as_str()) {
                    widget::column::with_capacity(2)
                        .push(widget::text_input("Recording title", &self.recording_edit_title)
                            .on_input(Message::RecordingEditTitleChanged).width(Length::Fill))
                        .push(widget::row::with_capacity(3)
                            .push(widget::button::text("Save title").on_press(Message::SaveRecordingTitle))
                            .push(widget::button::text("Cancel").on_press(Message::CancelRecordingEdit))
                            .push(widget::button::text("Show in Files")
                                .on_press(Message::ShowRecordingInFiles(filename.clone())))
                            .spacing(8))
                        .spacing(6).into()
                } else {
                    let mut actions = widget::row::with_capacity(4).spacing(8);
                    actions = actions.push(widget::button::text("Show in Files")
                        .on_press(Message::ShowRecordingInFiles(filename.clone())));
                    if !partial && !active {
                        actions = actions.push(widget::button::text("Edit")
                            .on_press(Message::EditRecording(filename.clone())));
                    }
                    actions = actions.push(widget::button::text("Play")
                        .on_press(Message::PlayRecording(filename.clone())));
                    if !active {
                        actions = actions.push(widget::button::text("Delete")
                            .on_press(Message::DeleteRecording(filename.clone())));
                    }
                    widget::row::with_capacity(2)
                        .push(widget::column::with_capacity(3)
                            .push(widget::text::body(title.to_owned()))
                            .push(widget::text::caption(format_storage_size(bytes)))
                            .push(widget::text::caption(if active { "Recording in progress" } else if partial { "Interrupted / partial recording" } else { "Completed" }))
                            .width(Length::Fill).spacing(3))
                        .push(actions)
                        .spacing(8).align_y(Alignment::Center).into()
                };
                saved_rows = saved_rows.push(widget::container(row)
                    .padding([10, 12])
                    .width(Length::Fill)
                    .style(|_| widget::container::Style::default()
                        .background(glass_background(0.34))
                        .border(cosmic::iced::Border {
                            color: cosmic::iced::Color::from_rgba(0.72, 0.78, 0.84, 0.18),
                            width: 1.0,
                            radius: 0.0.into(),
                        })));
            }
        }

        let recording_status = self.recording_status.lock().map(|value| value.clone())
            .unwrap_or_else(|_| "Recording status unavailable".into());
        let recording_controls: Element<'_, Message> = if self.recording_active {
            widget::row::with_capacity(2)
                .push(widget::text::body(recording_status).width(Length::Fill))
                .push(widget::button::text("■  Stop recording").on_press(Message::StopRecording))
                .align_y(Alignment::Center).into()
        } else {
            widget::text::body(recording_status).into()
        };

        let mut content = widget::column::with_capacity(14)
            .push(widget::text::title1("Recordings"))
            .push(widget::text::caption(format!("{} saved recording(s) · {} series rule(s)", saved_recording_count, self.recording_rules.len())))
            .push(widget::container(widget::column::with_capacity(2)
                .push(widget::text::title3("Current recording"))
                .push(recording_controls)
                .spacing(8)
                .padding(14))
                .width(Length::Fill)
                .style(|_| widget::container::Style::default()
                    .background(glass_background(0.62))
                    .border(cosmic::iced::Border {
                        color: cosmic::iced::Color::from_rgba(0.78, 0.84, 0.90, 0.28),
                        width: 1.0,
                        radius: 0.0.into(),
                    })));
        if self.recording_playback_active {
            let filename = self.recording_playback_filename.as_deref().unwrap_or("Recording");
            let behind = self.recording_playback_cursor.lock().ok()
                .and_then(|slot| slot.as_ref().and_then(|cursor| cursor.behind_live_seconds().ok()))
                .unwrap_or(0);
            let delay = if behind == 0 {
                "At the latest recorded data".to_owned()
            } else {
                format!("Behind live · {:02}:{:02}", behind / 60, behind % 60)
            };
            let controls = widget::row::with_capacity(6)
                .push(widget::column::with_capacity(2)
                    .push(widget::text::body(filename))
                    .push(widget::text::caption(delay))
                    .width(Length::Fill).spacing(2))
                .push(widget::button::text(if self.playback_paused { "▶ Resume" } else { "Ⅱ Pause" })
                    .on_press(Message::TogglePlaybackPause))
                .push(widget::button::text("−30 s").on_press(Message::SeekRecording(-30)))
                .push(widget::button::text("+30 s").on_press(Message::SeekRecording(30)))
                .push(widget::button::text(if self.recording_playback_growing.load(Ordering::Acquire) { "Go Live" } else { "Go to End" }).on_press(Message::RecordingGoLive))
                .push(widget::button::text("Stop").on_press(Message::StopRecordingPlayback))
                .spacing(8).align_y(Alignment::Center);
            content = content.push(widget::container(controls)
                .width(Length::Fill)
                .padding([10, 12]));
        }
        let section_style = |alpha: f32| widget::container::Style::default()
            .background(glass_background(alpha));
        let scheduled_section = widget::container(
            widget::column::with_capacity(3)
                .push(widget::text::title3("Scheduled recordings"))
                .push(widget::text::caption("The app must remain running. A separate SAT>IP tuner is required; live viewing is never interrupted."))
                .push(widget::scrollable(scheduled_rows).height(Length::Fixed(160.0)))
                .spacing(8)
        ).padding(14).width(Length::Fill).style(move |_| section_style(0.54));
        let library_section = widget::container(
            widget::column::with_capacity(3)
                .push(widget::text::title3("Recording library"))
                .push(widget::text::caption("Rename completed recordings or delete completed and preserved partial recordings. Active recordings are protected."))
                .push(widget::scrollable(saved_rows).height(Length::Fixed(220.0)))
                .spacing(8)
        ).padding(14).width(Length::Fill).style(move |_| section_style(0.62));
        content = content.push(scheduled_section).push(library_section);
        if let Some(draft) = &self.series_rule_draft {
            let weekdays = vec![
                "Every day".to_owned(), "Monday".to_owned(), "Tuesday".to_owned(),
                "Wednesday".to_owned(), "Thursday".to_owned(), "Friday".to_owned(),
                "Saturday".to_owned(), "Sunday".to_owned(),
            ];
            content = content.push(widget::container(
                widget::column::with_capacity(5)
                    .push(widget::text::title3("Series recording rule"))
                    .push(widget::text::caption(format!("Channel: {}", draft.channel_id)))
                    .push(widget::text::caption("Every day is the default; choose a weekday to record only on that day. This setting can be changed later."))
                    .push(widget::text_input("Search title (remove episode-specific wording if needed)", &draft.search_title)
                        .on_input(Message::SeriesRuleSearchTitleChanged).width(Length::Fill))
                    .push(cosmic::iced::widget::pick_list(
                        weekdays, Some(draft.weekday.clone()), Message::SeriesRuleWeekdayChanged,
                    ).placeholder("Recording days").width(Length::Fill))
                    .push(widget::row::with_capacity(2)
                        .push(widget::button::text("Save rule").on_press(Message::SaveSeriesRule))
                        .push(widget::button::text("Cancel").on_press(Message::CancelSeriesRule))
                        .spacing(8))
                    .spacing(8)
            ).padding([12, 14]).width(Length::Fill));
        }
        let rules_body: Element<'_, Message> = if self.recording_rules.is_empty() {
            widget::text::body(
                "No series rules saved. Open programme information on a show and choose Record all future occurrences."
            ).into()
        } else {
            widget::scrollable(rule_rows).height(Length::Fixed(150.0)).into()
        };
        let rules_section = widget::container(
            widget::column::with_capacity(2)
                .push(widget::row::with_capacity(2)
                    .push(widget::text::title3("Series rules").width(Length::Fill))
                    .push(widget::text::caption(format!("{} saved", self.recording_rules.len())))
                    .align_y(Alignment::Center))
                .push(rules_body)
                .spacing(8)
        ).padding(14).width(Length::Fill).style(move |_| section_style(0.74));
        content = content.push(rules_section);
        let upcoming_heading = widget::column::with_capacity(2)
            .push(widget::text::title3("Upcoming recording windows"))
            .push(widget::text::caption(format!("{count} future EPG occurrence(s) · estimated storage {}", format_storage_size(total_bytes.min(u64::MAX as u128) as u64))))
            .push(widget::text::caption(format!("Estimates use {bitrate_mbps:.1} Mbps and include a 15-minute pre-roll plus a 30-minute post-roll.")));
        let upcoming_body: Element<'_, Message> = if count == 0 {
            widget::text::body(
                "No matching future EPG occurrences are currently available. Saved rules remain available for future guide updates."
            ).into()
        } else {
            widget::scrollable(upcoming_rows).height(Length::Fill).into()
        };
        let upcoming_section = widget::container(
            widget::column::with_capacity(2)
                .push(upcoming_heading)
                .push(upcoming_body)
                .spacing(8)
        ).padding(14).width(Length::Fill).height(Length::Fill)
            .style(move |_| section_style(0.66));
        content.push(upcoming_section)
            .push(widget::text::caption("Series rules automatically schedule matching future SAT>IP DVB-C programmes with a 15-minute pre-roll and 30-minute post-roll. Keep the app running for capture; recordings require a spare FRITZ!Box tuner. Manual recordings capture SAT>IP directly without transcoding."))
            .spacing(12).width(Length::Fill).height(Length::Fill).into()
    }

    fn log_page(&self) -> Element<'_, Message> {
        // Keep the UI work bounded when opening the log during live playback.
        // The complete history remains available through Copy log.
        const VISIBLE_LOG_ENTRIES: usize = 100;
        let visible_count = self.log_entries.len().min(VISIBLE_LOG_ENTRIES);
        let mut entries = widget::column::with_capacity(visible_count.max(1)).spacing(8);
        if self.log_entries.is_empty() {
            entries = entries.push(widget::text::body("No activity recorded yet."));
        } else {
            for entry in self.log_entries.iter().rev().take(VISIBLE_LOG_ENTRIES).rev() {
                entries = entries.push(widget::text::body(entry));
            }
        }
        let mut content = widget::column::with_capacity(5)
            .push(widget::text::title1("Activity log"))
            .push(widget::text::caption("Recent application and playback activity"))
            .push(widget::row::with_capacity(3)
                .push(cosmic::iced::widget::Space::new().width(Length::Fill))
                .push(widget::button::text("Copy log").on_press(Message::CopyLog))
                .push(widget::button::text("Clear log").on_press(Message::ClearLog))
                .align_y(Alignment::Center));
        if self.log_entries.len() > VISIBLE_LOG_ENTRIES {
            content = content.push(widget::text::caption(format!(
                "Showing the latest {visible_count} of {} entries. Copy log includes the complete retained history.",
                self.log_entries.len()
            )));
        }
        content
            .push(widget::scrollable(entries).height(Length::Fill))
            .spacing(12)
            .height(Length::Fill)
            .into()
    }

    fn teletext_navigation_controls(&self) -> Element<'_, Message> {
        // These are convenient page shortcuts rather than broadcaster-specific
        // Fastext links; actual coloured links are not exposed by the decoder.
        let common_pages = vec![
            "100 · Index".to_owned(),
            "101 · Help".to_owned(),
            "200 · News".to_owned(),
            "300 · Sport".to_owned(),
            "400 · Weather".to_owned(),
            "500 · TV listings".to_owned(),
            "600 · Finance".to_owned(),
            "888 · Subtitles".to_owned(),
        ];
        let selected_page = common_pages.iter()
            .find(|entry| entry.starts_with(&self.teletext_page))
            .cloned();

        widget::column::with_capacity(2)
            .push(
                widget::row::with_capacity(7)
                    .push(widget::button::text("🟥 100").on_press(Message::SetTeletextPage(100)))
                    .push(widget::button::text("🟩 200").on_press(Message::SetTeletextPage(200)))
                    .push(widget::button::text("🟨 300").on_press(Message::SetTeletextPage(300)))
                    .push(widget::button::text("🟦 400").on_press(Message::SetTeletextPage(400)))
                    .push(cosmic::iced::widget::pick_list(
                        common_pages,
                        selected_page,
                        |entry: String| {
                            entry.get(..3).and_then(|page| page.parse::<u16>().ok())
                                .map(Message::SetTeletextPage).unwrap_or(Message::Noop)
                        },
                    ).placeholder("Common pages").width(Length::Fixed(190.0)))
                    .push(widget::button::text("Page −").on_press(Message::TeletextPreviousPage))
                    .push(widget::button::text("Page +").on_press(Message::TeletextNextPage))
                    .spacing(6)
            )
            .push(
                widget::row::with_capacity(6)
                    .push(widget::button::text("Live TV").on_press(Message::ToggleTeletext))
                    .push(widget::text_input("Page number", &self.teletext_page)
                        .on_input(Message::TeletextPageChanged).width(Length::Fixed(88.0)))
                    .push(widget::button::text("Go").on_press(
                        self.teletext_page.trim().parse::<u16>().ok()
                            .filter(|page| (100..=899).contains(page))
                            .map(Message::SetTeletextPage).unwrap_or(Message::Noop)))
                    .push(widget::text_input("Subpage (optional)", &self.teletext_subpage)
                        .on_input(Message::TeletextSubpageChanged).width(Length::Fixed(150.0)))
                    .push(widget::button::text("Apply").on_press(Message::ApplyTeletextSubpage))
                    .push(widget::button::text("All subpages").on_press(Message::TeletextAllSubpages))
                    .spacing(6)
            )
            .spacing(6)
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

    fn toggle_favorite_url(&mut self, url: &str) {
        if !self.favorite_urls.insert(url.to_owned()) {
            self.favorite_urls.remove(url);
        }
        let added = self.favorite_urls.contains(url);
        self.favorite_feedback = Some((url.to_owned(), added, Instant::now()));
        self.status = match save_favorite_urls(&self.favorite_urls) {
            Ok(()) if added => "Channel added to favourites.".into(),
            Ok(()) => "Channel removed from favourites.".into(),
            Err(error) => format!("Could not save favourites: {error}"),
        };
    }

    fn move_channel_to(&mut self, page: Page, from: usize, to: usize) {
        let favorites_only = self.favorites_only;
        let favorites = &self.favorite_urls;
        if page != Page::Tv { return; }
        let channels = &mut self.tv_channels;
        if from >= channels.len() || to >= channels.len() || from == to { return; }
        let selected_url = if self.selected_channel_page == Some(page) {
            self.selected_channel.and_then(|index| channels.get(index)).map(|channel| channel.url.clone())
        } else { None };
        if favorites_only {
            let slots: Vec<usize> = channels.iter().enumerate()
                .filter(|(_, channel)| favorites.contains(&channel.url))
                .map(|(index, _)| index).collect();
            let Some(from_position) = slots.iter().position(|index| *index == from) else { return; };
            let Some(to_position) = slots.iter().position(|index| *index == to) else { return; };
            let mut visible: Vec<ChannelEntry> = slots.iter().map(|index| channels[*index].clone()).collect();
            let moved = visible.remove(from_position);
            visible.insert(to_position, moved);
            for (slot, channel) in slots.into_iter().zip(visible) { channels[slot] = channel; }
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

    fn channel_list<'a>(&'a self, channels: &'a [ChannelEntry], page: Page) -> Element<'a, Message> {
        const RAIL_WIDTH: f32 = 196.0;
        const CARD_HEIGHT: f32 = 76.0;
        const LOGO_HEIGHT: f32 = 60.0;
        // Reserve room for the PiP action inside the fixed-width channel rail.
        // Without this compact width, the action button sits beyond the rail
        // and is clipped by the scrollable viewport.
        let pip_controls_visible =
            self.playback_active && self.selected_channel_page == Some(Page::Tv);
        let card_width = if pip_controls_visible { 160.0 } else { 180.0 };
        let logo_width = if pip_controls_visible { 140.0 } else { 160.0 };

        let mut list = widget::column::with_capacity(channels.len().max(1))
            .width(Length::Fixed(RAIL_WIDTH))
            .spacing(6);
        if channels.is_empty() {
            list = list.push(widget::text::body(
                "No channels loaded. Import an M3U or M3U8 playlist to get started."
            ));
        } else {
            if self.favorites_only && !channels.iter().any(|channel| self.favorite_urls.contains(&channel.url)) {
                list = list.push(widget::text::body(
                    "No favourites yet. Right-click and hold a channel logo to add one."
                ));
            }
            for (index, channel) in channels.iter().enumerate()
                .filter(|(_, channel)| !self.favorites_only || self.favorite_urls.contains(&channel.url))
            {
                let logo: Element<'_, Message> = if let Some(path) = channel.logo.as_deref() {
                    let handle = cosmic::iced::widget::image::Handle::from_path(path.to_owned());
                    widget::container(
                        widget::image(handle)
                            .width(Length::Fixed(logo_width))
                            .height(Length::Fixed(LOGO_HEIGHT))
                            .content_fit(cosmic::iced::ContentFit::Contain)
                    )
                    .width(Length::Fixed(card_width))
                    .height(Length::Fixed(CARD_HEIGHT))
                    .center_x(Length::Fill)
                    .center_y(Length::Fill)
                    .into()
                } else {
                    widget::container(widget::text::body(&channel.name))
                        .width(Length::Fixed(card_width))
                        .height(Length::Fixed(CARD_HEIGHT))
                        .center_x(Length::Fill)
                        .center_y(Length::Fill)
                        .into()
                };
                let is_drop_target = self.drag_target == Some((page, index)) && self.drag_source.is_some();
                let is_drag_source = self.drag_source == Some((page, index));
                let accent: cosmic::iced::Color = cosmic::theme::active().cosmic().accent_color().into();
                let now = chrono::Utc::now().timestamp();
                let current_programme = self.programme_candidates(channel).into_iter()
                    .filter_map(|programme_index| self.programmes.get(programme_index))
                    .filter(|programme| programme_matches_channel(programme, channel) && programme.contains(now))
                    .max_by_key(|programme| {
                        let description = programme.description.as_deref().unwrap_or_default().trim();
                        let subtitle = programme.subtitle.as_deref().unwrap_or_default().trim();
                        (!description.is_empty(), description.len(), !subtitle.is_empty(), subtitle.len())
                    });
                let clock = |timestamp: i64| {
                    chrono::DateTime::from_timestamp(timestamp, 0)
                        .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                        .unwrap_or_else(|| "--:--".into())
                };
                let programme_line = current_programme.map(|programme| {
                    format!("Now: {} · {}–{}", programme.title, clock(programme.start), clock(programme.end))
                }).unwrap_or_else(|| "Now: Programme information unavailable".into());
                let next_programme_line = self.programme_candidates(channel).into_iter()
                    .filter_map(|programme_index| self.programmes.get(programme_index))
                    .filter(|programme| programme_matches_channel(programme, channel) && programme.start > now)
                    .min_by_key(|programme| programme.start)
                    .map(|programme| format!(
                        "Next: {} · {}–{}",
                        programme.title,
                        clock(programme.start),
                        clock(programme.end)
                    ));
                let mut tooltip_content = widget::column::with_capacity(4)
                    .push(widget::text::caption(channel.name.clone()))
                    .push(widget::text::body(programme_line));
                if let Some(next_programme_line) = next_programme_line {
                    tooltip_content = tooltip_content.push(widget::text::body(next_programme_line));
                }
                let tooltip_content = tooltip_content
                    .push(widget::text::caption("Right-click and hold to toggle favourite"))
                    .spacing(3);
                let channel_press = if page == Page::Guide { Message::GuideSelectChannel(index) } else { Message::StartChannelDrag(page, index) };
            let draggable_logo: Element<'_, Message> = widget::tooltip(
                    widget::mouse_area(logo)
                        .on_press(channel_press)
                        .on_enter(Message::HoverChannelDrop(page, index))
                        .on_release(Message::DropChannel(page, index))
                        .on_right_press(Message::FavoriteRightPress(page, channel.url.clone()))
                        .on_right_release(Message::FavoriteRightRelease(page, channel.url.clone())),
                    widget::container(tooltip_content)
                    .padding([6, 8])
                    .style(|_| widget::container::Style::default()
                        .background(glass_background(0.72))
                        .border(cosmic::iced::Border {
                            color: cosmic::iced::Color::from_rgba(1.0, 1.0, 1.0, 0.24),
                            width: 1.0,
                            radius: 0.0.into(),
                        })),
                    widget::tooltip::Position::FollowCursor,
                ).into();
                let favorite_feedback = self.favorite_feedback.as_ref()
                    .filter(|(url, _, shown)| url == &channel.url && shown.elapsed() < Duration::from_millis(1800));
                let card_content: Element<'_, Message> = if let Some((_, added, _)) = favorite_feedback {
                    let label = if *added { "★ Added to favourites" } else { "☆ Removed from favourites" };
                    let feedback = widget::container(widget::text::caption(label))
                        .padding([4, 7])
                        .style(|_| widget::container::Style::default()
                            .background(glass_background(0.72))
                            .border(cosmic::iced::Border {
                                color: cosmic::iced::Color::from_rgba(1.0, 1.0, 1.0, 0.28),
                                width: 1.0,
                                radius: 0.0.into(),
                            }));
                    cosmic::iced::widget::Stack::new()
                        .push(draggable_logo)
                        .push(widget::container(feedback)
                            .width(Length::Fill)
                            .height(Length::Fill)
                            .align_x(Alignment::End)
                            .align_y(Alignment::End)
                            .padding(4))
                        .width(Length::Fixed(card_width))
                        .height(Length::Fixed(CARD_HEIGHT))
                        .into()
                } else { draggable_logo };
                let channel_card = widget::container(card_content)
                    .width(Length::Fixed(card_width))
                    .height(Length::Fixed(CARD_HEIGHT))
                    .padding(0)
                    .style(move |_| {
                        let glass = cosmic::iced::Color::from_rgba(1.0, 1.0, 1.0, 0.34);
                        let style = widget::container::Style::default()
                            .background(cosmic::iced::Background::Color(glass))
                            .border(cosmic::iced::Border {
                                color: accent.scale_alpha(0.30),
                                width: 1.0,
                                radius: 0.0.into(),
                            });
                        if is_drop_target {
                            style.background(cosmic::iced::Background::Color(accent.scale_alpha(0.22)))
                                .border(cosmic::iced::Border { color: accent, width: 2.0, radius: 0.0.into() })
                        } else if is_drag_source {
                            style.background(cosmic::iced::Background::Color(accent.scale_alpha(0.16)))
                                .border(cosmic::iced::Border { color: accent.scale_alpha(0.75), width: 1.0, radius: 0.0.into() })
                        } else { style }
                    });
                if self.playback_active && self.selected_channel_page == Some(Page::Tv) {
                    let pip_active = self.pip_channel == Some(index);
                    // Only advertise PiP when this channel's SAT>IP server has
                    // an idle tuner. This is a non-reserving snapshot; StartPip
                    // still uses try_tune() to handle races safely.
                    let spare_tuner = if pip_active {
                        false
                    } else {
                        let pip_url = if self.prefer_hd {
                            channel.hd_url.as_deref().unwrap_or(&channel.url)
                        } else {
                            channel.sd_url.as_deref().unwrap_or(&channel.url)
                        };
                        Url::parse(pip_url).ok()
                            .and_then(|url| {
                                let host = url.host_str()?.parse::<IpAddr>().ok()?;
                                let server = SocketAddr::new(host, url.port().unwrap_or(554));
                                self.tuner_pools.lock().ok()
                                    .and_then(|pools| pools.get(&server).map(|pool| pool.available() > 0))
                            })
                            .unwrap_or(false)
                    };
                    if pip_active || (spare_tuner && self.selected_channel != Some(index)) {
                        let add_pip = widget::button::text(if pip_active { "✓" } else { "+" })
                            .on_press(Message::StartPip(index))
                            .width(Length::Fixed(28.0))
                            .height(Length::Fixed(CARD_HEIGHT));
                        list = list.push(widget::row::with_capacity(2)
                            .push(channel_card)
                            .push(add_pip)
                            .spacing(4)
                            .align_y(Alignment::Center));
                    } else {
                        list = list.push(channel_card);
                    }
                } else {
                    list = list.push(channel_card);
                }
            }
        }

        widget::scrollable(list).into()
    }

    fn channel_page<'a>(
        &'a self,
        channels: &'a [ChannelEntry],
        toolbar: Element<'a, Message>,
        mut playbar: Option<Element<'a, Message>>,
        status: Option<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        const RAIL_WIDTH: f32 = 196.0;
        let list = self.channel_list(channels, Page::Tv);
        
        // Keep programme details as a temporary overlay on the video. The
        // persistent area beneath the picture is reserved for playback progress
        // and transport controls, never a second copy of the EPG guide.
        self.programme_info_sidecar.store(false, Ordering::Release);
        let mut preview: Element<'a, Message> = self.tv_preview(false);
        if self.fullscreen_infobar_visible {
            if let Some(playbar) = playbar.take() {
                let overlay: Element<'_, Message> = widget::container(playbar)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .align_y(Alignment::End)
                    .padding(12)
                    .into();
                preview = cosmic::iced::widget::Stack::new()
                    .push(preview)
                    .push(overlay)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into();
            }
        }

        // The channel browser is a full-height left rail. All TV workspace
        // controls and the live picture occupy the flexible area to its right.
        let mut right = widget::column::with_capacity(8)
            .push(toolbar);
        // Keep the live picture at the top, then place the playback progress
        // and play controls directly beneath it when not in fullscreen mode.
        right = right.push(widget::container(preview)
            .width(Length::Fill)
            .height(Length::FillPortion(8))
            .center_x(Length::Fill)
            .align_y(Alignment::Start));
        if !self.fullscreen_infobar_visible {
            if let Some(playbar) = playbar.take() {
                right = right.push(playbar);
            }
        }
        right = right.push(self.tv_page_heading());
        if let Some(status) = status { right = right.push(status); }
        widget::row::with_capacity(2)
            .push(widget::container(list)
                .width(Length::Fixed(RAIL_WIDTH))
                .height(Length::Fill))
            .push(widget::container(right)
                .width(Length::Fill)
                .height(Length::Fill)
                .padding([0, 0, 0, 12]))
            .spacing(0)
            .height(Length::Fill)
            .into()
    }
    fn tv_preview(&self, sidecar: bool) -> Element<'_, Message> {
        let preview_content: Element<'_, Message> = if self.teletext_visible {
            if let Some(tiles) = &self.teletext_image {
                video_image_view(tiles)
            } else {
                widget::container(widget::text::body(format!(
                    "Waiting for broadcast Teletext page {}…",
                    self.teletext_page
                )))
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill)
                    .style(|_| widget::container::Style::default()
                        .background(cosmic::iced::Background::Color(
                            cosmic::iced::Color::from_rgba(0.10, 0.12, 0.15, 0.48)
                        )))
                    .into()
            }
        } else if let Some(frame) = &self.video_frame {
            video_shader_view(frame, true, self.video_edge_crop_px)
        } else {
            widget::container(cosmic::iced::widget::Space::new())
                .width(Length::Fill)
                .height(Length::Fill)
                .style(|_| widget::container::Style::default()
                    .background(cosmic::iced::Background::Color(
                        cosmic::iced::Color::from_rgba(0.10, 0.12, 0.15, 0.48)
                    )))
                .into()
        };

        let mut preview_stack = cosmic::iced::widget::Stack::new()
            .push(preview_content)
            .width(Length::Fill)
            .height(Length::Fill);
        if self.playback_active
            && self.selected_channel_page == Some(Page::Tv)
            && (self.video_frame.is_none()
                || self.last_video_frame_at.is_none_or(|at| at.elapsed() >= Duration::from_secs(3)))
        {
            let channel = self.selected_channel.and_then(|index| self.tv_channels.get(index));
            const BUFFER_SPINNER: [&str; 8] = ["◐", "◓", "◑", "◒", "◐", "◓", "◑", "◒"];
            let paused = self.playback_paused;
            let mut indicator = widget::column::with_capacity(3).spacing(8)
                .align_x(Alignment::Center)
                .push(widget::text::title1(if paused { "Ⅱ" } else { BUFFER_SPINNER[self.buffering_animation_frame % BUFFER_SPINNER.len()] }))
                .push(widget::text::title3(if paused { "Paused" } else if self.video_frame.is_some() { "Rebuffering…" } else { "Buffering…" }));
            if let Some(path) = channel.and_then(|channel| channel.logo.as_ref()) {
                indicator = indicator.push(widget::image(cosmic::iced::widget::image::Handle::from_path(path.clone()))
                    .width(Length::Fixed(150.0)).height(Length::Fixed(84.0)));
            } else if let Some(channel) = channel {
                indicator = indicator.push(widget::text::title2(&channel.name));
            }
            let logo_panel = widget::container(indicator)
                .padding([16, 22])
                .width(Length::Shrink)
                .style(|_| widget::container::Style::default()
                    .background(glass_background(0.66))
                    .border(cosmic::iced::Border {
                        color: cosmic::iced::Color::from_rgba(0.72, 0.78, 0.84, 0.24),
                        width: 1.0,
                        radius: 0.0.into(),
                    }));
            let overlay: Element<'_, Message> = widget::container(logo_panel)
                .width(Length::Fill).height(Length::Fill)
                .center_x(Length::Fill).center_y(Length::Fill)
                .into();
            preview_stack = preview_stack.push(overlay);
        }
        if let Some(frame) = &self.pip_frame {
            let pip_content = video_shader_view(frame, false, self.video_edge_crop_px);
            let pip_label = self.pip_channel.and_then(|index| self.tv_channels.get(index))
                .map(|channel| channel.name.clone()).unwrap_or_else(|| "PiP".into());
            let pip_panel: Element<'_, Message> = widget::container(
                widget::column::with_capacity(2)
                    .push(widget::row::with_capacity(2)
                        .push(widget::text::caption(pip_label).width(Length::Fill))
                        .push(widget::button::text("×").on_press(Message::StopPip))
                        .align_y(Alignment::Center))
                    .push(widget::container(pip_content).width(Length::Fixed(320.0)).height(Length::Fixed(180.0)))
                    .spacing(4)
            ).padding(6).style(|_| widget::container::Style::default()
                .background(glass_background(0.62))
                .border(cosmic::iced::Border {
                    color: cosmic::iced::Color::from_rgba(1.0, 1.0, 1.0, 0.30),
                    width: 1.0,
                    radius: 0.0.into(),
                })).into();
            let pip_overlay: Element<'_, Message> = widget::container(pip_panel)
                .width(Length::Fill).height(Length::Fill)
                .align_x(Alignment::End).align_y(Alignment::Start).padding(12).into();
            preview_stack = preview_stack.push(pip_overlay);
        }
        if self.volume_indicator_until.is_some_and(|deadline| Instant::now() < deadline) {
            let percent = (self.volume * 100.0).round() as u32;
            let filled = ((percent as usize * 16) / 100).min(16);
            let meter = format!("{}{}", "▰".repeat(filled), "▱".repeat(16 - filled));
            let indicator: Element<'_, Message> = widget::container(
                widget::text::title3(format!("{}  {percent}%  {meter}", if self.muted { "🔇" } else { "🔊" }))
            )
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
        let info_visible = self.programme_info_visible
            && self.selected_channel_page == Some(Page::Tv);
        if info_visible && !sidecar {
            let overlay: Element<'_, Message> = widget::container(self.programme_info_overlay())
                .width(Length::Fill)
                .height(Length::Fill)
                .align_y(Alignment::End)
                .into();
            preview_stack = preview_stack.push(overlay);
        }
        let video: Element<'_, Message> = widget::container(preview_stack)
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .align_y(Alignment::Start)
            .into();
        // Programme details remain an overlay on the live picture; the
        // playback bar is laid out by channel_page beneath the video.
        let _ = sidecar;
        video
    }

    fn guide_page(&self) -> Element<'_, Message> {
        widget::responsive(move |size| {
        let now = chrono::Utc::now().timestamp();
        let hour = now.div_euclid(3600) * 3600;
        let window_start = hour.saturating_add(self.guide_time_offset_hours.saturating_mul(3600));
        let window_hours = 4i64;
        let window_end = window_start.saturating_add(window_hours * 3600);
        // Use the entire available window width for the four-hour grid.
        // Keep a fixed channel column and distribute the remaining width evenly.
        let timeline_width = (size.width - 214.0).max(480.0);
        let pixels_per_hour = timeline_width / window_hours as f32;
        let query = self.guide_search.trim().to_lowercase();
        let range_label = |timestamp: i64| {
            chrono::DateTime::from_timestamp(timestamp, 0)
                .map(|dt| dt.with_timezone(&chrono::Local).format("%a %d %b · %H:%M").to_string())
                .unwrap_or_else(|| "Time unavailable".into())
        };
        let mut rows = widget::column::with_capacity(self.tv_channels.len()).spacing(3);
        let mut shown = 0usize;

        if self.tv_channels.is_empty() {
            rows = rows.push(widget::text::body("No TV channels loaded. Import an M3U or M3U8 playlist in Settings."));
        } else {
            for (channel_index, channel) in self.tv_channels.iter().enumerate() {
                let candidate_indices = self.programme_candidates(channel);
                let mut programmes: Vec<usize> = candidate_indices.into_iter().filter(|index| {
                    let p = &self.programmes[*index];
                    programme_matches_channel(p, channel) && p.end > window_start && p.start < window_end
                }).collect();
                programmes.sort_by_key(|index| self.programmes[*index].start);

                let searchable = format!("{} {} {}", channel.name, channel.detail,
                    programmes.iter().map(|index| self.programmes[*index].title.as_str()).collect::<Vec<_>>().join(" ")).to_lowercase();
                if !query.is_empty() && !searchable.contains(&query) { continue; }
                shown += 1;

                let mut timeline = widget::row::with_capacity(programmes.len().saturating_mul(2).saturating_add(1))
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
                    if block_start >= visible_end { continue; }
                    if block_start > cursor {
                        let gap = ((block_start - cursor) as f32 / 3600.0 * pixels_per_hour).max(0.0);
                        timeline = timeline.push(widget::Space::new().width(Length::Fixed(gap)));
                    }
                    let width = ((visible_end - block_start).max(0) as f32 / 3600.0 * pixels_per_hour).max(12.0);
                    let start_label = chrono::DateTime::from_timestamp(programme.start, 0)
                        .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                        .unwrap_or_else(|| "--:--".into());
                    let end_label = chrono::DateTime::from_timestamp(programme.end, 0)
                        .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                        .unwrap_or_else(|| "--:--".into());
                    let is_current = programme.contains(now);
                    let progress = if is_current {
                        (now.saturating_sub(programme.start) as f64 / programme.duration_seconds().max(1) as f64).clamp(0.0, 1.0) as f32
                    } else { 0.0 };
                    let active_schedule = self.scheduled_recordings.iter().find(|job|
                        job.programme_id == programme.id
                            && matches!(job.status.as_str(), "pending" | "starting" | "recording")
                    );
                    let schedule_controls: Element<'_, Message> = if let Some(job) = active_schedule {
                        let label = if job.status == "pending" {
                            let remaining = job.starts_at.saturating_sub(job.pre_roll_seconds)
                                .saturating_sub(now).max(0);
                            format!("Scheduled · starts in {}:{:02}", remaining / 60, remaining % 60)
                        } else { "Recording in progress".into() };
                        widget::text::caption(label).into()
                    } else {
                        widget::row::with_capacity(3)
                            .push(widget::button::text("Remind")
                                .on_press(Message::SetReminder(programme_index)))
                            .push(widget::button::text("Record · −15m / +30m")
                                .on_press(Message::ScheduleRecording(programme_index, 900)))
                            .spacing(4).into()
                    };
                    let card = widget::column::with_capacity(4)
                        .push(widget::button::text(&programme.title)
                            .on_press(Message::GuideSelectChannel(channel_index)))
                        .push(widget::text::caption(format!("{start_label}–{end_label}")))
                        .push(schedule_controls);
                    // The current programme's card background itself is the
                    // progress indicator: it gradually blends from the neutral
                    // card colour toward the active COSMIC accent as playback
                    // advances. This avoids a separate bar in the guide.
                    let accent: cosmic::iced::Color = cosmic::theme::active().cosmic().accent_color().into();
                    let progress_background = cosmic::iced::Color::from_rgba(
                        0.14 + (accent.r - 0.14) * progress,
                        0.17 + (accent.g - 0.17) * progress,
                        0.20 + (accent.b - 0.20) * progress,
                        0.72,
                    );
                    let programme_surface = if is_current {
                        progress_background.scale_alpha(0.78)
                    } else {
                        cosmic::iced::Color::from_rgba(0.18, 0.21, 0.25, 0.48)
                    };
                    timeline = timeline.push(widget::container(card.spacing(2))
                        .width(Length::Fixed(width - 4.0))
                        .height(Length::Fill)
                        .padding([5, 5])
                        .style(move |_| widget::container::Style::default()
                            .background(cosmic::iced::Background::Color(programme_surface))));
                    cursor = cursor.max(visible_end);
                }
                if cursor < window_end {
                    let gap = ((window_end - cursor) as f32 / 3600.0 * pixels_per_hour).max(0.0);
                    timeline = timeline.push(widget::Space::new().width(Length::Fixed(gap)));
                }
                let timeline_cell = widget::container(timeline)
                    .width(Length::Fixed(timeline_width))
                    .height(Length::Fixed(124.0))
                    .style(|_| widget::container::Style::default()
                        .background(cosmic::iced::Background::Color(
                            cosmic::iced::Color::from_rgba(0.14, 0.17, 0.21, 0.38)
                        )));
                rows = rows.push(widget::container(timeline_cell)
                    .padding([4, 6]).width(Length::Fill)
                    .style(|_| widget::container::Style::default()
                        .background(cosmic::iced::Background::Color(
                            cosmic::iced::Color::from_rgba(0.10, 0.12, 0.14, 0.12)
                        ))));
            }
        }

        let mut time_axis = widget::row::with_capacity(window_hours as usize);
        for step in 0..window_hours {
            let timestamp = window_start + step * 3600;
            let label = chrono::DateTime::from_timestamp(timestamp, 0)
                .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
                .unwrap_or_else(|| "--:--".into());
            time_axis = time_axis.push(widget::container(widget::text::caption(label))
                .width(Length::Fixed(pixels_per_hour))
                .padding([4, 2]));
        }

        let mut content = widget::column::with_capacity(7)
            .push(widget::text::title1("Programme guide"))
            .push(widget::text::caption(format!(
                "{shown} channel(s) · {} to {} · XMLTV and DVB EIT",
                range_label(window_start), range_label(window_end)
            )))
            .push(widget::row::with_capacity(4)
                .push(widget::button::text("Earlier").on_press(Message::GuideTimeChanged(self.guide_time_offset_hours.saturating_sub(window_hours))))
                .push(widget::button::text("Now").on_press(Message::GuideTimeChanged(0)))
                .push(widget::button::text("Later").on_press(Message::GuideTimeChanged(self.guide_time_offset_hours.saturating_add(window_hours))))
                .push(widget::button::text(if self.guide_search_visible { "Hide search" } else { "Search" })
                    .on_press(Message::ToggleGuideSearch))
                .spacing(8))
            .spacing(8)
            .height(Length::Fill);
        if self.guide_search_visible {
            content = content.push(
                widget::text_input("Search channels or programmes…", &self.guide_search)
                    .on_input(Message::GuideSearchChanged)
                    .width(Length::Fill)
            );
        }
        content = content
            .push(time_axis)
            .push(widget::scrollable(rows).height(Length::Fill));
        if shown == 0 {
            content = content.push(widget::text::body("No channels or programmes match this search in the selected time window."));
        }
        let guide_channels = self.channel_list(&self.tv_channels, Page::Guide);
        widget::row::with_capacity(2)
            .push(widget::container(guide_channels)
                .width(Length::Fixed(196.0))
                .height(Length::Fill))
            .push(widget::container(content)
                .width(Length::Fill)
                .height(Length::Fill)
                .padding([0, 0, 0, 12]))
            .spacing(0)
            .height(Length::Fill)
            .into()
        })
        .into()
    }

    fn settings_page(&self) -> Element<'_, Message> {
        let interface = widget::column::with_capacity(3)
            .push(widget::row::with_capacity(2)
                .push(widget::checkbox(self.log_tab_visible).on_toggle(Message::SetLogTabVisible))
                .push(widget::text::body("Show Log tab in the navigation bar"))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::row::with_capacity(2)
                .push(widget::checkbox(self.teletext_enabled).on_toggle(Message::SetTeletextEnabled))
                .push(widget::text::body("Show Teletext controls and navigation options"))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::row::with_capacity(2)
                .push(widget::checkbox(self.status_bar_visible).on_toggle(Message::SetStatusBarVisible))
                .push(widget::text::body("Show status bar at the bottom of the window"))
                .spacing(8).align_y(Alignment::Center))
            .spacing(10);

        let timeshift_location: Element<'_, Message> = if self.timeshift_in_memory {
            widget::text::body("RAM location: /dev/shm/cosmic-fritz-tv-timeshift").into()
        } else {
            widget::text_input("/path/to/timeshift", &self.timeshift_directory)
                .on_input(Message::TimeshiftDirectoryChanged)
                .width(Length::Fill)
                .into()
        };

        let playback = widget::column::with_capacity(24)
            .push(widget::row::with_capacity(2)
                .push(widget::checkbox(self.timeshift_enabled).on_toggle(Message::SetTimeshiftEnabled))
                .push(widget::text::body("Enable timeshift (continuously retains live TV for rewind/pause)"))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::row::with_capacity(2)
                .push(widget::checkbox(self.timeshift_in_memory).on_toggle(Message::SetTimeshiftInMemory))
                .push(widget::text::body("Use RAM-backed storage (tmpfs; up to 8 GiB, no continuous SSD writes)"))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::row::with_capacity(3)
                .push(widget::text_input("500", &self.network_buffer_ms)
                    .on_input(Message::NetworkBufferChanged)
                    .width(Length::Fixed(110.0)))
                .push(widget::button::text("Wired · 500 ms")
                    .on_press(Message::NetworkBufferChanged("500".into())))
                .push(widget::button::text("Wi-Fi · 900 ms")
                    .on_press(Message::NetworkBufferChanged("900".into())))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::text::caption("SAT>IP RTP jitter delay. This is how long GStreamer can wait for reordered or delayed network packets before declaring them late. A larger value tolerates more Wi-Fi jitter but adds channel-start and live latency; a smaller value responds faster but is less forgiving of packet delay. Recommended starting points: 500 ms wired, 900 ms Wi-Fi. It does not change picture resolution or bitrate. Changes apply on the next channel tune."))
            .push(widget::divider::horizontal::default())
            .push(widget::text::title3("Picture edge crop"))
            .push(widget::row::with_capacity(5)
                .push(widget::button::text(if self.video_edge_crop_px == 0 { "✓ Off" } else { "Off" })
                    .on_press(Message::VideoEdgeCropChanged(0)))
                .push(widget::button::text(if self.video_edge_crop_px == 2 { "✓ 2 px" } else { "2 px" })
                    .on_press(Message::VideoEdgeCropChanged(2)))
                .push(widget::button::text(if self.video_edge_crop_px == 4 { "✓ 4 px" } else { "4 px" })
                    .on_press(Message::VideoEdgeCropChanged(4)))
                .push(widget::button::text(if self.video_edge_crop_px == 6 { "✓ 6 px" } else { "6 px" })
                    .on_press(Message::VideoEdgeCropChanged(6)))
                .push(widget::button::text(if self.video_edge_crop_px == 8 { "✓ 8 px" } else { "8 px" })
                    .on_press(Message::VideoEdgeCropChanged(8)))
                .spacing(6).align_y(Alignment::Center))
            .push(widget::text::caption("Crops a narrow strip from the top and bottom edges of the displayed picture to hide broadcast-line noise or unstable edge pixels. This is a display-only crop: the decoded stream, audio, recordings and source resolution are unchanged. Start with 2 or 4 pixels; increase only if flicker remains. Off preserves every source row. The crop is applied immediately."))
            .push(widget::divider::horizontal::default())
            .push(widget::text::title3("Deinterlacing"))
            .push(widget::text::caption("Broadcast TV often sends interlaced pictures: alternating fields contain different moments in time. Deinterlacing reconstructs a progressive frame for the display. The choice affects fine horizontal detail, moving edges, combing and CPU use; it does not upscale the source or invent lost resolution."))
            .push(widget::text::body("Processing mode"))
            .push(widget::row::with_capacity(2)
                .push(widget::button::text(if self.deinterlace_mode == "auto" { "✓ Automatic" } else { "Automatic" })
                    .on_press(Message::DeinterlaceModeChanged("auto".into())))
                .push(widget::button::text(if self.deinterlace_mode == "auto-strict" { "✓ Strict automatic" } else { "Strict automatic" })
                    .on_press(Message::DeinterlaceModeChanged("auto-strict".into())))
                .spacing(6).align_y(Alignment::Center))
            .push(widget::row::with_capacity(2)
                .push(widget::button::text(if self.deinterlace_mode == "interlaced" { "✓ Force deinterlace" } else { "Force deinterlace" })
                    .on_press(Message::DeinterlaceModeChanged("interlaced".into())))
                .push(widget::button::text(if self.deinterlace_mode == "disabled" { "✓ Off" } else { "Off" })
                    .on_press(Message::DeinterlaceModeChanged("disabled".into())))
                .spacing(6).align_y(Alignment::Center))
            .push(widget::text::caption("Automatic uses GStreamer's best-effort detection of interlaced stream flags and is a good choice for mixed progressive/interlaced playlists. Strict automatic only processes streams explicitly marked interlaced. Force deinterlace processes every frame, even if the broadcaster marks it progressive; this is the current live-TV default because it avoids missing interlaced content with unreliable flags, but it can soften genuinely progressive video. Off passes fields through untouched; it may look crisp on progressive channels but interlaced channels can show comb-like edges and uneven motion."))
            .push(widget::text::body("Deinterlacing algorithm"))
            .push(widget::row::with_capacity(3)
                .push(widget::button::text(if self.deinterlace_method == "yadif" { "✓ YADIF" } else { "YADIF" })
                    .on_press(Message::DeinterlaceMethodChanged("yadif".into())))
                .push(widget::button::text(if self.deinterlace_method == "tomsmocomp" { "✓ TomsMoComp" } else { "TomsMoComp" })
                    .on_press(Message::DeinterlaceMethodChanged("tomsmocomp".into())))
                .push(widget::button::text(if self.deinterlace_method == "greedyh" { "✓ GreedyH" } else { "GreedyH" })
                    .on_press(Message::DeinterlaceMethodChanged("greedyh".into())))
                .spacing(6).align_y(Alignment::Center))
            .push(widget::row::with_capacity(3)
                .push(widget::button::text(if self.deinterlace_method == "greedyl" { "✓ GreedyL" } else { "GreedyL" })
                    .on_press(Message::DeinterlaceMethodChanged("greedyl".into())))
                .push(widget::button::text(if self.deinterlace_method == "linear" { "✓ Linear" } else { "Linear" })
                    .on_press(Message::DeinterlaceMethodChanged("linear".into())))
                .push(widget::button::text(if self.deinterlace_method == "scalerbob" { "✓ Bob" } else { "Bob" })
                    .on_press(Message::DeinterlaceMethodChanged("scalerbob".into())))
                .spacing(6).align_y(Alignment::Center))
            .push(widget::text::caption("YADIF is the recommended default: an adaptive spatial/temporal algorithm that balances fine detail, moving edges and processing cost. TomsMoComp uses motion search to reconstruct moving areas and can retain detail, but is more computationally demanding. GreedyH is an advanced motion-adaptive detector; GreedyL is its simpler, lighter variant. Linear interpolates missing lines with low processing cost, but tends to soften small lettering and thin horizontal detail. Bob (scalerbob) doubles lines from each field for fluid field-rate motion; it is simple and can look softer or show line twitter. The best result depends on the broadcaster's field flags and content. Changes are saved immediately and take effect on the next channel tune."))
            .push(widget::text::body("Field order"))
            .push(widget::row::with_capacity(3)
                .push(widget::button::text(if self.deinterlace_field_order == "auto" { "✓ Automatic" } else { "Automatic" })
                    .on_press(Message::DeinterlaceFieldOrderChanged("auto".into())))
                .push(widget::button::text(if self.deinterlace_field_order == "tff" { "✓ Top first" } else { "Top first" })
                    .on_press(Message::DeinterlaceFieldOrderChanged("tff".into())))
                .push(widget::button::text(if self.deinterlace_field_order == "bff" { "✓ Bottom first" } else { "Bottom first" })
                    .on_press(Message::DeinterlaceFieldOrderChanged("bff".into())))
                .spacing(6).align_y(Alignment::Center))
            .push(widget::text::caption("Field order describes which alternating picture field was captured first. Automatic lets GStreamer use the stream metadata and is correct for most channels. If motion looks like it judders or edges comb despite the right algorithm, try Top first or Bottom first; the wrong choice can make motion look worse. Leave this on Automatic unless you have a channel-specific problem. This is separate from the processing mode above."))
            .push(widget::text::title3("Timeshift storage"))
            .push(widget::row::with_capacity(2)
                .push(timeshift_location)
                .push(widget::text_input(if self.timeshift_in_memory { "1–8 GiB" } else { "1–16 GiB" }, &self.timeshift_capacity_gib)
                    .on_input(Message::TimeshiftCapacityChanged)
                    .width(Length::Fixed(80.0)))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::button::text("Apply timeshift storage settings")
                .on_press(Message::ApplyTimeshiftSettings))
            .push(widget::text::caption(if self.timeshift_in_memory {
                "RAM mode stores the circular rewind buffer in Linux /dev/shm (tmpfs), allocating memory as data arrives rather than reserving the full amount. The configured limit is capped at 8 GiB and is also constrained by your system's /dev/shm size and available memory. Buffer contents are temporary and disappear when the system restarts; permanent recordings remain on disk. Changes apply on the next channel tune."
            } else {
                "Disk mode writes the live transport stream to a bounded circular cache so you can rewind and pause live TV. Disable timeshift to avoid continuous buffer writes; playback then goes directly from the network to the player and rewind/start-of-buffer controls are unavailable. Changes apply on the next channel tune."
            }))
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
            .push(widget::button::text(if self.logo_download_active { "Downloading logos…" } else { "Download all channel logos" })
                .on_press(Message::DownloadAllChannelLogos))
            .push(widget::text::caption(if self.logo_download_active {
                let (done, total) = self.logo_download_progress.lock().map(|progress| *progress).unwrap_or((0, 0));
                format!("Downloading and caching logos: {done} of {total} channels checked ({}%).", if total > 0 { done.saturating_mul(100) / total } else { 0 })
            } else { "Downloads and caches available logos for all imported TV channels.".into() }))
            .push(widget::text::caption("Logos are reused in the channel list, guide and on-screen programme information."))
            .spacing(8);

        let sources = widget::column::with_capacity(10)
            .push(widget::text::body("Discover your FRITZ!Box SAT>IP server automatically or enter its LAN address. Import its HD and SD channel lists directly, or use a saved M3U/M3U8 file."))
            .push(widget::row::with_capacity(2)
                .push(widget::button::text("Discover FRITZ!Box").on_press(Message::DiscoverFritzBox))
                .push(widget::button::text("Import M3U / M3U8…").on_press(Message::ImportPlaylist))
                .spacing(10))
            .push(widget::text::caption(if self.fritzbox_discovery_active {
                "Discovery running · sending SSDP queries and collecting replies…"
            } else {
                "Discovery checks the local network using SSDP, then tries fritz.box DNS if no SAT>IP response is found."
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
            .push(widget::text::body("Import an XMLTV guide to add programme listings and reminders. DVB EIT can also be collected in the background by scanning each unique SAT>IP multiplex. The scanner releases its tuner after each sweep and never pre-empts live playback."))
            .push(widget::button::text("Import XMLTV…").on_press(Message::ImportEpg))
            .push(widget::row::with_capacity(2)
                .push(widget::checkbox(self.epg_scan_during_live).on_toggle(Message::SetEpgScanDuringLive))
                .push(widget::text::body("Continue EPG scanning during live TV when enough spare tuners are available"))
                .spacing(8).align_y(Alignment::Center))
            .push(widget::text::caption("When enabled, the scanner may use a separate tuner during playback only when the server reports at least three tuners. It always uses try_tune(), yields when no tuner is free, and never takes a tuner from live playback. This leaves capacity for live channel changes and another tuner task."))
            .spacing(8);

        let sections = widget::column::with_capacity(6)
            .push(settings_section("INTERFACE", "Navigation, accessibility and on-screen controls", interface.into()))
            .push(settings_section("PLAYBACK", "Network buffering and stream stability", playback.into()))
            .push(settings_section("RECORDING STORAGE", "Recording list behaviour, estimates and retention preferences", recordings.into()))
            .push(settings_section("CHANNEL ARTWORK", "Logos and cached channel images", artwork.into()))
            .push(settings_section("TV SOURCES", "FRITZ!Box SAT>IP servers and M3U playlists", sources.into()))
            .push(settings_section("PROGRAMME GUIDE", "EPG imports and background guide collection", guide.into()))
            .spacing(14);

        widget::scrollable(widget::column::with_capacity(3)
            .push(widget::text::title1("Settings"))
            .push(widget::text::caption("Application behaviour, playback, recordings and TV sources"))
            .push(sections.spacing(14))
            .spacing(12))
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
            .spacing(12)
    )
    .width(Length::Fill)
    .padding([14, 16])
    .style(|_| widget::container::Style::default()
        .background(glass_background(0.50)))
    .into()
}

/// Render decoded broadcast frames directly into a persistent WGPU texture.
/// The shader preserves the source raster and applies DVB pixel-aspect correction
/// without a per-frame CPU resample or Iced image allocation.

#[derive(Debug, Clone)]
struct VideoProgram {
    frame: VideoFrame,
    top_aligned: bool,
    edge_crop_px: u8,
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
        VideoPrimitive { frame: self.frame.clone(), top_aligned: self.top_aligned, edge_crop_px: self.edge_crop_px }
    }
}

#[derive(Debug, Clone)]
struct VideoPrimitive {
    frame: VideoFrame,
    top_aligned: bool,
    edge_crop_px: u8,
}

struct VideoGpuFrame {
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    uniform_buffer: wgpu::Buffer,
    texture_size: (u32, u32),
    last_uploaded_frame: Option<(u64, usize)>,
}

struct VideoPipeline {
    render_pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    target_srgb: bool,
    frames: HashMap<u64, VideoGpuFrame>,
}

impl cosmic::iced::widget::shader::Pipeline for VideoPipeline {
    fn new(
        device: &wgpu::Device,
        _queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
    ) -> Self {
        const SHADER: &str = r#"
struct VideoUniforms {
    screen_aspect: f32,
    image_aspect: f32,
    top_aligned: f32,
    target_srgb: f32,
    crop_y_fraction: f32,
    padding0: f32,
    padding1: f32,
    padding2: f32,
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

fn linear_to_srgb(value: f32) -> f32 {
    if (value <= 0.0031308) { return value * 12.92; }
    return 1.055 * pow(max(value, 0.0), 1.0 / 2.4) - 0.055;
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
    uv.y = video_uniforms.crop_y_fraction + uv.y * (1.0 - 2.0 * video_uniforms.crop_y_fraction);
    if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0) {
        // Letterbox areas use the same translucent glass tint as the surrounding UI.\n        return vec4<f32>(0.16, 0.19, 0.22, 0.58);
    }
    var rgba = textureSample(video_texture, video_sampler, uv);
    if (video_uniforms.target_srgb < 0.5) {
        rgba = vec4<f32>(
            linear_to_srgb(rgba.r),
            linear_to_srgb(rgba.g),
            linear_to_srgb(rgba.b),
            rgba.a
        );
    }
    return rgba;
}
"#;

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("COSMIC FRITZ TV RGBA video layout"),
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
            label: Some("COSMIC FRITZ TV RGBA video shader"),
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
                module: &shader, entry_point: Some("vs_main"),
                compilation_options: Default::default(), buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader, entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format, blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        Self {
            render_pipeline,
            bind_group_layout,
            sampler,
            target_srgb: matches!(format, wgpu::TextureFormat::Bgra8UnormSrgb | wgpu::TextureFormat::Rgba8UnormSrgb),
            frames: HashMap::new(),
        }
    }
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
        if width == 0 || height == 0 { return; }
        let expected_len = width as usize * height as usize * 4;
        if self.frame.pixels.len() != expected_len { return; }

        let stream_id = self.frame.stream_id;
        let needs_resources = pipeline.frames.get(&stream_id)
            .map_or(true, |frame| frame.texture_size != (width, height));
        if needs_resources {
            if !pipeline.frames.contains_key(&stream_id) && pipeline.frames.len() >= 4 {
                if let Some(oldest_key) = pipeline.frames.keys().copied().find(|key| *key != stream_id) {
                    pipeline.frames.remove(&oldest_key);
                }
            }
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("COSMIC FRITZ TV RGBA frame"),
                size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
                mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("COSMIC FRITZ TV per-stream video uniforms"),
                size: 32,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("COSMIC FRITZ TV per-stream video bind group"),
                layout: &pipeline.bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&pipeline.sampler) },
                    wgpu::BindGroupEntry { binding: 2, resource: uniform_buffer.as_entire_binding() },
                ],
            });
            pipeline.frames.insert(stream_id, VideoGpuFrame {
                texture, bind_group, uniform_buffer, texture_size: (width, height), last_uploaded_frame: None,
            });
        }

        let Some(resources) = pipeline.frames.get_mut(&stream_id) else { return; };
        let frame_identity = (self.frame.sequence, Arc::as_ptr(&self.frame.pixels) as usize);
        if resources.last_uploaded_frame != Some(frame_identity) {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &resources.texture, mip_level: 0,
                    origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All,
                },
                self.frame.pixels.as_slice(),
                wgpu::TexelCopyBufferLayout {
                    offset: 0, bytes_per_row: Some(width * 4), rows_per_image: Some(height),
                },
                wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            );
            resources.last_uploaded_frame = Some(frame_identity);
        }

        let screen_aspect = (bounds.width / bounds.height.max(1.0)).max(0.001);
        let crop_px = self.edge_crop_px.min((height.saturating_sub(2) / 2) as u8) as f32;
        let crop_fraction = crop_px / height.max(1) as f32;
        let visible_height = (height as f32 - 2.0 * crop_px).max(1.0);
        let image_aspect = (width as f32 * self.frame.par_n.max(1) as f32
            / self.frame.par_d.max(1) as f32) / visible_height;
        let values = [
            screen_aspect, image_aspect,
            if self.top_aligned { 1.0 } else { 0.0 },
            if pipeline.target_srgb { 1.0 } else { 0.0 },
            crop_fraction, 0.0, 0.0, 0.0,
        ];
        let mut uniform = [0u8; 32];
        for (index, value) in values.into_iter().enumerate() {
            uniform[index * 4..index * 4 + 4].copy_from_slice(&value.to_ne_bytes());
        }
        queue.write_buffer(&resources.uniform_buffer, 0, &uniform);
    }

    fn draw(
        &self,
        pipeline: &Self::Pipeline,
        render_pass: &mut wgpu::RenderPass<'_>,
    ) -> bool {
        let Some(resources) = pipeline.frames.get(&self.frame.stream_id) else { return false; };
        render_pass.set_pipeline(&pipeline.render_pipeline);
        render_pass.set_bind_group(0, &resources.bind_group, &[]);
        render_pass.draw(0..3, 0..1);
        true
    }
}

fn video_shader_view(frame: &VideoFrame, top_aligned: bool, edge_crop_px: u8) -> Element<'_, Message> {
    // The shader fills the viewport and preserves display aspect ratio. In
    // fullscreen, unused vertical space stays below the picture instead of
    // centring the image; windowed preview remains centred.
    let video: Element<'_, Message> = cosmic::iced::widget::shader::Shader::new(
        VideoProgram { frame: frame.clone(), top_aligned, edge_crop_px },
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .into();
    let container = widget::container(video)
        .width(Length::Fill)
        .height(Length::Fill)
        .center_x(Length::Fill)
        .style(|_| widget::container::Style::default()
            .background(cosmic::iced::Background::Color(
                cosmic::iced::Color::from_rgba(0.10, 0.12, 0.15, 0.48)
            )));
    if top_aligned {
        container.align_y(Alignment::Start).into()
    } else {
        container.center_y(Length::Fill).into()
    }
}

fn video_image_handle(frame: &VideoFrame) -> Option<VideoImageHandle> {
    const MAX_IMAGE_PIXELS: u64 = 1_500_000;
    let source_width = frame.width as usize;
    let source_height = frame.height as usize;
    if source_width == 0
        || source_height == 0
        || frame.pixels.len()
            != source_width.saturating_mul(source_height).saturating_mul(4)
    {
        return None;
    }

    // DVB streams often use non-square pixels (for example 720x576
    // carrying 16:9 or 4:3). Convert to display geometry before rendering so
    // the UI never presents the stored raster as a stretched square-pixel image.
    let par_n = frame.par_n.max(1) as f64;
    let par_d = frame.par_d.max(1) as f64;
    let display_width = ((source_width as f64 * par_n / par_d).round() as usize).max(1);
    let display_pixels = display_width as u64 * source_height as u64;
    let scale = if display_pixels > MAX_IMAGE_PIXELS {
        (MAX_IMAGE_PIXELS as f64 / display_pixels as f64).sqrt()
    } else {
        1.0
    };
    let width = ((display_width as f64 * scale).floor() as usize).max(1);
    let height = ((source_height as f64 * scale).floor() as usize).max(1);

    // Avoid constructing an owned RgbaImage when no scaling is required.
    // The old path cloned every decoded frame into RgbaImage and then cloned
    // the same pixels again for Handle::from_rgba: two full-frame copies
    // before the GPU upload, even for ordinary 720p frames.
    let pixels = if width == source_width && height == source_height {
        frame.pixels.as_ref().clone()
    } else {
        let Some(source) = image::RgbaImage::from_raw(
            source_width as u32,
            source_height as u32,
            frame.pixels.as_ref().clone(),
        ) else {
            return None;
        };
        image::imageops::resize(
            &source,
            width as u32,
            height as u32,
            image::imageops::FilterType::Triangle,
        ).into_raw()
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
    let queue_ns = stats.prebuffer_queue_ns.min(stats.prebuffer_queue_capacity_ns);
    let queue_seconds = queue_ns as f64 / 1_000_000_000.0;
    let queue_percent = if stats.prebuffer_queue_capacity_bytes > 0 {
        (stats.prebuffer_queue_bytes.saturating_mul(100) / stats.prebuffer_queue_capacity_bytes).min(100)
    } else { 0 };
    let filled = ((queue_percent * 12) / 100) as usize;
    let meter = format!("{}{}", "▰".repeat(filled), "▱".repeat(12 - filled));
    let queue_mb = stats.prebuffer_queue_bytes as f64 / (1024.0 * 1024.0);
    let queue_capacity_mb = stats.prebuffer_queue_capacity_bytes as f64 / (1024.0 * 1024.0);
    let queue_capacity_ms = stats.prebuffer_queue_capacity_ns / 1_000_000;

    let input_percent = if stats.input_buffer_capacity_bytes > 0 {
        (stats.input_buffer_bytes.saturating_mul(100) / stats.input_buffer_capacity_bytes).min(100)
    } else { 0 };
    let input_kb = stats.input_buffer_bytes / 1024;
    let input_capacity_kb = stats.input_buffer_capacity_bytes / 1024;
    let video_ms = stats.video_queue_ns / 1_000_000;
    let video_capacity_ms = stats.video_queue_capacity_ns / 1_000_000;
    let video_percent = if stats.video_queue_capacity_ns > 0 {
        (stats.video_queue_ns.saturating_mul(100) / stats.video_queue_capacity_ns).min(100)
    } else { 0 };
    let audio_ms = stats.audio_queue_ns / 1_000_000;
    let audio_capacity_ms = stats.audio_queue_capacity_ns / 1_000_000;
    let audio_percent = if stats.audio_queue_capacity_ns > 0 {
        (stats.audio_queue_ns.saturating_mul(100) / stats.audio_queue_capacity_ns).min(100)
    } else { 0 };
    format!(
        "Rolling TS {meter} {queue_percent}% {queue_mb:.1}/{queue_capacity_mb:.0}MiB · {queue_seconds:.2}/{queue_capacity_ms}ms · RTP {}ms · Input {input_percent}% {input_kb}/{input_capacity_kb}KiB · Video {video_percent}% {video_ms}/{video_capacity_ms}ms · Audio {audio_percent}% {audio_ms}/{audio_capacity_ms}ms",
        stats.jitter_latency_ms
    )
}

fn format_playback_frame_stats(stats: &PlaybackStats) -> String {
    let resolution = if stats.video_width > 0 && stats.video_height > 0 {
        format!("{}×{}", stats.video_width, stats.video_height)
    } else {
        "no decoded frame yet".to_owned()
    };
    let frame_rate = match (stats.video_observed_fps, stats.video_average_fps) {
        (Some(observed), Some(caps)) => format!(
            "{observed:.1} fps appsink / {:.1} decoder / {:.1} deinterlaced / {caps:.1} caps",
            stats.decoder_output_fps.unwrap_or(0.0),
            stats.deinterlace_output_fps.unwrap_or(0.0)
        ),
        (Some(observed), None) => format!("{observed:.1} fps observed"),
        (None, Some(caps)) => format!("caps {caps:.1} fps / measuring"),
        (None, None) => "fps n/a".to_owned(),
    };
    let video_age = stats.video_last_buffer_age_ms
        .map(|age| format!("video age {age}ms"))
        .unwrap_or_else(|| "video not flowing".to_owned());
    let audio_flow = match (stats.audio_observed_buffers_per_sec, stats.audio_last_buffer_age_ms) {
        (Some(rate), Some(age)) => format!(
            "audio {rate:.0} buffers/s, {} total/{}KiB, age {age}ms",
            stats.audio_buffers, stats.audio_bytes / 1024
        ),
        (_, None) => "audio not flowing".to_owned(),
        (None, Some(age)) => format!("audio {} buffers, age {age}ms", stats.audio_buffers),
    };
    let jitter_ms = stats.jitter_avg_ns as f64 / 1_000_000.0;
    let transport = if stats.jitter_latency_ms > 0 {
        format!(
            " · RTP lost {} late {} dup {} · jitter {:.1}ms",
            stats.jitter_lost, stats.jitter_late, stats.jitter_duplicates, jitter_ms
        )
    } else {
        String::new()
    };
    format!(
        "{} decoded · {} · {} · {} · {} · {} dropped{}",
        stats.video_rendered, resolution, frame_rate, video_age, audio_flow, stats.video_dropped, transport
    )
}

fn truncate_status(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() { format!("{truncated}…") } else { truncated }
}

fn status_row(
    status: &str,
    buffer_state: &str,
    frame: usize,
    bitrate: &str,
    buffer_detail: &str,
    frame_detail: &str,
    available_width: f32,
    pip_active: bool,
) -> Element<'static, Message> {
    const SPINNER: [&str; 8] = ["◐", "◓", "◑", "◒", "◐", "◓", "◑", "◒"];
    // Recalculate truncation from the live layout width on every resize.
    let width_chars = (available_width.max(0.0) / 7.2).floor() as usize;
    let compact_status = truncate_status(status, width_chars.saturating_sub(22).max(8));
    let detail_chars = width_chars.saturating_sub(18).max(12) / 2;
    let compact_buffer = truncate_status(buffer_detail, detail_chars);
    let compact_frames = truncate_status(frame_detail, detail_chars);
    let mut primary = widget::row::with_capacity(4);
    if buffer_state == "Buffering" || buffer_state == "Rebuffering" {
        primary = primary.push(widget::text::body(SPINNER[frame % SPINNER.len()]));
    }
    primary = primary
        .push(widget::text::caption(compact_status.clone()).width(Length::Fill))
        .push(widget::text::caption(bitrate.to_owned()))
         .push(widget::button::text("Copy").on_press(Message::CopyStatus))
        .push(widget::button::text("×").on_press(Message::SetStatusBarVisible(false)))
        .spacing(8)
        .align_y(Alignment::Center);
    if pip_active {
        return widget::row::with_capacity(3)
            .push(widget::text::caption(buffer_state.to_owned()))
            .push(widget::text::caption(compact_status).width(Length::Fill))
            .push(widget::text::caption(truncate_status(bitrate, 12)))
            .push(widget::button::text("×").on_press(Message::SetStatusBarVisible(false)))
            .spacing(8).align_y(Alignment::Center).into();
    }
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
        ("Live TV", Page::Tv),
        ("Programme guide", Page::Guide),
        ("Recordings", Page::Recordings),
        ("Settings", Page::Settings),
    ];
    if log_visible { pages.push(("Log", Page::Log)); }
    for (label, page) in pages {
        model = model.insert(|builder| {
            let item = builder.text(label).data(page);
            if page == Page::Tv { item.activate() } else { item }
        });
    }
    model.build()
}

static IPTV_ORG_LOGO_CATALOG: tokio::sync::OnceCell<HashMap<String, String>> = tokio::sync::OnceCell::const_new();

async fn iptv_org_logo_catalog() -> HashMap<String, String> {
    let client = match reqwest::Client::builder().timeout(Duration::from_secs(12)).build() {
        Ok(client) => client,
        Err(_) => return HashMap::new(),
    };
    let channels_response = match client.get("https://iptv-org.github.io/api/channels.json").send().await {
        Ok(response) => match response.error_for_status() { Ok(response) => response, Err(_) => return HashMap::new() },
        Err(_) => return HashMap::new(),
    };
    let channels: serde_json::Value = match channels_response.json().await { Ok(value) => value, Err(_) => return HashMap::new() };
    let logos_response = match client.get("https://iptv-org.github.io/api/logos.json").send().await {
        Ok(response) => match response.error_for_status() { Ok(response) => response, Err(_) => return HashMap::new() },
        Err(_) => return HashMap::new(),
    };
    let logos: serde_json::Value = match logos_response.json().await { Ok(value) => value, Err(_) => return HashMap::new() };

    let mut logo_by_id = HashMap::<String, (i32, String)>::new();
    if let Some(entries) = logos.as_array() {
        for logo in entries {
            let Some(id) = logo.get("channel").and_then(serde_json::Value::as_str) else { continue; };
            let Some(url) = logo.get("url").and_then(serde_json::Value::as_str) else { continue; };
            let format = logo.get("format").and_then(serde_json::Value::as_str).unwrap_or("").to_ascii_uppercase();
            if !matches!(format.as_str(), "PNG" | "JPEG" | "JPG" | "WEBP") { continue; }
            if Url::parse(url).ok().is_none_or(|url| !matches!(url.scheme(), "https" | "http")) { continue; }
            let tags = logo.get("tags").and_then(serde_json::Value::as_array);
            let has_tag = |tag: &str| tags.is_some_and(|tags| tags.iter().any(|value| value.as_str() == Some(tag)));
            let score = (if logo.get("in_use").and_then(serde_json::Value::as_bool).unwrap_or(false) { 100 } else { 0 })
                + (if has_tag("horizontal") { 20 } else { 0 })
                + (if !has_tag("white") { 10 } else { 0 })
                + (if has_tag("color") { 5 } else { 0 });
            if logo_by_id.get(id).is_none_or(|(old_score, _)| score > *old_score) {
                logo_by_id.insert(id.to_owned(), (score, url.to_owned()));
            }
        }
    }

    let mut catalog = HashMap::new();
    if let Some(entries) = channels.as_array() {
        for channel in entries {
            let Some(id) = channel.get("id").and_then(serde_json::Value::as_str) else { continue; };
            let Some((_, logo_url)) = logo_by_id.get(id) else { continue; };
            catalog.insert(format!("id:{id}"), logo_url.clone());
            let mut names = Vec::new();
            if let Some(name) = channel.get("name").and_then(serde_json::Value::as_str) { names.push(name); }
            if let Some(aliases) = channel.get("alt_names").and_then(serde_json::Value::as_array) {
                names.extend(aliases.iter().filter_map(serde_json::Value::as_str));
            }
            for name in names {
                let key = normalized_channel_identity(name);
                if !key.is_empty() {
                    catalog.entry(format!("name:{key}")).or_insert_with(|| logo_url.clone());
                }
            }
        }
    }
    catalog
}

async fn iptv_org_logo_url(name: &str, tvg_id: Option<&str>) -> Option<Url> {
    let catalog = IPTV_ORG_LOGO_CATALOG.get_or_init(iptv_org_logo_catalog).await;
    if let Some(id) = tvg_id.filter(|id| !id.trim().is_empty()) {
        if let Some(url) = catalog.get(&format!("id:{}", id.trim())) {
            return Url::parse(url).ok();
        }
    }
    let base_name = channel_variant_suffix(name).map(|(base, _)| base).unwrap_or(name);
    let key = normalized_channel_identity(base_name);
    catalog.get(&format!("name:{key}")).and_then(|url| Url::parse(url).ok())
}

async fn cached_logo(url: Option<&Url>) -> Option<String> {
    use std::hash::{Hash, Hasher};
    let url = url?;
    let mut candidates = vec![url.clone()];
    // FRITZ!Box channel names use compact filenames (e.g. wdrklnhd.png),
    // while AVM's public download archive uses underscored names
    // (e.g. wdr_koeln_hd.png) in a flat directory. Try both conventions.
    if url.host_str() == Some("download.avm.de") && url.path().starts_with("/tv/logos/") {
        let filename = url.path_segments()?.last()?.to_owned();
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
        if alternate_filename != filename {
            if let Ok(alternate) = Url::parse(&format!("https://download.avm.de/tv/logos/{alternate_filename}")) {
                candidates.push(alternate);
            }
        }
        // Older imports may have stored concatenated ZDF names. The AVM
        // archive uses zdf_neo*.png and zdf_info*.png instead.
        let canonical = stem
            .strip_prefix("zdfneo")
            .map(|suffix| format!("zdf_neo{suffix}.png"))
            .or_else(|| stem.strip_prefix("zdfinfo").map(|suffix| format!("zdf_info{suffix}.png")));
        if let Some(canonical) = canonical {
            if let Ok(public) = Url::parse(&format!("https://download.avm.de/tv/logos/{canonical}")) {
                candidates.push(public);
            }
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
            if brand_filename != filename {
                if let Ok(public) = Url::parse(&format!("https://download.avm.de/tv/logos/{brand_filename}")) {
                    candidates.push(public);
                }
            }
            // Some regional SD labels only have a broadcaster HD asset in
            // AVM's archive (and vice versa); try the base logo as a final
            // fallback without changing the channel's stream quality.
            let alternate = if is_hd { format!("{brand}.png") } else { format!("{brand}_hd.png") };
            if alternate != filename {
                if let Ok(public) = Url::parse(&format!("https://download.avm.de/tv/logos/{alternate}")) {
                    candidates.push(public);
                }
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

    let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build().ok()?;
    for candidate in candidates {
        let Ok(response) = client.get(candidate.clone()).send().await else { continue; };
        if !response.status().is_success() { continue; }
        let Some(content_type) = response.headers().get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()).map(str::to_ascii_lowercase) else { continue; };
        let extension = if content_type.contains("png") { "png" }
            else if content_type.contains("webp") { "webp" }
            else if content_type.contains("jpeg") || content_type.contains("jpg") { "jpg" }
            else { continue; };
        let Ok(bytes) = response.bytes().await else { continue; };
        if bytes.is_empty() || bytes.len() > 2 * 1024 * 1024 { continue; }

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
    for suffix in ["uhd", "fhd", "1080p", "720p", "4k", "hd", "sd", "576p", "480p"] {
        if lower.ends_with(suffix) {
            let prefix = &trimmed[..trimmed.len() - suffix.len()];
            if prefix.chars().last().is_some_and(|ch| !ch.is_ascii_alphanumeric()) {
                return Some((prefix.trim_end_matches(|ch: char| !ch.is_ascii_alphanumeric()), matches!(suffix, "uhd" | "fhd" | "1080p" | "720p" | "4k" | "hd")));
            }
        }
    }
    None
}


fn normalize_epg_channel_name(name: &str) -> String {
    let base = channel_variant_suffix(name).map(|(base, _)| base).unwrap_or(name);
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
    programme.channel_id == channel.name
        || channel.tvg_id.as_deref() == Some(programme.channel_id.as_str())
        || normalize_epg_channel_name(&programme.channel_id) == normalize_epg_channel_name(&channel.name)
}

fn normalized_channel_identity(name: &str) -> String {
    name.split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| word.to_ascii_lowercase())
        .collect::<Vec<_>>().join(" ")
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
        if consumed[index] { continue; }
        let current_variant = channel_entry_variant(&raw[index]);
        let identity = current_variant.as_ref()
            .map(|(identity, _)| identity.clone())
            .unwrap_or_else(|| normalized_channel_identity(&raw[index].0));
        let counterpart = (index + 1..raw.len()).find(|other| {
            if consumed[*other] { return false; }
            match (current_variant.as_ref(), channel_entry_variant(&raw[*other])) {
                (Some((identity, is_hd)), Some((other_identity, other_is_hd))) =>
                    identity == &other_identity && *is_hd != other_is_hd,
                (Some((identity, _)), None) =>
                    normalized_channel_identity(&raw[*other].0) == identity.as_str(),
                (None, Some((other_identity, _))) =>
                    identity == other_identity,
                (None, None) => false,
            }
        });

        if let Some(other_index) = counterpart {
            let other_variant = channel_entry_variant(&raw[other_index]);
            let current_is_hd = current_variant.as_ref().map(|(_, is_hd)| *is_hd)
                .unwrap_or_else(|| other_variant.as_ref().is_some_and(|(_, is_hd)| !*is_hd));
            let (hd, sd) = if current_is_hd { (&raw[index], &raw[other_index]) } else { (&raw[other_index], &raw[index]) };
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
    channels.into_iter().filter(|channel| {
        let identity = normalized_channel_identity(&channel.0);
        seen_urls.insert(channel.2.clone()) && seen_names.insert(identity)
    }).collect()
}

async fn channel_entries<'a>(channels: impl Iterator<Item = &'a fritz_tv_core::Channel>) -> Vec<ChannelData> {
    let channels: Vec<_> = channels.collect();
    let logos = futures_util::future::join_all(channels.iter().map(|channel| async move {
        let avm_generated = channel.logo.as_ref().is_some_and(|url| {
            matches!(url.host_str(), Some("download.avm.de" | "tv.avm.de"))
        });
        // Keep explicit playlist artwork first. FRITZ!Box-generated AVM URLs are
        // only a fallback because the AVM archive has many coverage gaps.
        if !avm_generated {
            // Explicit M3U artwork is authoritative; only consult the shared
            // catalogue when the playlist does not provide a usable image.
            if let Some(path) = cached_logo(channel.logo.as_ref()).await { return Some(path); }
            if let Some(url) = iptv_org_logo_url(&channel.name, channel.tvg_id.as_deref()).await {
                if let Some(path) = cached_logo(Some(&url)).await { return Some(path); }
            }
        } else {
            // Resolve FRITZ!Box service names against AVM's DVB logo catalogue
            // before third-party name aliases, which can collide across
            // countries (for example "One" and "10 Bold").
            if let Some(path) = cached_logo(channel.logo.as_ref()).await { return Some(path); }
        }
        let quality = channel.attributes.get("cosmic-fritz-tv-quality").map(String::as_str).unwrap_or("sd");
        // Match the exact compact filenames used by the FRITZ!Box DVB-C
        // interface first; the public archive is only a fallback.
        let fritzbox_logo = crate::fritzbox::fritzbox_logo_url(&channel.name, quality);
        if let Some(path) = cached_logo(fritzbox_logo.as_ref()).await { return Some(path); }
        let derived = crate::fritzbox::avm_logo_url(&channel.name, quality);
        if let Some(path) = cached_logo(derived.as_ref()).await { return Some(path); }
        // Do not guess FRITZ!Box channel artwork from a third-party
        // country-agnostic name catalogue. A collision (e.g. "One") can
        // silently replace a correct broadcaster logo with another channel.
        None
    })).await;
    let raw: Vec<ChannelData> = channels.into_iter().zip(logos).map(|(channel, logo)| {
        let detail = channel.group.clone().unwrap_or_else(|| channel.url.host_str().unwrap_or("Stream").to_owned());
        (channel.name.clone(), detail, channel.url.to_string(), logo, channel.tvg_id.clone(), None, None,
            channel.attributes.get("cosmic-fritz-tv-quality").and_then(|quality| match quality.as_str() { "hd" => Some(true), "sd" => Some(false), _ => None }))
    }).collect();
    group_channel_variants(raw)
}


fn clear_saved_channel_imports() -> Result<(), String> {
    let data_dir = app_data_dir()?;
    std::fs::create_dir_all(&data_dir).map_err(|error| error.to_string())?;
    let mut store = Store::open(data_dir.join("tv.sqlite3")).map_err(|error| error.to_string())?;
    store.clear_channel_imports().map_err(|error| error.to_string())
}

async fn import_fritzbox_playlist(
    address: String,
    username: String,
    password: String,
    clear_existing: bool,
) -> Result<(Vec<ChannelData>, String), String> {
    let address = crate::fritzbox::validate_manual_address(&address)?;
    let playlist = crate::fritzbox::fetch_channel_playlist(&address, &username, &password).await?;
    let logo_count = playlist.channels.iter().filter(|channel| channel.logo.is_some()).count();
    let data_dir = app_data_dir()?;
    std::fs::create_dir_all(&data_dir).map_err(|error| error.to_string())?;
    let mut store = Store::open(data_dir.join("tv.sqlite3")).map_err(|error| error.to_string())?;
    let source = format!("FRITZ!Box at {address}");
    store.import_playlist_with_clear(&source, &playlist, clear_existing).map_err(|error| error.to_string())?;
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
    let input = String::from_utf8(bytes).map_err(|error| format!("Playlist is not valid UTF-8: {error}"))?;
    let base = Url::from_directory_path(path.parent().unwrap_or_else(|| Path::new("."))).ok();
    let playlist = Playlist::parse_with_base(&input, base.as_ref()).map_err(|error| error.to_string())?;

    let data_dir = app_data_dir()?;
    std::fs::create_dir_all(&data_dir).map_err(|error| error.to_string())?;
    let mut store = Store::open(data_dir.join("tv.sqlite3")).map_err(|error| error.to_string())?;
    store.import_playlist_with_clear(&source, &playlist, clear_existing).map_err(|error| error.to_string())?;
    let tv = channel_entries(playlist.channels.iter()).await;
    Ok((tv, path.file_name().unwrap_or_default().to_string_lossy().into_owned()))
}

async fn download_all_channel_logos(progress: Arc<Mutex<(usize, usize)>>) -> Result<(Vec<ChannelData>, usize, usize), String> {
    let database = app_data_dir()?.join("tv.sqlite3");
    if !database.exists() {
        return Ok((Vec::new(), 0, 0));
    }
    let store = Store::open(database).map_err(|error| error.to_string())?;
    let channels = store.load_channels().map_err(|error| error.to_string())?;
    let total = channels.len();
    if let Ok(mut state) = progress.lock() { *state = (0, total); }
    let mut tv_raw = Vec::new();
    let mut completed = 0usize;
    for batch in channels.chunks(8) {
        let logos = futures_util::future::join_all(batch.iter().map(|channel| {
            let quality = channel.attributes.get("cosmic-fritz-tv-quality").map(String::as_str).unwrap_or("sd");
            async move {
                let avm_generated = channel.logo.as_ref().is_some_and(|url| {
                    matches!(url.host_str(), Some("download.avm.de" | "tv.avm.de"))
                });
                if !avm_generated {
                    if let Some(path) = cached_logo(channel.logo.as_ref()).await { return Some(path); }
                    if let Some(url) = iptv_org_logo_url(&channel.name, channel.tvg_id.as_deref()).await {
                        if let Some(path) = cached_logo(Some(&url)).await { return Some(path); }
                    }
                } else if let Some(path) = cached_logo(channel.logo.as_ref()).await {
                    return Some(path);
                }
                let fritzbox_logo = crate::fritzbox::fritzbox_logo_url(&channel.name, quality);
                if let Some(path) = cached_logo(fritzbox_logo.as_ref()).await { return Some(path); }
                let derived = crate::fritzbox::avm_logo_url(&channel.name, quality);
                if let Some(path) = cached_logo(derived.as_ref()).await { return Some(path); }
                // FRITZ!Box channel names are not globally unique; never
                // substitute third-party artwork when AVM has no matching asset.
                None
            }
        })).await;
        for (channel, logo) in batch.iter().zip(logos) {
            let detail = channel.group.clone().unwrap_or_else(|| channel.url.host_str().unwrap_or("Stream").to_owned());
            let entry = (channel.name.clone(), detail, channel.url.to_string(), logo, channel.tvg_id.clone(), None, None,
                channel.attributes.get("cosmic-fritz-tv-quality").and_then(|quality| match quality.as_str() { "hd" => Some(true), "sd" => Some(false), _ => None }));
            tv_raw.push(entry);
            completed += 1;
        }
        if let Ok(mut state) = progress.lock() { *state = (completed, total); }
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
        if path.is_file() { return Some(path.to_string_lossy().into_owned()); }
    }
    None
}

async fn load_saved_channels() -> Result<Vec<ChannelData>, String> {
    let database = app_data_dir()?.join("tv.sqlite3");
    if !database.exists() { return Ok(Vec::new()); }
    let store = Store::open(database).map_err(|error| error.to_string())?;
    let channels = store.load_channels().map_err(|error| error.to_string())?;
    // Paint already-cached artwork in the first library render. Network
    // resolution happens in the separate background logo task.
    let mut tv_raw = Vec::new();
    for channel in &channels {
        let detail = channel.group.clone().unwrap_or_else(|| channel.url.host_str().unwrap_or("Stream").to_owned());
        let cached = cached_logo_path(channel.logo.as_ref());
        let entry = (channel.name.clone(), detail, channel.url.to_string(), cached, channel.tvg_id.clone(), None, None,
            channel.attributes.get("cosmic-fritz-tv-quality").and_then(|quality| match quality.as_str() { "hd" => Some(true), "sd" => Some(false), _ => None }));
        tv_raw.push(entry);
    }
    Ok(group_channel_variants(tv_raw))
}

async fn import_xmltv() -> Result<Vec<Programme>, String> {
    let Some(file) = rfd::AsyncFileDialog::new()
        .add_filter("XMLTV programme guides", &["xml", "xmltv", "gz"])
        .pick_file().await else { return Err("EPG import cancelled".into()); };
    let bytes = file.read().await;
    let input = decode_xmltv_bytes(&bytes)?;
    let mut guide = XmltvGuide::parse(&input).map_err(|e| e.to_string())?;
    // Import only the rolling 4-hour history through the next 24 hours.
    // Store-level filtering applies the same window to DVB EIT and persisted data.
    let now = chrono::Utc::now().timestamp();
    let past_cutoff = now.saturating_sub(4 * 60 * 60);
    let future_cutoff = now.saturating_add(24 * 60 * 60);
    guide.programmes.retain(|programme|
        programme.end > past_cutoff && programme.start <= future_cutoff
    );
    guide.programmes.sort_by_key(|programme| programme.start);
    guide.programmes.truncate(5_000);
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let store = Store::open(dir.join("tv.sqlite3")).map_err(|e| e.to_string())?;
    let channels = store.load_channels().map_err(|e| e.to_string())?;
    let xml_names: HashMap<String, String> = guide.channels.iter()
        .map(|channel| (channel.id.clone(), channel.display_name.clone())).collect();
    // Display names commonly differ only by provider HD/SD suffixes or
    // punctuation. Resolve those to the canonical imported channel name,
    // but only when the normalized name is unambiguous.
    let mut channels_by_name: HashMap<String, Vec<String>> = HashMap::new();
    for channel in &channels {
        channels_by_name.entry(normalize_epg_channel_name(&channel.name))
            .or_default().push(channel.name.clone());
    }
    for programme in &mut guide.programmes {
        let display_name = xml_names.get(&programme.channel_id).map(String::as_str).unwrap_or("");
        let by_tvg_id = channels.iter().find(|channel|
            channel.tvg_id.as_deref() == Some(programme.channel_id.as_str()));
        let by_display_name = if display_name.is_empty() { None } else {
            channels_by_name.get(&normalize_epg_channel_name(display_name))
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
        store.replace_xmltv_programme(programme).map_err(|e| e.to_string())?;
    }
    Ok(store.load_programmes().map_err(|e| e.to_string())?)
}


fn decode_xmltv_bytes(bytes: &[u8]) -> Result<String, String> {
    use std::io::Read;

    let decoded = if bytes.starts_with(&[0x1f, 0x8b]) {
        const MAX_XMLTV_BYTES: u64 = 512 * 1024 * 1024;
        let decoder = flate2::read::GzDecoder::new(bytes);
        let mut limited = decoder.take(MAX_XMLTV_BYTES + 1);
        let mut output = Vec::new();
        limited.read_to_end(&mut output).map_err(|error| format!("Could not decompress XMLTV guide: {error}"))?;
        if output.len() as u64 > MAX_XMLTV_BYTES {
            return Err("Decompressed XMLTV guide exceeds the 512 MiB safety limit".into());
        }
        output
    } else {
        bytes.to_vec()
    };

    let (mut text, encoding_name) = if decoded.starts_with(&[0xEF, 0xBB, 0xBF]) {
        (String::from_utf8(decoded[3..].to_vec())
            .map_err(|error| format!("XMLTV file contains invalid UTF-8: {error}"))?, "UTF-8".to_owned())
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
                (fallback.into_owned(), "Windows-1252 (undeclared fallback)".to_owned())
            } else {
                return Err(format!("XMLTV contains invalid {} encoded text", encoding.name()));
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
    if bytes.len() % 2 != 0 {
        return Err("XMLTV UTF-16 data has an incomplete code unit".into());
    }
    let units = bytes.chunks_exact(2).map(|pair| {
        if little_endian {
            u16::from_le_bytes([pair[0], pair[1]])
        } else {
            u16::from_be_bytes([pair[0], pair[1]])
        }
    }).collect::<Vec<_>>();
    let text = String::from_utf16(&units)
        .map_err(|error| format!("XMLTV contains invalid UTF-16 text: {error}"))?;
    Ok((text, if little_endian { "UTF-16LE" } else { "UTF-16BE" }.to_owned()))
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
    if quote != '\'' && quote != '"' { return None; }
    let value = &value[quote.len_utf8()..];
    let end = value.find(quote)?;
    Some(value[..end].to_owned())
}

fn normalize_xmltv_declaration(text: &mut String) {
    let Some(end) = text.find("?>") else { return; };
    let declaration = &text[..end];
    let lower = declaration.to_ascii_lowercase();
    let Some(position) = lower.find("encoding") else { return; };
    let after_name = position + "encoding".len();
    let Some(relative_equal) = declaration[after_name..].find('=') else { return; };
    let value_start = after_name + relative_equal + 1;
    let quote = match declaration[value_start..].trim_start().chars().next() {
        Some('\'' ) => '\'',
        Some('"') => '"',
        _ => return,
    };
    let leading = declaration[value_start..].len()
        - declaration[value_start..].trim_start().len();
    let quoted_start = value_start + leading;
    let content_start = quoted_start + 1;
    let Some(content_end_relative) = text[content_start..end].find(quote) else { return; };
    let content_end = content_start + content_end_relative;
    text.replace_range(content_start..content_end, "UTF-8");
}


#[cfg(test)]
mod xmltv_encoding_tests {
    use super::*;

    #[test]
    fn decodes_windows_1252_and_normalizes_declaration() {
        let xml = b"<?xml version=\"1.0\" encoding=\"windows-1252\"?><tv><programme><title>Caf\xe9 \x96 Nieuws</title></programme></tv>";
        let decoded = decode_xmltv_bytes(xml).unwrap();
        assert!(decoded.contains("Café – Nieuws"));
        assert!(decoded.contains("encoding=\"UTF-8\""));
        assert!(roxmltree::Document::parse(&decoded).is_ok());
    }

    #[test]
    fn decodes_utf16_with_bom() {
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-16\"?><tv><programme><title>Grüße</title></programme></tv>";
        let mut bytes = vec![0xFF, 0xFE];
        for unit in xml.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let decoded = decode_xmltv_bytes(&bytes).unwrap();
        assert!(decoded.contains("Grüße"));
        assert!(roxmltree::Document::parse(&decoded).is_ok());
    }

    #[test]
    fn decodes_utf8_bom() {
        let xml = "\u{feff}<?xml version=\"1.0\" encoding=\"UTF-8\"?><tv><programme><title>Nieuws</title></programme></tv>";
        assert!(decode_xmltv_bytes(xml.as_bytes()).unwrap().contains("Nieuws"));
    }

    #[test]
    fn detects_undeclared_windows_1252_xmltv() {
        let xml = b"<tv><programme><title>Caf\xe9 \x96 Nieuws</title></programme></tv>";
        let decoded = decode_xmltv_bytes(xml).unwrap();
        assert!(decoded.contains("Café – Nieuws"));
        assert!(roxmltree::Document::parse(&decoded).is_ok());
    }

    #[test]
    fn explicit_utf8_declaration_is_not_silently_reinterpreted() {
        let xml = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><tv><programme><title>Caf\xe9</title></programme></tv>";
        assert!(decode_xmltv_bytes(xml).is_err());
    }
}

fn weekday_name(day: u8) -> &'static str {
    match day {
        0 => "Monday", 1 => "Tuesday", 2 => "Wednesday", 3 => "Thursday",
        4 => "Friday", 5 => "Saturday", 6 => "Sunday", _ => "Every day",
    }
}

fn weekday_from_label(label: &str) -> Option<u8> {
    match label {
        "Monday" => Some(0), "Tuesday" => Some(1), "Wednesday" => Some(2),
        "Thursday" => Some(3), "Friday" => Some(4), "Saturday" => Some(5),
        "Sunday" => Some(6), _ => None,
    }
}

fn local_weekday(timestamp: i64) -> u8 {
    chrono::DateTime::from_timestamp(timestamp, 0)
        .map(|value| value.with_timezone(&chrono::Local).weekday().num_days_from_monday() as u8)
        .unwrap_or(0)
}

/// Match a complete title or a title followed by EPG episode details.
/// Token-prefix matching avoids false positives such as "Show" matching "Showtime".
fn recording_title_matches(search_title: &str, epg_title: &str) -> bool {
    let tokens = |value: &str| -> Vec<String> {
        value.split(|ch: char| !ch.is_alphanumeric())
            .filter(|token| !token.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let search = tokens(search_title);
    let epg = tokens(epg_title);
    !search.is_empty() && epg.len() >= search.len() && epg[..search.len()] == search
}

fn load_recording_rules() -> Vec<RecordingRule> {
    app_data_dir().ok()
        .and_then(|dir| Store::open(dir.join("tv.sqlite3")).ok())
        .and_then(|store| store.load_recording_rules().ok())
        .unwrap_or_default()
}

async fn load_saved_programmes() -> Result<Vec<Programme>, String> {
    let database = app_data_dir()?.join("tv.sqlite3");
    if !database.exists() { return Ok(Vec::new()); }
    Store::open(database).map_err(|e| e.to_string())?.load_programmes().map_err(|e| e.to_string())
}

fn load_teletext_enabled() -> bool {
    app_data_dir().ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("teletext-enabled")).ok())
        .map(|value| value.trim() != "false")
        .unwrap_or(true)
}

fn save_teletext_enabled(enabled: bool) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("teletext-enabled"), if enabled { "true" } else { "false" })
        .map_err(|error| error.to_string())
}

fn load_bool_preference(name: &str, default: bool) -> bool {
    app_data_dir().ok()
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

fn load_recording_retention_days() -> String {
    app_data_dir().ok()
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

fn load_timeshift_directory() -> String {
    app_data_dir().ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("timeshift-directory")).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| app_data_dir().map(|dir| dir.join("timeshift").to_string_lossy().into_owned()).unwrap_or_default())
}

fn save_timeshift_directory(directory: &str) -> Result<(), String> {
    let path = Path::new(directory.trim());
    if !path.is_absolute() {
        return Err("Timeshift directory must be an absolute path.".into());
    }
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("timeshift-directory"), path.to_string_lossy().as_bytes())
        .map_err(|error| error.to_string())
}

fn load_timeshift_enabled() -> bool {
    app_data_dir().ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("timeshift-enabled")).ok())
        .map(|value| value.trim() != "false" && value.trim() != "0")
        .unwrap_or(true)
}

fn save_timeshift_enabled(enabled: bool) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("timeshift-enabled"), if enabled { "true" } else { "false" })
        .map_err(|error| error.to_string())
}

fn load_timeshift_in_memory() -> bool {
    app_data_dir().ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("timeshift-in-memory")).ok())
        .map(|value| value.trim() == "true" || value.trim() == "1")
        .unwrap_or(false)
}

fn save_timeshift_in_memory(enabled: bool) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("timeshift-in-memory"), if enabled { "true" } else { "false" })
        .map_err(|error| error.to_string())
}

fn load_timeshift_capacity_gib() -> String {
    app_data_dir().ok()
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

fn reconfigure_timeshift_store(store: &TimeshiftStore, directory: &str, capacity_gib: &str, in_memory: bool) -> Result<(), String> {
    let gib = capacity_gib.trim().parse::<u32>()
        .map_err(|_| "Timeshift capacity must be a whole number of GiB.".to_owned())?;
    let maximum_gib = if in_memory { 8 } else { 16 };
    if !(1..=maximum_gib).contains(&gib) {
        return Err(format!("Timeshift capacity must be between 1 and {maximum_gib} GiB."));
    }
    let path = if in_memory {
        let shm = Path::new("/dev/shm");
        if !shm.is_dir() {
            return Err("RAM-backed timeshift requires Linux /dev/shm (tmpfs), which is unavailable.".into());
        }
        Path::new("/dev/shm/cosmic-fritz-tv-timeshift")
    } else { Path::new(directory.trim()) };
    if !path.is_absolute() { return Err("Timeshift directory must be an absolute path.".into()); }
    const SEGMENT_BYTES: u64 = 188 * 89_240;
    store.reconfigure(path, SEGMENT_BYTES, gib as usize * 64).map_err(|error| error.to_string())
}

fn configure_timeshift_store(
    store: &mut Option<TimeshiftStore>, directory: &str, capacity_gib: &str, in_memory: bool,
) -> Result<(), String> {
    if let Some(existing) = store.as_ref() {
        reconfigure_timeshift_store(existing, directory, capacity_gib, in_memory)
    } else {
        *store = Some(open_timeshift_store(directory, capacity_gib, in_memory)?);
        Ok(())
    }
}

fn open_timeshift_store(directory: &str, capacity_gib: &str, in_memory: bool) -> Result<TimeshiftStore, String> {
    let gib = capacity_gib.trim().parse::<u32>().map_err(|_| "Timeshift capacity must be a whole number of GiB.".to_owned())?;
    let maximum_gib = if in_memory { 8 } else { 16 };
    if !(1..=maximum_gib).contains(&gib) { return Err(format!("Timeshift capacity must be between 1 and {maximum_gib} GiB.")); }
    let path = if in_memory {
        let shm = Path::new("/dev/shm");
        if !shm.is_dir() { return Err("RAM-backed timeshift requires Linux /dev/shm (tmpfs), which is unavailable.".into()); }
        Path::new("/dev/shm/cosmic-fritz-tv-timeshift")
    } else { Path::new(directory.trim()) };
    if !path.is_absolute() { return Err("Timeshift directory must be an absolute path.".into()); }
    const SEGMENT_BYTES: u64 = 188 * 89_240;
    TimeshiftStore::open(path, SEGMENT_BYTES, gib as usize * 64).map_err(|error| error.to_string())
}

fn load_network_buffer_ms() -> String {
    app_data_dir().ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("network-buffer-ms")).ok())
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|milliseconds| (200..=5_000).contains(milliseconds))
        .unwrap_or(900)
        .to_string()
}

fn save_network_buffer_ms(milliseconds: u32) -> Result<(), String> {
    if !(200..=5_000).contains(&milliseconds) {
        return Err("RTP jitter delay must be between 200 and 5000 milliseconds.".into());
    }
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("network-buffer-ms"), milliseconds.to_string())
        .map_err(|error| error.to_string())
}

fn load_video_edge_crop_px() -> u8 {
    app_data_dir().ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("video-edge-crop-px")).ok())
        .and_then(|value| value.trim().parse::<u8>().ok())
        .filter(|value| [0, 2, 4, 6, 8].contains(value))
        .unwrap_or(4)
}

fn save_video_edge_crop_px(pixels: u8) -> Result<(), String> {
    if ![0, 2, 4, 6, 8].contains(&pixels) { return Err("Unsupported video edge crop.".into()); }
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("video-edge-crop-px"), pixels.to_string()).map_err(|error| error.to_string())
}

fn load_deinterlace_mode() -> String {
    app_data_dir().ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("deinterlace-mode")).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| ["auto", "interlaced", "disabled", "auto-strict"].contains(&value.as_str()))
        .unwrap_or_else(|| "interlaced".into())
}

fn save_deinterlace_mode(mode: &str) -> Result<(), String> {
    if !["auto", "interlaced", "disabled", "auto-strict"].contains(&mode) {
        return Err("Unsupported deinterlacing mode.".into());
    }
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("deinterlace-mode"), mode).map_err(|error| error.to_string())
}

fn load_deinterlace_method() -> String {
    app_data_dir().ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("deinterlace-method")).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| ["yadif", "tomsmocomp", "greedyh", "greedyl", "linear", "scalerbob"].contains(&value.as_str()))
        .unwrap_or_else(|| "yadif".into())
}

fn save_deinterlace_method(method: &str) -> Result<(), String> {
    if !["yadif", "tomsmocomp", "greedyh", "greedyl", "linear", "scalerbob"].contains(&method) {
        return Err("Unsupported deinterlacing method.".into());
    }
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("deinterlace-method"), method).map_err(|error| error.to_string())
}

fn load_deinterlace_field_order() -> String {
    app_data_dir().ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("deinterlace-field-order")).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| ["auto", "tff", "bff"].contains(&value.as_str()))
        .unwrap_or_else(|| "auto".into())
}

fn save_deinterlace_field_order(order: &str) -> Result<(), String> {
    if !["auto", "tff", "bff"].contains(&order) {
        return Err("Unsupported field order.".into());
    }
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("deinterlace-field-order"), order).map_err(|error| error.to_string())
}

fn load_recording_bitrate_mbps() -> String {
    app_data_dir().ok()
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
    if size >= TB { format!("{:.2} TB", size / TB) }
    else if size >= GB { format!("{:.2} GB", size / GB) }
    else { format!("{:.0} MB", size / 1_000_000.0) }
}

fn load_recording_list_retention_days() -> String {
    app_data_dir().ok()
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
    app_data_dir().ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("status-bar-visible")).ok())
        .map(|value| value.trim() != "false")
        .unwrap_or(true)
}

fn save_status_bar_visible(visible: bool) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("status-bar-visible"), if visible { "true" } else { "false" })
        .map_err(|error| error.to_string())
}

fn load_log_tab_visible() -> bool {
    app_data_dir().ok()
        .and_then(|dir| std::fs::read_to_string(dir.join("log-tab-visible")).ok())
        .map(|value| value.trim() != "false")
        .unwrap_or(true)
}

fn save_log_tab_visible(visible: bool) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("log-tab-visible"), if visible { "true" } else { "false" })
        .map_err(|error| error.to_string())
}

fn load_fritzbox_address() -> String {
    app_data_dir().ok()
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
    app_data_dir().ok().and_then(|dir| std::fs::read_to_string(dir.join("favorite-channels")).ok())
        .map(|contents| contents.lines().map(str::to_owned).collect()).unwrap_or_default()
}

fn save_favorite_urls(urls: &HashSet<String>) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let mut entries: Vec<_> = urls.iter().cloned().collect();
    entries.sort();
    std::fs::write(dir.join("favorite-channels"), entries.join("\n")).map_err(|error| error.to_string())
}

fn save_channel_order(urls: &[String]) -> Result<(), String> {
    let dir = app_data_dir()?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("tv-channel-order"), urls.join("\n")).map_err(|error| error.to_string())
}

fn apply_channel_order(channels: &mut Vec<ChannelEntry>) {
    let Some(contents) = app_data_dir().ok().and_then(|dir| std::fs::read_to_string(dir.join("tv-channel-order")).ok()) else { return; };
    let positions: HashMap<String, usize> = contents.lines().enumerate().map(|(index, url)| (url.to_owned(), index)).collect();
    channels.sort_by_key(|channel| positions.get(&channel.url).copied().unwrap_or(usize::MAX));
}

fn load_last_channel() -> Option<(Page, String)> {
    let value = std::fs::read_to_string(app_data_dir().ok()?.join("last-channel")).ok()?;
    let (page, url) = value.trim().split_once('\n')?;
    if page != "tv" { return None; }
    let page = Page::Tv;
    if url.is_empty() { return None; }
    Some((page, url.to_owned()))
}

fn save_last_channel(page: Page, url: &str) -> Result<(), String> {
    if page != Page::Tv { return Ok(()); }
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



fn enqueue_eit(queue: &Arc<Mutex<Vec<Programme>>>, programme: Programme) {
    if let Ok(mut entries) = queue.lock() {
        if entries.len() < 10_000 && !entries.iter().any(|entry| entry.id == programme.id) {
            entries.push(programme);
        }
    }
}

/// Continuously collect DVB EIT from each distinct multiplex. It only uses
/// try_tune(), so an occupied tuner is never waited on or taken from playback.
async fn run_background_epg_scan(
    channel_urls: Vec<String>,
    channel_names: HashMap<String, String>,
    pools: Arc<Mutex<HashMap<SocketAddr, TunerPool>>>,
    eit_queue: Arc<Mutex<Vec<Programme>>>,
    live_playback_ready: Arc<AtomicBool>,
    allow_during_live: Arc<AtomicBool>,
) {
    let mut transponders: Vec<(SocketAddr, DvbCParams)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw_url in channel_urls {
        let Ok(url) = Url::parse(&raw_url) else { continue; };
        let Ok(Some(mut params)) = DvbCParams::from_satip_url(&url) else { continue; };
        let Some(host) = url.host_str() else { continue; };
        let port = url.port().unwrap_or(554);
        let Ok(mut addresses) = tokio::net::lookup_host((host, port)).await else { continue; };
        let Some(server) = addresses.find(|address| address.is_ipv4()) else { continue; };

        // PAT, SDT and DVB EIT provide service identity plus programme data
        // without streaming every elementary audio/video PID from the multiplex.
        params.pids = "0,17,18".into();
        if let Some((_, value)) = params.parameters.iter_mut().find(|(key, _)| key == "pids") {
            *value = "0,17,18".into();
        } else {
            params.parameters.push(("pids".into(), "0,17,18".into()));
        }
        let key = (server, params.source, params.frequency_mhz, params.symbol_rate, params.modulation.clone());
        if seen.insert(key) {
            transponders.push((server, params));
        }
    }
    if transponders.is_empty() { return; }

    loop {
        let mut tuner_busy = false;
        for (server, params) in &transponders {
            // Concurrent EPG is opt-in. Require at least three independently
            // discovered tuners while live TV is active: one for playback, one
            // for EPG, and one left free for interactive/recording work.
            let live_active = live_playback_ready.load(Ordering::Acquire);
            let pool = match crate::satip_pool::shared_tuner_pool(&pools, *server).await {
                Ok(pool) => pool,
                Err(_) => continue,
            };
            if live_active && (!allow_during_live.load(Ordering::Acquire) || pool.capacity() < 3) {
                tuner_busy = true;
                continue;
            }
            let mut lease = match pool.try_tune(params).await {
                Ok(Some(lease)) => lease,
                Ok(None) => { tuner_busy = true; continue; }
                Err(_) => continue,
            };
            let transport = lease.session().negotiated_transport.as_deref().unwrap_or("");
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

            while tokio::time::Instant::now() < deadline
                && (!live_playback_ready.load(Ordering::Acquire)
                    || (allow_during_live.load(Ordering::Acquire) && pool.capacity() >= 3))
            {
                match tokio::time::timeout(
                    Duration::from_secs(2),
                    lease.session().receive_rtp(&mut buffer),
                ).await {
                    Ok(Ok((length, source))) if source == expected_rtp => {
                        if let Ok(packet) = RtpPacket::parse(&buffer[..length]) {
                            if let Ok(ts) = packet.mpeg_ts() {
                                for ts_packet in ts.chunks_exact(188) {
                                    if let Ok(sections) = sdt_assembler.push_ts_packet(ts_packet) {
                                        for section in sections {
                                            if let Ok(services) = fritz_tv_core::DvbService::parse_sdt_section(&section) {
                                                for service in services {
                                                    service_names.insert(service.service_id, service.name);
                                                }
                                            }
                                        }
                                    }
                                    if let Ok(sections) = eit_assembler.push_ts_packet(ts_packet) {
                                        for section in sections {
                                            if let Ok(events) = fritz_tv_core::EitEvent::parse_section(&section) {
                                                for event in events {
                                                    let mut programme = event.programme;
                                                    if let Some(service_name) = service_names.get(&event.service_id) {
                                                        if let Some(channel_name) = channel_names.get(&normalize_epg_channel_name(service_name)) {
                                                            programme.channel_id = channel_name.clone();
                                                        }
                                                    }
                                                    enqueue_eit(&eit_queue, programme);
                                                }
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
                    if lease.session_mut().keep_alive().await.is_err() { break; }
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
        tokio::time::sleep(if tuner_busy { Duration::from_secs(30) } else { Duration::from_secs(15 * 60) }).await;
    }
}

async fn run_satip_stream(
    host: String,
    port: u16,
    params: DvbCParams,
    input: TsInput,
    mut stop: oneshot::Receiver<()>,
    channel_names: HashMap<String, String>,
    eit_queue: Arc<Mutex<Vec<Programme>>>,
    progress: Arc<Mutex<Option<String>>>,
    bitrate: Arc<Mutex<Option<String>>>,
    satip_log: Arc<Mutex<Vec<String>>>,
    tuner_pools: Arc<Mutex<HashMap<SocketAddr, TunerPool>>>,
    signal_quality: Arc<Mutex<Option<u8>>>,
    rtp_activity: Arc<Mutex<Option<Instant>>>,
    watch_ready: Arc<AtomicBool>,
    generation_counter: Arc<AtomicU64>,
    watch_generation: u64,
    require_spare_tuner: bool,
    timeshift_writer: Option<TimeshiftWriter>,
    timeshift_store: Option<TimeshiftStore>,
    timeshift_cursor: Arc<Mutex<Option<TimeshiftCursor>>>,
    timeshift_playback_active: Arc<AtomicBool>,
) -> Result<(), String> {
    let mut addresses = tokio::net::lookup_host((host.as_str(), port))
        .await.map_err(|error| format!("Could not resolve SAT>IP server: {error}"))?;
    let server: SocketAddr = addresses.find(|address| address.is_ipv4())
        .ok_or_else(|| "SAT>IP server has no IPv4 address".to_owned())?;
    if let Ok(mut slot) = progress.lock() {
        *slot = Some("Discovering SAT>IP tuner capacity…".into());
    }
    let pool = tokio::select! {
        result = crate::satip_pool::shared_tuner_pool(&tuner_pools, server) => result?,
        _ = &mut stop => return Ok(()),
    };
    if let Ok(mut slot) = progress.lock() {
        *slot = Some("Waiting for an available SAT>IP tuner…".into());
    }
    // A channel can be superseded while the tuner pool is acquiring an idle
    // slot. Keep this phase cancellable too, otherwise rapid selections can
    // leave obsolete tune requests queued behind an earlier session.
    let lease = if require_spare_tuner {
        tokio::select! {
            result = pool.try_tune(&params) => result
                .map_err(|error| format!("SAT>IP tuner allocation failed: {error}"))?
                .ok_or_else(|| "No spare FRITZ!Box SAT>IP tuner is available; main playback was left untouched.".to_owned())?,
            _ = &mut stop => return Ok(()),
        }
    } else {
        tokio::select! {
            result = pool.tune(&params) => result.map_err(|error| format!("SAT>IP tune failed: {error}"))?,
            _ = &mut stop => return Ok(()),
        }
    };
    if let Ok(mut entries) = satip_log.lock() {
        entries.push(format!("RTSP SETUP request:\n{}", lease.session().setup_request));
        entries.push(format!("RTSP SETUP response:\n{}", lease.session().setup_response));
        entries.push(format!("RTSP PLAY request:\n{}", lease.session().play_request));
        entries.push(format!("RTSP PLAY response:\n{}", lease.session().play_response));
    }
    let client_port = lease.session().rtp.local_addr().map(|address| address.port()).unwrap_or_default();
    let negotiated_transport = lease.session().negotiated_transport.as_deref()
        .unwrap_or("Transport header missing").to_owned();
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
    // Keep unexpected RTP sources visible: silently discarding them can look
    // exactly like a dead SAT>IP stream even while UDP datagrams are arriving.
    let mut unexpected_rtp_sources = HashMap::<SocketAddr, (u64, u64, Option<u16>, Option<u32>)>::new();
    let mut diagnostic_packets = 0u64;
    let mut diagnostic_valid_rtp = 0u64;
    let mut diagnostic_bytes = 0u64;
    let mut last_rtp_sequence: Option<u16> = None;
    // The watchdog needs freshness, not a mutex write for every datagram.
    // Publish activity at 4 Hz while keeping first-packet detection immediate.
    let mut last_rtp_activity_publish: Option<Instant> = None;
    let mut rtp_sequence_gaps = 0u64;
    let mut rtp_sequence_reordered = 0u64;
    let mut timeshift_sequence = 0u64;
    let mut timeshift_queue_drops = 0u64;
    let mut reported_timeshift_error: Option<String> = None;

    // Disk playback runs on its own thread. It may block when the decoder is
    // paused or back-pressured, but SAT>IP capture and disk writing continue
    // independently on this async receive task and the writer worker.
    let reader_stop = Arc::new(AtomicBool::new(false));
    if let Some(store) = timeshift_store.clone() {
        let cursor = TimeshiftCursor::at_live_edge(store.clone())
            .map_err(|error| format!("Could not initialise timeshift cursor: {error}"))?;
        if let Ok(mut slot) = timeshift_cursor.lock() { *slot = Some(cursor); }
        let reader_input = input.clone();
        let reader_stop_thread = reader_stop.clone();
        let reader_cursor = timeshift_cursor.clone();
        let reader_playback_active = timeshift_playback_active.clone();
        std::thread::Builder::new()
            .name("fritz-tv-timeshift-reader".into())
            .spawn(move || {
                while !reader_stop_thread.load(Ordering::Acquire) {
                    if !reader_playback_active.load(Ordering::Acquire) {
                        // This worker is intentionally dormant during live viewing.
                        // Avoid waking 200 times per second while no disk read is needed.
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                    // Keep the cursor lock through publication. A seek or
                    // go-live operation must not be overtaken by a chunk that
                    // was read from the previous cursor position.
                    let next = reader_cursor.lock().ok()
                        .and_then(|mut slot| slot.as_mut().map(|cursor| {
                            match cursor.read_next(64 * 1024) {
                                Ok(Some(bytes)) => reader_input.push_ts(&bytes)
                                    .map(|_| Some(()))
                                    .map_err(|error| (false, error.to_string())),
                                Ok(None) => Ok(None),
                                Err(error) => Err((true, error.to_string())),
                            }
                        }));
                    match next {
                        Some(Ok(Some(()))) => {}
                        Some(Ok(None)) => std::thread::sleep(Duration::from_millis(20)),
                        Some(Err((true, _error))) => {
                            if let Ok(mut slot) = reader_cursor.lock() {
                                *slot = TimeshiftCursor::at_oldest(store.clone()).ok();
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Some(Err((false, _error))) => {
                            if reader_stop_thread.load(Ordering::Acquire) { break; }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        None => std::thread::sleep(Duration::from_millis(20)),
                    }
                }
            })
            .map_err(|error| format!("Could not start timeshift playback reader: {error}"))?;
    } else if let Ok(mut slot) = timeshift_cursor.lock() {
        *slot = None;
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
    let mut last_rtcp_at: Option<Instant> = None;
    let mut last_rtcp_lock: Option<bool> = None;
    // EIT/SDT is metadata, not media. Filter only its TS packets here and
    // assemble/parse sections on a separate bounded worker.
    let (eit_sender, eit_receiver) = std::sync::mpsc::sync_channel::<Vec<u8>>(64);
    let eit_worker = std::thread::Builder::new()
        .name("fritz-tv-eit-parser".into())
        .spawn(move || {
            let mut sdt_assembler = fritz_tv_core::EitSectionAssembler::for_pid(0x0011);
            let mut eit_assembler = fritz_tv_core::EitSectionAssembler::default();
            let mut service_names = HashMap::<u16, String>::new();
            while let Ok(bytes) = eit_receiver.recv() {
                for ts_packet in bytes.chunks_exact(188) {
                    let pid = (((ts_packet[1] & 0x1f) as u16) << 8) | ts_packet[2] as u16;
                    if pid == 0x0011 {
                        if let Ok(sections) = sdt_assembler.push_ts_packet(ts_packet) {
                            for section in sections {
                                if let Ok(services) = fritz_tv_core::DvbService::parse_sdt_section(&section) {
                                    for service in services {
                                        service_names.insert(service.service_id, service.name);
                                    }
                                }
                            }
                        }
                    } else if pid == 0x0012 {
                        if let Ok(sections) = eit_assembler.push_ts_packet(ts_packet) {
                            for section in sections {
                                if let Ok(events) = fritz_tv_core::EitEvent::parse_section(&section) {
                                    for event in events {
                                        let mut programme = event.programme;
                                        if let Some(service_name) = service_names.get(&event.service_id) {
                                            if let Some(channel_name) = channel_names.get(&normalize_epg_channel_name(service_name)) {
                                                programme.channel_id = channel_name.clone();
                                            }
                                        }
                                        enqueue_eit(&eit_queue, programme);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });
    let eit_sender = match eit_worker {
        Ok(_) => Some(eit_sender),
        Err(error) => {
            if let Ok(mut entries) = satip_log.lock() {
                entries.push(format!("EIT metadata worker unavailable: {error}"));
            }
            None
        }
    };
    let mut requested_stop = false;
    let receive_result = {
        let mut keepalive = tokio::time::interval(Duration::from_secs(25));
        keepalive.tick().await;
        let mut transport_diagnostics = tokio::time::interval(Duration::from_secs(5));
        transport_diagnostics.tick().await;
        let keepalive_task = async {
        loop {
            keepalive.tick().await;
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
                    return Err(format!("SAT>IP keepalive failed: {error}"));
                }
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), String>(())
    };
    tokio::pin!(keepalive_task);
        loop {
        match tokio::select! {
            result = lease.session().receive_rtp_timeout(&mut buffer) => result,
            // RTCP status packets can arrive continuously even when RTP has
            // stopped. Keep the RTSP session alive on an independent timer;
            // tying OPTIONS to an RTP receive timeout lets RTCP traffic starve
            // keepalives until the FRITZ!Box's 60-second session expires.
            _ = transport_diagnostics.tick() => {
                let unexpected = unexpected_rtp_sources.iter()
                    .map(|(source, (count, bytes, sequence, ssrc))| {
                        format!("{source}: {count} datagrams/{bytes} bytes, last seq={sequence:?}, SSRC={ssrc:?}")
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                let last_rtp_age = rtp_activity.lock().ok()
                    .and_then(|activity| activity.map(|at| at.elapsed().as_secs_f64()));
                let last_rtcp_age = last_rtcp_at.map(|at| at.elapsed().as_secs_f64());
                let tuner_quality = signal_quality.lock().ok().and_then(|quality| *quality);
                let accepted_rate = diagnostic_packets as f64 / 5.0;
                let accepted_mbit = diagnostic_bytes as f64 * 8.0 / 5_000_000.0;
                // Storage health is optional telemetry; inspect it periodically
                // outside the per-datagram receive path.
                if let Some(writer) = &timeshift_writer {
                    let current_error = writer.last_error().ok().flatten();
                    if current_error != reported_timeshift_error {
                        if let Some(error) = &current_error {
                            if let Ok(mut entries) = satip_log.lock() {
                                entries.push(format!("Timeshift disk writer error: {error}"));
                            }
                            if let Ok(mut slot) = progress.lock() {
                                *slot = Some(format!("Timeshift storage error: {error}"));
                            }
                        }
                        reported_timeshift_error = current_error;
                    }
                }
                if let Ok(mut entries) = satip_log.lock() {
                    entries.push(format!(
                        "SAT>IP transport diagnostic: expected-source UDP={diagnostic_packets} datagrams/{diagnostic_bytes} bytes ({accepted_rate:.1} pkt/s, {accepted_mbit:.3} Mbit/s); valid RTP={diagnostic_valid_rtp}; last valid RTP age={}s; forward sequence gaps/repeats-or-reorders={rtp_sequence_gaps}/{rtp_sequence_reordered}; RTCP datagrams={rtcp_packets} (last {}s ago); tuner quality={tuner_quality:?}; unexpected sources=[{}]",
                        last_rtp_age.map(|age| format!("{age:.1}")).unwrap_or_else(|| "never".into()),
                        last_rtcp_age.map(|age| format!("{age:.1}")).unwrap_or_else(|| "never".into()),
                        if unexpected.is_empty() { "none".into() } else { unexpected }
                    ));
                }
                diagnostic_packets = 0;
                diagnostic_valid_rtp = 0;
                diagnostic_bytes = 0;
                continue;
            }
            keepalive_result = &mut keepalive_task => {
                break keepalive_result;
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
                        last_rtcp_at = Some(Instant::now());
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
                    let stats = unexpected_rtp_sources.entry(source).or_insert((0, 0, None, None));
                    stats.0 = stats.0.saturating_add(1);
                    stats.1 = stats.1.saturating_add(length as u64);
                    let packet_info = match RtpPacket::parse(&buffer[..length]) {
                        Ok(packet) => {
                            stats.2 = Some(packet.sequence_number);
                            stats.3 = Some(packet.ssrc);
                            format!("RTP PT={} seq={} timestamp={} SSRC={:08x}", packet.payload_type, packet.sequence_number, packet.timestamp, packet.ssrc)
                        }
                        Err(error) => format!("not valid RTP: {error}"),
                    };
                    if stats.0 == 1 || stats.0 % 100 == 0 {
                        if let Ok(mut entries) = satip_log.lock() {
                            entries.push(format!(
                                "Unexpected SAT>IP RTP source {source}: {} datagrams/{} bytes received; negotiated source is {expected_rtp}; last packet {packet_info}. Discarding.",
                                stats.0, stats.1
                            ));
                        }
                    }
                    continue;
                }
                received_packets += 1;
                diagnostic_packets += 1;
                diagnostic_bytes += length as u64;
                window_packets += 1;
                window_bytes += length as u64;
                if !packet_diagnostics_logged {
                    *packet_sizes.entry(length).or_default() += 1;
                    if packet_samples.len() < 3 {
                        let sample = buffer[..length.min(16)].iter()
                            .map(|byte| format!("{byte:02x}")).collect::<Vec<_>>().join(" ");
                        packet_samples.push(format!("{source} ({length} bytes): {sample}"));
                    }
                }
                if last_rate_update.elapsed() >= Duration::from_secs(2) {
                    let elapsed = last_rate_update.elapsed().as_secs_f64().max(0.001);
                    let packets_per_second = window_packets as f64 / elapsed;
                    let bits_per_second = (window_bytes as f64 * 8.0) / elapsed;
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
                        diagnostic_valid_rtp += 1;
                        if let Some(previous) = last_rtp_sequence {
                            let delta = packet.sequence_number.wrapping_sub(previous);
                            if delta > 1 && delta < 0x8000 {
                                rtp_sequence_gaps = rtp_sequence_gaps.saturating_add((delta - 1) as u64);
                            } else if delta == 0 || delta >= 0x8000 {
                                rtp_sequence_reordered = rtp_sequence_reordered.saturating_add(1);
                            }
                        }
                        last_rtp_sequence = Some(packet.sequence_number);
                        packet
                    }
                    Err(error) => {
                        invalid_rtp_packets += 1;
                        if !packet_diagnostics_logged {
                            *invalid_rtp_reasons.entry(error.to_string()).or_default() += 1;
                        }
                        let packet_info = format!("invalid RTP from {source}: {error} ({} bytes)", length);
                        if received_packets == 1 || received_packets % 100 == 0 {
                            if let Ok(mut slot) = progress.lock() {
                                *slot = Some(format!(
                                    "SAT>IP: {received_packets} UDP packets; {valid_rtp_packets} valid RTP; {invalid_rtp_packets} invalid. {packet_info}"
                                ));
                            }
                        }
                log_satip_packet_diagnostics(&satip_log, received_packets, empty_rtp_packets, &packet_sizes, &payload_types, &invalid_rtp_reasons, &invalid_ts_reasons, &packet_samples, &mut packet_diagnostics_logged);
                        continue;
                    }
                };
                if !packet_diagnostics_logged {
                    *payload_types.entry(packet.payload_type).or_default() += 1;
                }
                if packet.payload.is_empty() {
                    empty_rtp_packets += 1;
                    log_satip_packet_diagnostics(&satip_log, received_packets, empty_rtp_packets, &packet_sizes, &payload_types, &invalid_rtp_reasons, &invalid_ts_reasons, &packet_samples, &mut packet_diagnostics_logged);
                    continue;
                }
                // Discard empty RTP keepalives before they reach rtpmp2tdepay.
                // Publish every usable datagram unchanged; GStreamer handles
                // jitter buffering, depayloading, demuxing and decoding.
                if let Err(error) = input.push_rtp(&buffer[..length]) {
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
                // The raw RTP datagram has already been published to the
                // bounded RAM-backed GStreamer input above.
                // Track valid media RTP separately from the already-published
                // datagram so transport activity is not confused with TS parsing.
                if packet.payload_type == 33
                    && last_rtp_activity_publish.map_or(true, |last| last.elapsed() >= Duration::from_millis(250))
                {
                    if let Ok(mut activity) = rtp_activity.lock() {
                        *activity = Some(Instant::now());
                    }
                    last_rtp_activity_publish = Some(Instant::now());
                }
                let transport_stream = match packet.mpeg_ts() {
                    Ok(data) => {
                        valid_ts_packets += (data.len() / 188) as u64;
                        data
                    }
                    Err(error) => {
                        invalid_ts_packets += 1;
                        if !packet_diagnostics_logged {
                            *invalid_ts_reasons.entry(error.to_string()).or_default() += 1;
                        }
                        let packet_info = format!("RTP parsed, MPEG-TS rejected: {error}");
                        if received_packets == 1 || received_packets % 100 == 0 {
                            if let Ok(mut slot) = progress.lock() {
                                *slot = Some(format!(
                                    "SAT>IP: {received_packets} UDP; {valid_rtp_packets} valid RTP; {valid_ts_packets} TS packets; {invalid_ts_packets} invalid TS. {packet_info}"
                                ));
                            }
                        }
                        log_satip_packet_diagnostics(&satip_log, received_packets, empty_rtp_packets, &packet_sizes, &payload_types, &invalid_rtp_reasons, &invalid_ts_reasons, &packet_samples, &mut packet_diagnostics_logged);
                        continue;
                    }
                };
                // Persist the validated MPEG-TS payload on a dedicated bounded
                // worker. A slow disk or full queue never blocks RTP reception;
                // queue overflow invalidates the old timeshift window on the
                // next accepted sequence rather than corrupting playback.
                if let Some(writer) = &timeshift_writer {
                    // Store the MPEG-TS payloads in RTP sequence order rather
                    // than UDP arrival order. A bounded gap forces the writer
                    // to invalidate the previous window before later packets.
                    let reordered = rtp_reorder.push(packet.sequence_number, transport_stream);
                    if reordered.discontinuity {
                        timeshift_sequence = timeshift_sequence.wrapping_add(1);
                        if let Ok(mut entries) = satip_log.lock() {
                            entries.push("Timeshift capture detected an RTP sequence gap; the old rewind window will be reset.".into());
                        }
                    }
                    for payload in reordered.payloads {
                        let sequence = timeshift_sequence;
                        timeshift_sequence = timeshift_sequence.wrapping_add(1);
                        match writer.try_append(sequence, &payload) {
                            Ok(true) => {}
                            Ok(false) => {
                                timeshift_queue_drops = timeshift_queue_drops.saturating_add(1);
                                if timeshift_queue_drops == 1 || timeshift_queue_drops % 100 == 0 {
                                    if let Ok(mut entries) = satip_log.lock() {
                                        entries.push(format!("Timeshift writer queue full; {timeshift_queue_drops} capture chunks dropped. The rewind window resets at the next accepted chunk."));
                                    }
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
                if let Some(sender) = &eit_sender {
                    // Allocate only when a datagram actually contains SDT/EIT.
                    let mut metadata_packets: Option<Vec<u8>> = None;
                    for ts_packet in transport_stream.chunks_exact(188) {
                        let pid = (((ts_packet[1] & 0x1f) as u16) << 8) | ts_packet[2] as u16;
                        if pid == 0x0011 || pid == 0x0012 {
                            metadata_packets.get_or_insert_with(|| Vec::with_capacity(188 * 7))
                                .extend_from_slice(ts_packet);
                        }
                    }
                    if let Some(metadata_packets) = metadata_packets {
                        let _ = sender.try_send(metadata_packets);
                    }
                }
                log_satip_packet_diagnostics(&satip_log, received_packets, empty_rtp_packets, &packet_sizes, &payload_types, &invalid_rtp_reasons, &invalid_ts_reasons, &packet_samples, &mut packet_diagnostics_logged);
            }
            Err(SatIpError::Timeout) => {
                if received_packets == 0 {
                    if let Ok(mut slot) = progress.lock() {
                        *slot = Some("SAT>IP RTSP session is active, but no RTP packets have arrived yet.".into());
                    }
                }
                // The independent 25-second keepalive timer above handles
                // RTSP session maintenance. RTP receive timeouts are only
                // useful for reporting an idle transport stream.
            }
            Err(error) => break Err(format!("SAT>IP receive failed: {error}")),
        }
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
    let ports = transport.split(';')
        .map(str::trim)
        .find_map(|parameter| parameter.strip_prefix("server_port="))?;
    let (rtp, rtcp) = ports.split_once('-')?;
    let rtp = rtp.parse::<u16>().ok()?;
    let rtcp = rtcp.parse::<u16>().ok()?;
    if rtp == 0 || rtcp == 0 || rtp == rtcp { return None; }
    Some((rtp, rtcp))
}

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
    if *logged || received_packets < 100 { return; }
    if let Ok(mut entries) = satip_log.lock() {
        entries.push(format!(
            "SAT>IP first 100-packet diagnostics:\nEmpty RTP packets: {empty_rtp_packets}\nDatagram sizes: {packet_sizes:?}\nRTP payload types: {payload_types:?}\nInvalid RTP reasons: {invalid_rtp:?}\nRejected MPEG-TS reasons: {invalid_ts:?}\nPacket header samples:\n{}",
            samples.join("\n")
        ));
    }
    *logged = true;
}



#[cfg(test)]
mod recording_title_matching_tests {
    use super::{recording_title_matches, weekday_from_label, weekday_name};

    #[test]
    fn matches_episode_details_after_the_series_title() {
        assert!(recording_title_matches("The News", "The News: Episode 42"));
        assert!(recording_title_matches("Café News", "Café News - Evening edition"));
        assert!(recording_title_matches("The News", "the news"));
    }

    #[test]
    fn does_not_match_unrelated_or_partial_words() {
        assert!(!recording_title_matches("News", "Newsroom"));
        assert!(!recording_title_matches("The News", "Late News"));
        assert!(!recording_title_matches("", "News"));
    }

    #[test]
    fn weekday_labels_round_trip() {
        for day in 0..=6 {
            assert_eq!(weekday_from_label(weekday_name(day)), Some(day));
        }
        assert_eq!(weekday_from_label("Every day"), None);
    }
}

#[cfg(test)]
mod channel_variant_tests {
    use super::{channel_variant_suffix, variant_identity};

    #[test]
    fn identifies_hd_and_sd_suffixes_without_changing_channel_identity() {
        assert_eq!(variant_identity("BBC One HD"), Some(("bbc one".into(), true)));
        assert_eq!(variant_identity("BBC One SD"), Some(("bbc one".into(), false)));
        assert_eq!(channel_variant_suffix("NPO 1-HD").map(|(name, hd)| (name, hd)), Some(("NPO 1", true)));
    }

    #[test]
    fn groups_explicit_hd_sd_and_unlabelled_counterparts_once() {
        use super::{group_channel_variants, ChannelData};
        let channels: Vec<ChannelData> = vec![
            ("BBC One HD".into(), "TV".into(), "rtsp://example/hd".into(), Some("hd.png".into()), None, None, None, None),
            ("BBC One SD".into(), "TV".into(), "rtsp://example/sd".into(), Some("sd.png".into()), None, None, None, None),
            ("NPO 1".into(), "TV".into(), "rtsp://example/npo-sd".into(), None, None, None, None, None),
            ("NPO 1 HD".into(), "TV".into(), "rtsp://example/npo-hd".into(), None, None, None, None, None),
            ("CNN International".into(), "TV".into(), "https://example/cnn".into(), None, None, None, None, None),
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
        use super::{group_channel_variants, ChannelData};
        let channels: Vec<ChannelData> = vec![
            ("Das Erste".into(), "TV".into(), "rtsp://example/hd".into(), None, None, None, None, Some(true)),
            ("Das Erste".into(), "TV".into(), "rtsp://example/sd".into(), None, None, None, None, Some(false)),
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
    use super::{programme_matches_channel, ChannelEntry, Programme};

    #[test]
    fn matches_disney_tv_epg_after_channel_rename() {
        let channel = ChannelEntry {
            name: "Disney Channel".into(), detail: "TV".into(), url: "rtsp://example/disney".into(),
            logo: None, tvg_id: None, hd_url: None, sd_url: None,
        };
        let programme = Programme {
            id: "disney-1".into(), channel_id: "Disney TV".into(), title: "Programme".into(),
            subtitle: None, description: None, category: None, start: 1, end: 2,
        };
        assert!(programme_matches_channel(&programme, &channel));
    }

    #[test]
    fn matches_disney_channel_name_when_playlist_uses_new_brand() {
        let channel = ChannelEntry {
            name: "Disney TV".into(), detail: "TV".into(), url: "rtsp://example/disney".into(),
            logo: None, tvg_id: None, hd_url: None, sd_url: None,
        };
        let programme = Programme {
            id: "disney-2".into(), channel_id: "Disney Channel".into(), title: "Programme".into(),
            subtitle: None, description: None, category: None, start: 1, end: 2,
        };
        assert!(programme_matches_channel(&programme, &channel));
    }

    #[test]
    fn matches_epg_entries_after_hd_sd_suffix_normalization() {
        let channel = ChannelEntry {
            name: "NPO 1".into(), detail: "TV".into(), url: "rtsp://example/hd".into(),
            logo: None, tvg_id: None, hd_url: Some("rtsp://example/hd".into()),
            sd_url: Some("rtsp://example/sd".into()),
        };
        let programme = Programme {
            id: "1".into(), channel_id: "NPO 1 HD".into(), title: "News".into(),
            subtitle: None, description: None, category: None, start: 1, end: 2,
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
            negotiated_server_ports("RTP/AVP;unicast;client_port=15000-15001;server_port=5002-5003;source=192.168.42.1"),
            Some((5002, 5003))
        );
    }

    #[test]
    fn rejects_missing_or_invalid_server_ports() {
        assert_eq!(negotiated_server_ports("RTP/AVP;unicast;client_port=15000-15001"), None);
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
