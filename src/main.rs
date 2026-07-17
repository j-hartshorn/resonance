mod app;
mod audio;
mod cli;
mod dsp;
#[allow(dead_code)]
mod headless;
mod net;
mod tuning;
mod ui;

use audio::capture::Capture;
use audio::playback::{LivePlayback, Playback};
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
        Launch::MicOnly | Launch::Network { .. } => None,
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
    let (playback, network) = match launch {
        Launch::Network { port, peer } => {
            let live = match Playback::start_live() {
                Ok(live) => live,
                Err(err) => {
                    eprintln!("{}", err.message());
                    std::process::exit(1);
                }
            };
            let LivePlayback {
                playback,
                playout,
                reset,
                underruns,
            } = live;
            let output_rate = playback.handle.output_rate();
            let network = match net::thread::start(
                port,
                peer,
                capture.sample_rate,
                output_rate,
                playout,
                reset,
                underruns,
            ) {
                Ok(network) => network,
                Err(err) => {
                    eprintln!("{}", err.message());
                    std::process::exit(1);
                }
            };
            (Some(playback), Some(network))
        }
        _ => (playback, None),
    };
    let terminal = ratatui::init();
    let result = app::run(terminal, capture, playback, network).await;
    ratatui::restore();
    result
}
