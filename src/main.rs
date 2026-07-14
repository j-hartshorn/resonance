mod app;
mod audio;
mod cli;
mod dsp;
mod tuning;
mod ui;

use audio::capture::Capture;
use audio::playback::Playback;
use cli::Launch;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let launch = match cli::parse(std::env::args_os().skip(1)) {
        Ok(launch) => launch,
        Err(err) => {
            eprintln!("{}", err.report());
            std::process::exit(err.code());
        }
    };
    let playback = match &launch {
        Launch::MicOnly => None,
        Launch::Playback(path) => match Playback::start(std::slice::from_ref(path)) {
            Ok(playback) => Some(playback),
            Err(err) => {
                eprintln!("{}", err.message());
                std::process::exit(1);
            }
        },
    };
    let capture = match Capture::start() {
        Ok(capture) => capture,
        Err(err) => {
            eprintln!("{}", err.message());
            std::process::exit(1);
        }
    };
    let terminal = ratatui::init();
    let result = app::run(terminal, capture, playback).await;
    ratatui::restore();
    result
}
