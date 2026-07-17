mod app;
mod audio;
mod cli;
mod dsp;
mod net;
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
        Launch::Playback(paths) => match Playback::start(paths) {
            Ok(playback) => Some(playback),
            Err(err) => {
                eprintln!("{}", err.message());
                std::process::exit(1);
            }
        },
        Launch::Render {
            input_files,
            output,
        } => match audio::playback::render_to_file(input_files, output) {
            Ok(()) => return Ok(()),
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
    let result = app::run(terminal, capture, playback, None).await;
    ratatui::restore();
    result
}
