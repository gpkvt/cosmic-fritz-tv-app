use cosmic::iced::{Alignment, Length, Subscription};
use cosmic::prelude::*;
use cosmic::widget;
use fritz_tv_core::{DvbCParams, Playlist, RadioNowPlaying, RtpPacket, SatIpError, TunerPool};
use fritz_tv_playback::{Player, VideoFrame};
use fritz_tv_store::Store;
use std::{path::{Path, PathBuf}, net::SocketAddr, sync::{Arc, Mutex}};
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
    logo: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Message {
    SelectPage(Page),
    SelectChannel(usize),
    ImportPlaylist,
    PlaylistLoaded(Result<(Vec<(String, String, String, Option<String>)>, Vec<(String, String, String, Option<String>)>, String), String>),
    LibraryLoaded(Result<(Vec<(String, String, String, Option<String>)>, Vec<(String, String, String, Option<String>)>), String>),
    FrameTick,
    StopPlayback,
    ToggleMute,
    VolumeDown,
    VolumeUp,
    DiscoverFritzBox,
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
    radio_now_playing: RadioNowPlaying,
    radio_station_logo: Option<String>,
    playback_active: bool,
    satip_task: Option<tokio::task::JoinHandle<()>>,
    satip_error: Arc<Mutex<Option<String>>>,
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
            radio_now_playing: RadioNowPlaying::default(),
            radio_station_logo: None,
            playback_active: false,
            satip_task: None,
            satip_error: Arc::new(Mutex::new(None)),
            status,
        };
        let title_task = app.core.main_window_id()
            .map(|id| app.set_window_title("COSMIC FRITZ! TV".to_owned(), id))
            .unwrap_or_else(Task::none);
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
            Page::Radio => self.radio_page(),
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
        if self.playback_active && self.player.is_some() {
            cosmic::iced::time::every(Duration::from_millis(33)).map(|_| Message::FrameTick)
        } else {
            Subscription::none()
        }
    }

    fn update(&mut self, message: Message) -> Task<cosmic::Action<Message>> {
        match message {
            Message::SelectPage(page) => {
                self.page = page;
            }
            Message::DiscoverFritzBox => {
                self.status = "Searching the LAN for a FRITZ!Box SAT>IP server…".into();
                return cosmic::task::future(async {
                    Message::PlaylistLoaded(import_fritzbox().await)
                });
            }
            Message::ImportPlaylist => {
                return cosmic::task::future(async {
                    Message::PlaylistLoaded(import_playlist().await)
                });
            }
            Message::LibraryLoaded(result) => match result {
                Ok((tv, radio)) => {
                    self.tv_channels = tv.into_iter().map(|(name, detail, url, logo)| ChannelEntry { name, detail, url, logo }).collect();
                    self.radio_channels = radio.into_iter().map(|(name, detail, url, logo)| ChannelEntry { name, detail, url, logo }).collect();
                    if !self.tv_channels.is_empty() || !self.radio_channels.is_empty() {
                        self.status = format!("Loaded {} TV and {} radio channels from the local library.", self.tv_channels.len(), self.radio_channels.len());
                    }
                }
                Err(error) => self.status = format!("Could not load the local library: {error}"),
            },
            Message::PlaylistLoaded(result) => match result {
                Ok((tv, radio, source)) => {
                    self.tv_channels = tv.into_iter().map(|(name, detail, url, logo)| ChannelEntry { name, detail, url, logo }).collect();
                    self.radio_channels = radio.into_iter().map(|(name, detail, url, logo)| ChannelEntry { name, detail, url, logo }).collect();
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
                    if self.page == Page::Radio {
                        self.radio_station_logo = channel.logo.clone();
                        self.radio_now_playing = RadioNowPlaying {
                            station: Some(channel.name.clone()), title: Some("Waiting for programme metadata…".into()),
                            artist: None, album: None, artwork: None, programme: None,
                            programme_description: None, next_programme: None, next_programme_start: None,
                            source_label: Some(if Url::parse(&channel.url).map(|url| url.scheme() == "rtsp").unwrap_or(false) { "FRITZ!Box DVB-C".into() } else { "Internet radio".into() }),
                            service: Some(fritz_tv_core::RadioServiceMetadata {
                                station: Some(channel.name.clone()), ..Default::default()
                            }),
                        };
                    } else {
                        self.radio_station_logo = None;
                    }
                    self.status = format!("Opening {}…", channel.name);
                    if let Some(task) = self.satip_task.take() { task.abort(); }
                    if let Some(player) = &mut self.player {
                        let parsed_url = Url::parse(&channel.url).ok();
                        let satip_params = parsed_url.as_ref()
                            .map(DvbCParams::from_satip_url)
                            .transpose();
                        match satip_params {
                            Ok(Some(Some(params))) => {
                                match player.start_mpeg_ts() {
                                    Ok(input) => {
                                        player.set_volume(self.volume);
                                        player.set_muted(self.muted);
                                        let url = parsed_url.expect("parsed SAT>IP URL exists");
                                        let host = url.host_str().unwrap_or_default().to_owned();
                                        let port = url.port().unwrap_or(554);
                                        let error_slot = self.satip_error.clone();
                                        self.satip_task = Some(tokio::spawn(async move {
                                            let result = run_satip_stream(host, port, params, input).await;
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
            Message::StopPlayback => {
                if let Some(task) = self.satip_task.take() { task.abort(); }
                if let Some(player) = &mut self.player { let _ = player.stop(); }
                self.selected_channel = None;
                self.playback_active = false;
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
                if let Ok(mut slot) = self.satip_error.lock() {
                    if let Some(error) = slot.take() {
                        self.status = format!("SAT>IP playback stopped: {error}");
                        self.playback_active = false;
                    }
                }
                if let Some(player) = &self.player {
                    if let Some((title, artist)) = player.poll_metadata() {
                        if let Some(artist) = artist {
                            self.radio_now_playing.artist = Some(artist);
                        }
                        if let Some(title) = title {
                            if self.radio_now_playing.artist.is_none() {
                                if let Some((artist, track)) = title.split_once(" - ") {
                                    self.radio_now_playing.artist = Some(artist.trim().to_owned());
                                    self.radio_now_playing.title = Some(track.trim().to_owned());
                                } else {
                                    self.radio_now_playing.title = Some(title);
                                }
                            } else {
                                self.radio_now_playing.title = Some(title);
                            }
                        }
                    }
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
                let mut item = widget::row::with_capacity(2).spacing(10);
                if let Some(path) = &channel.logo {
                    let handle = cosmic::iced::widget::image::Handle::from_path(path.clone());
                    item = item.push(widget::image(handle).width(56).height(36));
                }
                item = item.push(widget::button::text(label).on_press(Message::SelectChannel(index)).width(Length::Fill));
                list = list.push(item);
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
            .push(widget::row::with_capacity(6)
                .push(widget::button::text("Discover FRITZ!Box").on_press(Message::DiscoverFritzBox))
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
    fn radio_page(&self) -> Element<'_, Message> {
        let mut presets = widget::column::with_capacity(self.radio_channels.len().max(1)).spacing(6);
        if self.radio_channels.is_empty() {
            presets = presets.push(widget::text::body("No radio stations yet. Discover your FRITZ!Box or import an M3U playlist."));
        } else {
            for (index, station) in self.radio_channels.iter().enumerate() {
                let label = format!("{:02}  {}", index + 1, station.name);
                let mut preset = widget::row::with_capacity(2).spacing(8);
                if let Some(path) = &station.logo {
                    let handle = cosmic::iced::widget::image::Handle::from_path(path.clone());
                    preset = preset.push(widget::image(handle).width(42).height(32));
                }
                preset = preset.push(widget::button::text(label).on_press(Message::SelectChannel(index)).width(Length::Fill));
                presets = presets.push(preset);
            }
        }

        let station = self.radio_now_playing.station.as_deref().unwrap_or("COSMIC RADIO");
        let title = self.radio_now_playing.title.as_deref().unwrap_or("Select a station");
        let artist = self.radio_now_playing.artist.as_deref().unwrap_or("Your radio, reimagined");
        let source = self.radio_now_playing.source_label.as_deref().unwrap_or("INTERNET RADIO");
        let station_artwork: Element<'_, Message> = self.radio_station_logo.as_ref()
            .map(|path| {
                let handle = cosmic::iced::widget::image::Handle::from_path(path.clone());
                widget::image(handle).width(160).height(100).into()
            })
            .unwrap_or_else(|| widget::text::title1("◉").into());
        let dial = widget::container(
            widget::column::with_capacity(8)
                .push(widget::text::caption("COSMIC RADIO  /  DIGITAL STATION DISPLAY"))
                .push(station_artwork)
                .push(widget::text::title1("◉  ON AIR"))
                .push(widget::text::title2(station))
                .push(widget::text::title3(title))
                .push(widget::text::body(artist))
                .push(widget::text::caption(source))
                 .push(widget::text::caption(self.radio_now_playing.service.as_ref().and_then(|s| s.genre.as_deref()).unwrap_or("STEREO  ·  NETWORK STREAM")))
                .push(widget::row::with_capacity(4)
                    .push(widget::button::text("Stop").on_press(Message::StopPlayback))
                    .push(widget::button::text(if self.muted { "Unmute" } else { "Mute" }).on_press(Message::ToggleMute))
                    .push(widget::button::text("Volume −").on_press(Message::VolumeDown))
                    .push(widget::button::text("Volume +").on_press(Message::VolumeUp))
                    .spacing(8))
                .spacing(14)
                .align_x(Alignment::Center)
        )
        .padding(28)
        .width(Length::Fill)
        .center_x(Length::Fill);

        let metadata: Element<'_, Message> = {
            let service = self.radio_now_playing.service.as_ref();
            let programme = self.radio_now_playing.programme.as_deref().unwrap_or("Programme guide information unavailable");
            let next = self.radio_now_playing.next_programme.as_deref().unwrap_or("No upcoming programme information");
            let description = self.radio_now_playing.programme_description.as_deref().unwrap_or("");
            let quality = service.map(|s| {
                let bitrate = s.bitrate_kbps.map(|v| format!("{v} kbps")).unwrap_or_else(|| "Bitrate unknown".into());
                let format = s.audio_format.as_deref().unwrap_or("Audio format unknown");
                let stereo = s.stereo.map(|v| if v { "Stereo" } else { "Mono" }).unwrap_or("Audio mode unknown");
                format!("{bitrate}  ·  {format}  ·  {stereo}")
            }).unwrap_or_else(|| "Stream information unavailable".into());
            let mut panel = widget::column::with_capacity(7)
                .push(widget::text::title3("NOW PLAYING"))
                .push(widget::text::body(programme))
                .push(widget::text::body(description))
                .push(widget::text::caption(format!("NEXT  ·  {next}")))
                .push(widget::text::caption(quality));
            if let Some(genre) = service.and_then(|s| s.genre.as_deref()) {
                panel = panel.push(widget::text::caption(format!("GENRE  ·  {genre}")));
            }
            if let Some(description) = service.and_then(|s| s.description.as_deref()) {
                panel = panel.push(widget::text::caption(description));
            }
            panel.into()
        };

        widget::column::with_capacity(5)
            .push(widget::text::title1("Radio"))
            .push(widget::row::with_capacity(2)
                .push(widget::button::text("Discover FRITZ!Box").on_press(Message::DiscoverFritzBox))
                .push(widget::button::text("Import M3U / M3U8…").on_press(Message::ImportPlaylist))
                .spacing(8))
            .push(widget::row::with_capacity(2)
                .push(widget::container(presets).width(260).height(Length::Fill))
                .push(widget::column::with_capacity(2)
                    .push(dial)
                    .push(metadata)
                    .spacing(16)
                    .width(Length::Fill))
                .spacing(24)
                .height(Length::Fill))
            .push(widget::text::body(&self.status))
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

async fn cached_logo(url: Option<&Url>) -> Option<String> {
    use std::hash::{Hash, Hasher};
    let url = url?;
    let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build().ok()?;
    let response = client.get(url.clone()).send().await.ok()?;
    if !response.status().is_success() { return None; }
    let content_type = response.headers().get(reqwest::header::CONTENT_TYPE)?.to_str().ok()?.to_ascii_lowercase();
    let extension = if content_type.contains("png") { "png" }
        else if content_type.contains("webp") { "webp" }
        else if content_type.contains("jpeg") || content_type.contains("jpg") { "jpg" }
        else { return None; };
    let bytes = response.bytes().await.ok()?;
    if bytes.is_empty() || bytes.len() > 2 * 1024 * 1024 { return None; }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.as_str().hash(&mut hasher);
    let directory = app_data_dir().ok()?.join("logos");
    std::fs::create_dir_all(&directory).ok()?;
    let path = directory.join(format!("{:016x}.{extension}", hasher.finish()));
    if !path.exists() { std::fs::write(&path, &bytes).ok()?; }
    Some(path.to_string_lossy().into_owned())
}

async fn channel_entries<'a>(channels: impl Iterator<Item = &'a fritz_tv_core::Channel>) -> Vec<(String, String, String, Option<String>)> {
    let channels: Vec<_> = channels.collect();
    let logos = futures_util::future::join_all(channels.iter().map(|channel| cached_logo(channel.logo.as_ref()))).await;
    channels.into_iter().zip(logos).map(|(channel, logo)| {
        let detail = channel.group.clone().unwrap_or_else(|| channel.url.host_str().unwrap_or("Stream").to_owned());
        (channel.name.clone(), detail, channel.url.to_string(), logo)
    }).collect()
}

async fn import_fritzbox() -> Result<(Vec<(String, String, String, Option<String>)>, Vec<(String, String, String, Option<String>)>, String), String> {
    let result = crate::fritzbox::discover_and_fetch().await?;
    let host = result.catalogue.base_url.as_ref().and_then(Url::host_str).unwrap_or("FRITZ!Box").to_owned();
    let source = format!("fritzbox:{host}");
    let data_dir = app_data_dir()?;
    std::fs::create_dir_all(&data_dir).map_err(|error| error.to_string())?;
    let mut store = Store::open(data_dir.join("tv.sqlite3")).map_err(|error| error.to_string())?;
    store.import_playlist(&source, &result.playlist).map_err(|error| error.to_string())?;
    let tv = channel_entries(result.playlist.tv()).await;
    let radio = channel_entries(result.playlist.radio()).await;
    Ok((tv, radio, format!("FRITZ!Box at {host}")))
}

async fn import_playlist() -> Result<(Vec<(String, String, String, Option<String>)>, Vec<(String, String, String, Option<String>)>, String), String> {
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
    store.import_playlist(&source, &playlist).map_err(|error| error.to_string())?;
    let tv = channel_entries(playlist.tv()).await;
    let radio = channel_entries(playlist.radio()).await;
    Ok((tv, radio, path.file_name().unwrap_or_default().to_string_lossy().into_owned()))
}

async fn load_saved_channels() -> Result<(Vec<(String, String, String, Option<String>)>, Vec<(String, String, String, Option<String>)>), String> {
    let database = app_data_dir()?.join("tv.sqlite3");
    if !database.exists() { return Ok((Vec::new(), Vec::new())); }
    let store = Store::open(database).map_err(|error| error.to_string())?;
    let channels = store.load_channels().map_err(|error| error.to_string())?;
    let tv = channel_entries(channels.iter().filter(|channel| channel.kind == fritz_tv_core::ChannelKind::Tv)).await;
    let radio = channel_entries(channels.iter().filter(|channel| channel.kind == fritz_tv_core::ChannelKind::Radio)).await;
    Ok((tv, radio))
}

fn app_data_dir() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("XDG_DATA_HOME") {
        return Ok(PathBuf::from(path).join("cosmic-fritz-tv"));
    }
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    Ok(PathBuf::from(home).join(".local/share/cosmic-fritz-tv"))
}


async fn run_satip_stream(
    host: String,
    port: u16,
    params: DvbCParams,
    input: fritz_tv_playback::TsInput,
) -> Result<(), String> {
    let mut addresses = tokio::net::lookup_host((host.as_str(), port))
        .await.map_err(|error| format!("Could not resolve SAT>IP server: {error}"))?;
    let server: SocketAddr = addresses.find(|address| address.is_ipv4())
        .ok_or_else(|| "SAT>IP server has no IPv4 address".to_owned())?;
    let pool = TunerPool::new(server, 4, 15000).map_err(|error| error.to_string())?;
    let mut lease = pool.tune(&params).await.map_err(|error| format!("SAT>IP tune failed: {error}"))?;
    let mut buffer = vec![0u8; 65536];
    let receive_result = loop {
        match lease.session().receive_rtp_timeout(&mut buffer).await {
            Ok((length, _source)) => {
                let Ok(packet) = RtpPacket::parse(&buffer[..length]) else { continue };
                let Ok(transport_stream) = packet.mpeg_ts() else { continue };
                if let Err(error) = input.push(transport_stream) {
                    break Err(error.to_string());
                }
            }
            Err(SatIpError::Timeout) => {
                if let Err(error) = lease.session_mut().keep_alive().await {
                    break Err(format!("SAT>IP keepalive failed: {error}"));
                }
            }
            Err(error) => break Err(format!("SAT>IP receive failed: {error}")),
        }
    };
    let teardown = lease.teardown().await;
    receive_result?;
    teardown.map_err(|error| format!("SAT>IP teardown failed: {error}"))
}
