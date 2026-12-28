use cosmic::iced::{Alignment, Length};
use cosmic::prelude::*;
use cosmic::widget;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Tv,
    Radio,
    Guide,
    Recordings,
}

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
}

#[derive(Debug, Clone)]
pub enum Message {
    SelectPage(Page),
    SelectChannel(usize),
}

pub struct TvApp {
    core: cosmic::Core,
    page: Page,
    selected_channel: Option<usize>,
    tv_channels: Vec<ChannelEntry>,
    radio_channels: Vec<ChannelEntry>,
    status: String,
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
        let app = Self {
            core,
            page: Page::Tv,
            selected_channel: None,
            tv_channels: Vec::new(),
            radio_channels: Vec::new(),
            status: "Import an M3U playlist to get started.".into(),
        };
        let command = app.set_window_title("COSMIC FRITZ! TV");
        (app, command)
    }

    fn view(&self) -> Element<'_, Message> {
        let sidebar = widget::column::with_capacity(5)
            .push(widget::text::title3("COSMIC FRITZ! TV"))
            .push(nav_button("TV", Page::Tv, self.page))
            .push(nav_button("Radio", Page::Radio, self.page))
            .push(nav_button("Guide", Page::Guide, self.page))
            .push(nav_button("Recordings", Page::Recordings, self.page))
            .spacing(12)
            .width(220);

        let main = match self.page {
            Page::Tv => self.channel_page(&self.tv_channels),
            Page::Radio => self.channel_page(&self.radio_channels),
            Page::Guide => placeholder_page(
                "Programme guide",
                "Programme data will appear here when an EPG source is configured.",
            ),
            Page::Recordings => placeholder_page(
                "Recordings",
                "Scheduled and completed recordings will appear here.",
            ),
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

    fn update(&mut self, message: Message) -> Task<cosmic::Action<Message>> {
        match message {
            Message::SelectPage(page) => {
                self.page = page;
                self.selected_channel = None;
            }
            Message::SelectChannel(index) => {
                self.selected_channel = Some(index);
                let channels = match self.page {
                    Page::Tv => &self.tv_channels,
                    Page::Radio => &self.radio_channels,
                    _ => return Task::none(),
                };
                if let Some(channel) = channels.get(index) {
                    self.status = format!("Selected: {}", channel.name);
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
            list = list.push(widget::text::body(
                "No channels loaded. Playlist import is the next setup step.",
            ));
        } else {
            for (index, channel) in channels.iter().enumerate() {
                let label = format!("{}  ·  {}", channel.name, channel.detail);
                list = list.push(
                    widget::button::text(label)
                        .on_press(Message::SelectChannel(index))
                        .width(Length::Fill),
                );
            }
        }

        let preview = widget::container(
            widget::column()
                .push(widget::text::title2("TV preview"))
                .push(widget::text::body(
                    "Video output will be attached here by the GStreamer playback layer.",
                ))
                .align_x(Alignment::Center)
                .spacing(12),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .center_x(Length::Fill)
        .center_y(Length::Fill);

        widget::column::with_capacity(4)
            .push(widget::text::title1(self.page.title()))
            .push(widget::text::body(&self.status))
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

fn nav_button(label: &'static str, target: Page, active: Page) -> Element<'static, Message> {
    let button = widget::button::text(label).on_press(Message::SelectPage(target));
    if target == active {
        button.selected(true).into()
    } else {
        button.into()
    }
}

fn placeholder_page<'a>(title: &'a str, description: &'a str) -> Element<'a, Message> {
    widget::column()
        .push(widget::text::title1(title))
        .push(widget::text::body(description))
        .spacing(16)
        .into()
}
