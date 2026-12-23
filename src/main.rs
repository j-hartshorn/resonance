mod app;
mod audio;
mod call;
mod cli;
#[allow(dead_code)]
mod clipboard;
mod dsp;
mod headless;
mod net;
mod seat;
mod tuning;
mod ui;

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Instant, SystemTime};

use audio::brir::Brirs;
use audio::playback::{LiveCore, PlaybackError, live_core};
use cli::{DirectMode, Launch};
use headless::direct::HeadlessDirectError;
use headless::events::{
    EventWriter, GIT_COMMIT, SessionMode, create_default_log, create_log, open_best_effort,
};
use headless::sink::Sink;
use headless::source::Source;
use net::direct::{Diagnosed, Stamped};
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
    match &launch {
        Launch::Call => {}
        Launch::DirectHeadless {
            source,
            sink,
            events,
            mode,
            reply,
            stun,
        } => {
            return match run_direct_headless(
                start,
                source,
                sink.as_deref(),
                events.as_deref(),
                mode,
                reply.as_deref(),
                stun.as_deref(),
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
    }
    let session_log = open_tui_log(start);
    let call = match call::start() {
        Ok(call) => call,
        Err(error) => {
            eprintln!("{}", error.message());
            std::process::exit(1);
        }
    };
    let (capture, playback, direct) = call.into_parts();
    let terminal = ratatui::init();
    let result = app::run(terminal, capture, playback, direct, start, session_log).await;
    ratatui::restore();
    if let Err(err) = result {
        eprintln!("{err}");
        std::process::exit(1);
    }
    Ok(())
}

fn open_tui_log(start: Instant) -> io::Result<EventWriter<Box<dyn io::Write>>> {
    let out: Box<dyn io::Write> = Box::new(create_default_log(Path::new("."))?);
    let mut events = EventWriter::new(start, out);
    events.session_start(
        Instant::now(),
        SystemTime::now(),
        SessionMode::Tui,
        GIT_COMMIT,
    )?;
    events.flush()?;
    Ok(events)
}

fn open_headless_log(events_path: Option<&Path>) -> Result<Box<dyn io::Write>, String> {
    match events_path {
        Some(path) => match create_log(path) {
            Ok(out) => Ok(Box::new(out)),
            Err(error) => Err(format!(
                "Could not create the event log '{}': {error}.",
                path.to_string_lossy()
            )),
        },
        None => Ok(Box::new(open_best_effort(
            Path::new("."),
            |error: &io::Error| eprintln!("Session log disabled: {error}."),
        ))),
    }
}

async fn run_direct_headless(
    start: Instant,
    source_path: &Path,
    sink_path: Option<&Path>,
    events_path: Option<&Path>,
    mode: &DirectMode,
    reply_path: Option<&Path>,
    stun_server: Option<&str>,
) -> Result<(), String> {
    let mut events = EventWriter::new(start, open_headless_log(events_path)?);
    events
        .session_start(
            Instant::now(),
            SystemTime::now(),
            SessionMode::Headless,
            GIT_COMMIT,
        )
        .and_then(|()| events.flush())
        .map_err(|error| HeadlessDirectError::Events(error).message())?;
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
        local_addresses: local_addresses.into(),
        capture_rate: source.rate(),
        output_rate: 48_000,
        brirs,
        playout,
        reset,
        playout_overflows: Arc::new(AtomicU64::new(0)),
        stun_servers: stun_servers(reply_path, stun_server),
    };

    match mode {
        DirectMode::Mint(path) => {
            let (prepared, minted) = match net::direct::prepare_mint(input) {
                Ok(prepared) => prepared,
                Err(Diagnosed { value, diagnostics }) => {
                    let _ = sink.close();
                    write_setup_diagnostics(&mut events, &diagnostics);
                    return Err(format!("Could not prepare the direct link: {value}."));
                }
            };
            headless::direct::run_minter(
                start,
                prepared,
                minted,
                path.clone(),
                reply_path.map(Path::to_path_buf),
                source,
                sink,
                Some(events),
                underruns,
            )
            .await
            .map_err(|error| error.message())
        }
        DirectMode::Join(path) => {
            let joined = match reply_path {
                Some(_) => net::direct::join_file_or_reply(input, path),
                None => net::direct::join_file(input, path).map(|handle| (handle, None)),
            };
            let (handle, code) = match joined {
                Ok(joined) => joined,
                Err(Diagnosed { value, diagnostics }) => {
                    let _ = sink.close();
                    write_setup_diagnostics(&mut events, &diagnostics);
                    return Err(format!("Could not join the direct link: {value}."));
                }
            };
            headless::direct::run_joiner(
                start,
                handle,
                code.zip(reply_path.map(Path::to_path_buf)),
                source,
                sink,
                Some(events),
                underruns,
            )
            .await
            .map_err(|error| error.message())
        }
    }
}

fn stun_servers(reply_path: Option<&Path>, server: Option<&str>) -> Vec<String> {
    match (reply_path, server) {
        (None, _) => Vec::new(),
        (Some(_), Some(server)) => vec![server.to_owned()],
        (Some(_), None) => net::direct::DEFAULT_STUN_SERVERS
            .map(str::to_owned)
            .to_vec(),
    }
}

fn write_setup_diagnostics<W: io::Write>(events: &mut EventWriter<W>, diagnostics: &[Stamped]) {
    let _ = events
        .diagnostics(diagnostics)
        .and_then(|()| events.flush());
}
