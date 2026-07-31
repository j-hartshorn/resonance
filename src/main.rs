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
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Instant;

use audio::brir::Brirs;
use audio::capture::Capture;
use audio::playback::{LiveCore, LivePlayback, Playback, PlaybackError, live_core};
use cli::{DirectMode, Launch};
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
        Launch::DirectHeadless {
            source,
            sink,
            events,
            mode,
        } => {
            return match run_direct_headless(
                start,
                source,
                sink.as_deref(),
                events.as_deref(),
                mode,
            )
            .await
            {
                Ok(()) => Ok(()),
                Err(message) => {
                    eprintln!("{message}");
                    std::process::exit(1);
                }
            };
        }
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
        Launch::DirectHeadless { .. } => unreachable!("direct headless returned before capture"),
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

async fn run_direct_headless(
    start: Instant,
    source_path: &Path,
    sink_path: Option<&Path>,
    events_path: Option<&Path>,
    mode: &DirectMode,
) -> Result<(), String> {
    let source = Source::load(source_path).map_err(|error| error.message(source_path))?;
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
    let brirs = Brirs::prepare(48_000).map_err(|error| PlaybackError::Brir(error).message())?;
    let sink =
        Sink::new(renderer, start, Instant::now(), sink_path).map_err(|error| error.message())?;
    let events: Option<EventWriter<BufWriter<File>>> = match events_path {
        Some(path) => Some(EventWriter::new(
            start,
            BufWriter::new(File::create(path).map_err(|error| {
                format!(
                    "Could not create the event log '{}': {error}.",
                    path.to_string_lossy()
                )
            })?),
        )),
        None => None,
    };
    let local_addresses = match net::direct::discover_ipv4_addresses() {
        Ok(addresses) => addresses,
        Err(error) => {
            let _ = sink.close();
            return Err(format!(
                "Could not discover direct-link addresses: {error}."
            ));
        }
    };
    let input = net::direct::SessionInput {
        local_addresses,
        capture_rate: source.rate(),
        output_rate: 48_000,
        brirs,
        playout,
        reset,
        playout_overflows: Arc::new(AtomicU64::new(0)),
    };

    match mode {
        DirectMode::Mint(path) => {
            let (prepared, minted) = match net::direct::prepare_mint(input) {
                Ok(prepared) => prepared,
                Err(error) => {
                    let _ = sink.close();
                    return Err(format!("Could not prepare the direct link: {error}."));
                }
            };
            headless::direct::run_minter(
                start,
                prepared,
                minted,
                path.clone(),
                source,
                sink,
                events,
                underruns,
            )
            .await
            .map_err(|error| error.message())
        }
        DirectMode::Join(path) => {
            let handle = match net::direct::join_file(input, path) {
                Ok(handle) => handle,
                Err(error) => {
                    let _ = sink.close();
                    return Err(format!("Could not join the direct link: {error}."));
                }
            };
            headless::direct::run_joiner(start, handle, source, sink, events, underruns)
                .await
                .map_err(|error| error.message())
        }
    }
}
