use cosmic::iced::{Alignment, Length, Subscription};
use cosmic::prelude::*;
use cosmic::widget;
use fritz_tv_core::Playlist;
use fritz_tv_playback::{Player, VideoFrame};
use fritz_tv_store::Store;
use std::path::{Path, PathBuf};
use std::time::Duration;
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page { Tv, Radio, Guide, Recordings }

impl Page {
    fn title(self) -> &'static str {
        match self {
            Self::Tv => "TV channels",
            Self::Radio => "Radio channels",
            Self::Guide => "Programme guide",
            Self::Recordings => "Recordings",
        }
    }
}

#[derive(Debug, Clone)]
struct ChannelEntry {
    name: String,
    detail: String,
    url: String,
}

#[derive(Debug, Clone)]
pub enum Message {
    SelectPage(Page),
    SelectChannel(usize),
    ImportPlaylist,
    PlaylistLoaded(Result<(Vec<(String, String, String)>, Vec<(String, String, String)>, String), String>),
    LibraryLoaded(Result<(Vec<(String, String, String)>, Vec<(String, String, String)>), String>),
    FrameTick,
    StopPlayback,
    ToggleMute,
    VolumeDown,
    VolumeUp,
}

pub struct TvApp {
    core: cosmic::Core,
    page: Page,
    selected_channel: Option<usize>,
    tv_channels: Vec<ChannelEntry>,
    radio_channels: Vec<ChannelEntry>,
    player: Option<Player>,
    video_frame: Option<VideoFrame>,
    volume: f64,
    muted: bool,
    status: String,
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
        let app = Self {
            core,
            page: Page::Tv,
            selected_channel: None,
            tv_channels: Vec::new(),
            radio_channels: Vec::new(),
            player,
            video_frame: None,
            volume: 1.0,
            muted: false,
            status,
        };
        let title_task = app.set_window_title("COSMIC FRITZ! TV");
        let library_task = cosmic::task::future(async {
            Message::LibraryLoaded(load_saved_channels().await)
        });
        (app, Task::batch(vec![title_task, library_task]))
    }

    fn view(&self) -> Element<'_, Message> {
        let sidebar = widget::column::with_capacity(5)
            .push(widget::text::title3("COSMIC FRITZ! TV"))
            .push(nav_button("TV", Page::Tv))
            .push(nav_button("Radio", Page::Radio))
            .push(nav_button("Guide", Page::Guide))
            .push(nav_button("Recordings", Page::Recordings))
            .spacing(12)
            .width(220);

        let main = match self.page {
            Page::Tv => self.channel_page(&self.tv_channels),
            Page::Radio => self.channel_page(&self.radio_channels),
            Page::Guide => placeholder_page("Programme guide", "Programme data will appear here when an EPG source is configured."),
            Page::Recordings => placeholder_page("Recordings", "Scheduled and completed recordings will appear here."),
        };

        let content = widget::row::with_capacity(2)
            .push(sidebar)
            .push(widget::container(main).width(Length::Fill).height(Length::Fill))
            .spacing(24)
            .height(Length::Fill);

        widget::container(content)
            .padding(24)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn subscription(&self) -> Subscription<Self::Message> {
        if self.selected_channel.is_some() && self.player.is_some() {
            cosmic::iced::time::every(Duration::from_millis(33)).map(|_| Message::FrameTick)
        } else {
            Subscription::none()
        }
    }

    fn update(&mut self, message: Message) -> Task<cosmic::Action<Message>> {
        match message {
            Message::SelectPage(page) => {
                self.page = page;
                self.selected_channel = None;
            }
            Message::ImportPlaylist => {
                return cosmic::task::future(async {
                    Message::PlaylistLoaded(import_playlist().await)
                });
            }
            Message::LibraryLoaded(result) => match result {
                Ok((tv, radio)) => {
                    self.tv_channels = tv.into_iter().map(|(name, detail, url)| ChannelEntry { name, detail, url }).collect();
                    self.radio_channels = radio.into_iter().map(|(name, detail, url)| ChannelEntry { name, detail, url }).collect();
                    if !self.tv_channels.is_empty() || !self.radio_channels.is_empty() {
                        self.status = format!("Loaded {} TV and {} radio channels from the local library.", self.tv_channels.len(), self.radio_channels.len());
                    }
                }
                Err(error) => self.status = format!("Could not load the local library: {error}"),
            },
            Message::PlaylistLoaded(result) => match result {
                Ok((tv, radio, source)) => {
                    self.tv_channels = tv.into_iter().map(|(name, detail, url)| ChannelEntry { name, detail, url }).collect();
                    self.radio_channels = radio.into_iter().map(|(name, detail, url)| ChannelEntry { name, detail, url }).collect();
                    self.status = format!("Imported {} TV and {} radio channels from {}", self.tv_channels.len(), self.radio_channels.len(), source);
                }
                Err(error) if error == "Import cancelled" => {}
                Err(error) => self.status = format!("Playlist import failed: {error}"),
            },
            Message::SelectChannel(index) => {
                let selected = match self.page {
                    Page::Tv => self.tv_channels.get(index).cloned(),
                    Page::Radio => self.radio_channels.get(index).cloned(),
                    _ => None,
                };
                if let Some(channel) = selected {
                    self.selected_channel = Some(index);
                    self.video_frame = None;
                    self.status = format!("Opening {}…", channel.name);
                    if let Some(player) = &self.player {
                        if let Err(error) = player.play_uri(&channel.url) {
                            self.status = format!("Could not play {}: {error}", channel.name);
                        }
                    } else {
                        self.status = "GStreamer is unavailable. Install the GStreamer runtime packages to play streams.".into();
                    }
                }
            }
            Message::StopPlayback => {
                if let Some(player) = &self.player { let _ = player.stop(); }
                self.selected_channel = None;
                self.video_frame = None;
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
                self.status = format!("Volume: {}%", (self.volume * 100.0).round() as u32);
            }
            Message::VolumeUp => {
                self.volume = (self.volume + 0.05).min(1.0);
                if let Some(player) = &self.player { player.set_volume(self.volume); }
                self.status = format!("Volume: {}%", (self.volume * 100.0).round() as u32);
            }
            Message::FrameTick => {
                if let Some(player) = &self.player {
                    if let Some(error) = player.poll_error() {
                        self.status = format!("Playback error: {error}");
                    } else if let Some(frame) = player.latest_frame() {
                        let is_new = self.video_frame.as_ref().map(|current| current.sequence) != Some(frame.sequence);
                        if is_new {
                            self.video_frame = Some(frame);
                        }
                    }
                }
            }
        }
        Task::none()
    }
}

impl TvApp {
    fn channel_page(&self, channels: &[ChannelEntry]) -> Element<'_, Message> {
        let mut list = widget::column::with_capacity(channels.len().max(1)).spacing(6);
        if channels.is_empty() {
            list = list.push(widget::text::body("No channels loaded. Import an M3U or M3U8 playlist to get started."));
        } else {
            for (index, channel) in channels.iter().enumerate() {
                let label = format!("{}  ·  {}", channel.name, channel.detail);
                list = list.push(widget::button::text(label).on_press(Message::SelectChannel(index)).width(Length::Fill));
            }
        }

        let preview_content: Element<'_, Message> = if let Some(frame) = &self.video_frame {
            let handle = cosmic::iced::widget::image::Handle::from_rgba(
                frame.width,
                frame.height,
                frame.pixels.as_ref().clone(),
            );
            widget::image(handle).width(Length::Fill).height(Length::Fill).into()
        } else {
            widget::column::with_capacity(2)
                .push(widget::text::title2("TV preview"))
                .push(widget::text::body("Select a channel to start playback. Video is rendered inside this COSMIC window."))
                .align_x(Alignment::Center)
                .spacing(12)
                .into()
        };

        let preview = widget::container(preview_content)
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill);

        widget::column::with_capacity(6)
            .push(widget::text::title1(self.page.title()))
            .push(widget::text::body(&self.status))
            .push(widget::row::with_capacity(5)
                .push(widget::button::text("Import M3U / M3U8…").on_press(Message::ImportPlaylist))
                .push(widget::button::text("Stop").on_press(Message::StopPlayback))
                .push(widget::button::text(if self.muted { "Unmute" } else { "Mute" }).on_press(Message::ToggleMute))
                .push(widget::button::text("Volume −").on_press(Message::VolumeDown))
                .push(widget::button::text("Volume +").on_press(Message::VolumeUp))
                .spacing(8))
            .push(widget::row::with_capacity(2)
                .push(widget::container(list).width(300).height(Length::Fill))
                .push(preview)
                .spacing(20)
                .height(Length::Fill))
            .spacing(16)
            .height(Length::Fill)
            .into()
    }
}

fn nav_button(label: &'static str, target: Page) -> Element<'static, Message> {
    widget::button::text(label).on_press(Message::SelectPage(target)).into()
}

fn placeholder_page<'a>(title: &'a str, description: &'a str) -> Element<'a, Message> {
    widget::column::with_capacity(2)
        .push(widget::text::title1(title))
        .push(widget::text::body(description))
        .spacing(16)
        .into()
}

async fn import_playlist() -> Result<(Vec<(String, String, String)>, Vec<(String, String, String)>, String), String> {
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
    let database = data_dir.join("tv.sqlite3");
    let mut store = Store::open(database).map_err(|error| error.to_string())?;
    store.import_playlist(&source, &playlist).map_err(|error| error.to_string())?;

    let tv = playlist.tv().map(|channel| {
        let detail = channel.group.clone().unwrap_or_else(|| channel.url.host_str().unwrap_or("Stream").to_owned());
        (channel.name.clone(), detail, channel.url.to_string())
    }).collect();
    let radio = playlist.radio().map(|channel| {
        let detail = channel.group.clone().unwrap_or_else(|| channel.url.host_str().unwrap_or("Stream").to_owned());
        (channel.name.clone(), detail, channel.url.to_string())
    }).collect();

    Ok((tv, radio, path.file_name().unwrap_or_default().to_string_lossy().into_owned()))
}

async fn load_saved_channels() -> Result<(Vec<(String, String, String)>, Vec<(String, String, String)>), String> {
    let database = app_data_dir()?.join("tv.sqlite3");
    if !database.exists() {
        return Ok((Vec::new(), Vec::new()));
    }
    let store = Store::open(database).map_err(|error| error.to_string())?;
    let channels = store.load_channels().map_err(|error| error.to_string())?;
    let mut tv = Vec::new();
    let mut radio = Vec::new();
    for channel in channels {
        let detail = channel.group.clone().unwrap_or_else(|| channel.url.host_str().unwrap_or("Stream").to_owned());
        let entry = (channel.name, detail, channel.url.to_string());
        match channel.kind {
            fritz_tv_core::ChannelKind::Tv => tv.push(entry),
            fritz_tv_core::ChannelKind::Radio => radio.push(entry),
        }
    }
    Ok((tv, radio))
}

fn app_data_dir() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("XDG_DATA_HOME") {
        return Ok(PathBuf::from(path).join("cosmic-fritz-tv"));
    }
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    Ok(PathBuf::from(home).join(".local/share/cosmic-fritz-tv"))
}
