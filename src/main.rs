mod app;
mod audio;
mod cli;
mod dsp;
mod headless;
mod net;
mod seat;
mod tuning;
mod ui;

use std::fs::File;
use std::io::BufWriter;
use std::time::Instant;

use audio::brir::Brirs;
use audio::capture::Capture;
use audio::playback::{LiveCore, LivePlayback, Playback, PlaybackError, live_core};
use cli::Launch;
use headless::events::EventWriter;
use headless::sink::Sink;
use headless::source::Source;
use tuning::{PLAYOUT_RING_MS, fft_length, samples_at_rate};

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let start = Instant::now();
    let launch = match cli::parse(std::env::args_os().skip(1)) {
        Ok(launch) => launch,
        Err(err) => {
            eprintln!("{}", err.report());
            std::process::exit(err.code());
        }
    };
    let playback = match &launch {
        Launch::MicOnly | Launch::Network { .. } => None,
        Launch::Headless {
            port,
            peer,
            source,
            sink,
            events,
            seat,
        } => {
            let audio_source = match Source::load(source) {
                Ok(source) => source,
                Err(err) => {
                    eprintln!("{}", err.message(source));
                    std::process::exit(1);
                }
            };
            let tap_capacity = tuning::MIN_RING_CAPACITY.max(fft_length(48_000));
            let LiveCore {
                renderer,
                playout,
                reset,
                underruns,
                ..
            } = live_core(
                48_000,
                2,
                samples_at_rate(PLAYOUT_RING_MS, 48_000),
                tap_capacity,
                tap_capacity,
            );
            let brirs = match Brirs::prepare(48_000) {
                Ok(brirs) => brirs,
                Err(err) => {
                    eprintln!("{}", PlaybackError::Brir(err).message());
                    std::process::exit(1);
                }
            };
            let handle = match net::thread::start(
                *port,
                *peer,
                audio_source.rate(),
                48_000,
                *seat,
                brirs,
                playout,
                reset,
                underruns,
            ) {
                Ok(handle) => handle,
                Err(err) => {
                    eprintln!("{}", err.message());
                    std::process::exit(1);
                }
            };
            let sink_driver = match Sink::new(renderer, start, Instant::now(), sink.as_deref()) {
                Ok(sink) => sink,
                Err(err) => {
                    eprintln!("{}", err.message());
                    std::process::exit(1);
                }
            };
            let events: Option<EventWriter<BufWriter<File>>> = match events {
                Some(path) => match File::create(path) {
                    Ok(file) => Some(EventWriter::new(start, BufWriter::new(file))),
                    Err(err) => {
                        eprintln!(
                            "Could not create the event log '{}': {err}.",
                            path.to_string_lossy()
                        );
                        std::process::exit(1);
                    }
                },
                None => None,
            };
            return match headless::run(start, handle, audio_source, sink_driver, events).await {
                Ok(()) => Ok(()),
                Err(err) => {
                    eprintln!("{}", err.message());
                    std::process::exit(1);
                }
            };
        }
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
        Launch::Network { port, peer, seat } => {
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
            let brirs = match Brirs::prepare(output_rate) {
                Ok(brirs) => brirs,
                Err(err) => {
                    eprintln!("{}", PlaybackError::Brir(err).message());
                    std::process::exit(1);
                }
            };
            let network = match net::thread::start(
                port,
                peer,
                capture.sample_rate,
                output_rate,
                seat,
                brirs,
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
    if let Err(err) = result {
        eprintln!("{err}");
        std::process::exit(1);
    }
    Ok(())
}
