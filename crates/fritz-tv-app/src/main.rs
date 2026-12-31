mod app;
mod fritzbox;
mod recording;
mod recording_scheduler;

fn main() -> cosmic::iced::Result {
    let settings = cosmic::app::Settings::default().size_limits(
        cosmic::iced::Limits::NONE
            .min_width(900.0)
            .min_height(600.0),
    );
    cosmic::app::run::<app::TvApp>(settings, ())
}
