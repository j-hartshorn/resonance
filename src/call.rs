use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use crate::audio::brir::Brirs;
use crate::audio::capture::{Capture, CaptureError};
use crate::audio::playback::{
    LivePlayback, Playback, PlaybackError, PlayoutProducer, ResetControl,
};
use crate::net::direct::{DirectError, DirectSession, SessionInput, discover_ipv4_addresses};

pub(crate) struct Call {
    capture: Capture,
    playback: Playback,
    direct: DirectSession,
}

impl Call {
    pub(crate) fn into_parts(self) -> (Capture, Playback, DirectSession) {
        (self.capture, self.playback, self.direct)
    }
}

#[derive(Debug)]
pub(crate) enum CallError {
    Capture(CaptureError),
    Playback(PlaybackError),
    AddressDiscovery(DirectError),
    DirectSession(DirectError),
}

impl CallError {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Capture(error) => error.message(),
            Self::Playback(error) => error.message(),
            Self::AddressDiscovery(error) => {
                format!("Could not discover direct-link addresses: {error}.")
            }
            Self::DirectSession(error) => format!("Could not start the direct session: {error}."),
        }
    }
}

type LiveMedia = (PlayoutProducer, ResetControl, Arc<AtomicU64>);

struct LiveStart<P, M> {
    playback: P,
    output_rate: u32,
    media: M,
}

fn compose<C, P, M, B, A, S, E>(
    start_capture: impl FnOnce() -> Result<(C, u32), E>,
    start_playback: impl FnOnce() -> Result<LiveStart<P, M>, E>,
    prepare_brirs: impl FnOnce(u32) -> Result<B, E>,
    discover_addresses: impl FnOnce() -> Result<A, E>,
    start_session: impl FnOnce((u32, u32, B, A, M)) -> Result<S, E>,
) -> Result<(C, P, S), E> {
    let (capture, capture_rate) = start_capture()?;
    let LiveStart {
        playback,
        output_rate,
        media,
    } = start_playback()?;
    let brirs = prepare_brirs(output_rate)?;
    let addresses = discover_addresses()?;
    let session = start_session((capture_rate, output_rate, brirs, addresses, media))?;
    Ok((capture, playback, session))
}

pub(crate) fn start() -> Result<Call, CallError> {
    let (capture, playback, direct) = compose(
        || {
            Capture::start()
                .map(|capture| {
                    let sample_rate = capture.sample_rate;
                    (capture, sample_rate)
                })
                .map_err(CallError::Capture)
        },
        || {
            Playback::start_live()
                .map(|live| {
                    let LivePlayback {
                        playback,
                        playout,
                        reset,
                        underruns,
                    } = live;
                    LiveStart {
                        output_rate: playback.handle.output_rate(),
                        playback,
                        media: (playout, reset, underruns),
                    }
                })
                .map_err(CallError::Playback)
        },
        |output_rate| {
            Brirs::prepare(output_rate)
                .map_err(|error| CallError::Playback(PlaybackError::Brir(error)))
        },
        || discover_ipv4_addresses().map_err(CallError::AddressDiscovery),
        |(capture_rate, output_rate, brirs, local_addresses, media): (
            u32,
            u32,
            Brirs,
            Vec<std::net::Ipv4Addr>,
            LiveMedia,
        )| {
            let (playout, reset, underruns) = media;
            DirectSession::new(
                SessionInput {
                    local_addresses,
                    capture_rate,
                    output_rate,
                    brirs,
                    playout,
                    reset,
                    playout_overflows: Arc::new(AtomicU64::new(0)),
                    stun_servers: Vec::new(),
                },
                underruns,
            )
            .map_err(CallError::DirectSession)
        },
    )?;
    Ok(Call {
        capture,
        playback,
        direct,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::{LiveStart, compose};

    #[test]
    fn successful_call_starts_hardware_and_worker_before_terminal_and_app() {
        let trace = Rc::new(RefCell::new(Vec::new()));
        let started = compose(
            traced(&trace, "capture", Ok::<_, &str>(("capture", 44_100))),
            traced(
                &trace,
                "live output",
                Ok(LiveStart {
                    playback: "playback",
                    output_rate: 48_000,
                    media: "media",
                }),
            ),
            traced_with(&trace, "BRIR", |rate| {
                assert_eq!(rate, 48_000);
                Ok("brirs")
            }),
            traced(&trace, "addresses", Ok("addresses")),
            traced_with(&trace, "session worker", |input| {
                assert_eq!(input, (44_100, 48_000, "brirs", "addresses", "media"));
                Ok("session")
            }),
        )
        .unwrap();

        trace.borrow_mut().push("terminal");
        trace.borrow_mut().push("app");

        assert_eq!(started, ("capture", "playback", "session"));
        assert_eq!(
            *trace.borrow(),
            [
                "capture",
                "live output",
                "BRIR",
                "addresses",
                "session worker",
                "terminal",
                "app",
            ]
        );
    }

    #[test]
    fn output_failure_follows_capture_and_prevents_all_later_startup() {
        let trace = Rc::new(RefCell::new(Vec::new()));
        let result = compose(
            traced(&trace, "capture", Ok(("capture", 44_100))),
            traced(
                &trace,
                "live output",
                Err::<LiveStart<&str, &str>, _>("output failed"),
            ),
            traced_with(&trace, "BRIR", |_| Ok("brirs")),
            traced(&trace, "addresses", Ok("addresses")),
            traced_with(&trace, "session worker", |_| Ok("session")),
        );
        if result.is_ok() {
            trace.borrow_mut().push("terminal");
            trace.borrow_mut().push("app");
        }

        assert_eq!(result, Err("output failed"));
        assert_eq!(*trace.borrow(), ["capture", "live output"]);
    }

    fn traced<T, E>(
        trace: &Rc<RefCell<Vec<&'static str>>>,
        marker: &'static str,
        result: Result<T, E>,
    ) -> impl FnOnce() -> Result<T, E> {
        let trace = Rc::clone(trace);
        move || {
            trace.borrow_mut().push(marker);
            result
        }
    }

    fn traced_with<I, T, E>(
        trace: &Rc<RefCell<Vec<&'static str>>>,
        marker: &'static str,
        callback: impl FnOnce(I) -> Result<T, E>,
    ) -> impl FnOnce(I) -> Result<T, E> {
        let trace = Rc::clone(trace);
        move |input| {
            trace.borrow_mut().push(marker);
            callback(input)
        }
    }
}
