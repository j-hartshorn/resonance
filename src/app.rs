use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind};
use futures::StreamExt;
use ratatui::DefaultTerminal;
use ratatui::layout::Rect;
use tokio::time::{MissedTickBehavior, interval};

use crate::audio::aec::Session;
use crate::audio::batch::{MetaConsumer, Pairing};
use crate::audio::capture::{Capture, RingConsumer};
use crate::audio::playback::{Playback, PlaybackHandle, PlaybackState, RenderMode};
use crate::dsp::amplitude::AmplitudeMeter;
use crate::dsp::spectrum::SpectrumAnalyser;
use crate::dsp::{VisualMode, Visualiser};
use crate::net::session::Connection;
use crate::net::thread::{NetworkHandle, PeerEvent, seat_conflict_message};
use crate::seat::relative_azimuth;
use crate::tuning::FPS;
use crate::ui;

const FRAME: Duration = Duration::from_nanos(1_000_000_000 / FPS as u64);
const DRAIN_BUF: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum View {
    #[default]
    Controls,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Outcome {
    Continue,
    Quit,
}

struct Output {
    visualiser: Box<dyn Visualiser>,
    sample_rate: u32,
    levels: Vec<f32>,
    state: PlaybackState,
    frozen: bool,
    latency: Option<Duration>,
}

struct Aec {
    session: Session,
    fed_by_playback: bool,
}

struct Net {
    handle: NetworkHandle,
    peer_label: String,
    announced: bool,
    connection: Connection,
    peer_muted: bool,
    own_seat: Option<u8>,
    peer_seat: Option<u8>,
    conflict: bool,
}

struct App {
    mode: VisualMode,
    visualiser: Box<dyn Visualiser>,
    sample_rate: u32,
    consumer: RingConsumer,
    meta: MetaConsumer,
    pairing: Pairing<f32>,
    reference_pairing: Pairing<[f32; 2]>,
    input_latency: Option<Duration>,
    levels: Vec<f32>,
    error: Arc<OnceLock<String>>,
    frozen: bool,
    view: View,
    render_mode: RenderMode,
    playback: Option<PlaybackHandle>,
    output: Option<Output>,
    aec: Option<Aec>,
    network: Option<Net>,
}

impl App {
    fn new(
        consumer: RingConsumer,
        meta: MetaConsumer,
        sample_rate: u32,
        error: Arc<OnceLock<String>>,
    ) -> Self {
        let mode = VisualMode::default();
        Self {
            visualiser: Self::adapter(mode, sample_rate),
            mode,
            sample_rate,
            consumer,
            meta,
            pairing: Pairing::default(),
            reference_pairing: Pairing::default(),
            input_latency: None,
            levels: Vec::new(),
            error,
            frozen: false,
            view: View::default(),
            render_mode: RenderMode::Spatial,
            playback: None,
            output: None,
            aec: None,
            network: None,
        }
    }

    fn attach_playback(&mut self, handle: PlaybackHandle) {
        let sample_rate = handle.output_rate();
        self.output = Some(Output {
            visualiser: Self::adapter(self.mode, sample_rate),
            sample_rate,
            levels: Vec::new(),
            state: handle.state(),
            frozen: false,
            latency: None,
        });
        self.playback = Some(handle);
    }

    fn attach_network(&mut self, handle: NetworkHandle) {
        let peer_label = handle.peer_addr().to_string();
        self.network = Some(Net {
            handle,
            peer_label,
            announced: false,
            connection: Connection::Waiting,
            peer_muted: false,
            own_seat: None,
            peer_seat: None,
            conflict: false,
        });
    }

    fn adapter(mode: VisualMode, sample_rate: u32) -> Box<dyn Visualiser> {
        match mode {
            VisualMode::Spectrum => Box::new(SpectrumAnalyser::new(sample_rate, 1)),
            VisualMode::Amplitude => Box::new(AmplitudeMeter::new()),
        }
    }

    fn mic_error(&self) -> bool {
        self.frozen
    }

    fn output_error(&self) -> bool {
        self.output.as_ref().is_some_and(|o| o.frozen)
    }

    fn playback_view(&self) -> Option<ui::PlaybackView<'_>> {
        match (self.playback.as_ref(), self.output.as_ref()) {
            (Some(handle), Some(output)) => Some(ui::PlaybackView {
                state: output.state,
                output_device: handle.output_device(),
                file_name: handle.file_name(),
                output_levels: &output.levels,
                voices: handle.voices(),
                mode: self.render_mode,
                seat_labels: handle.seat_labels(),
            }),
            _ => None,
        }
    }

    fn network_view(&self) -> Option<ui::NetworkView<'_>> {
        self.network.as_ref().map(|net| ui::NetworkView {
            peer: &net.peer_label,
            announced: net.announced,
            connection: net.connection,
            peer_muted: net.peer_muted,
            self_muted: net.handle.muted(),
            own_seat: net.own_seat,
            peer_seat: net.peer_seat,
            direction: heard_direction(net.own_seat, net.peer_seat),
            conflict: net.conflict,
        })
    }

    // The terminal seat-conflict verdict is a polled atomic, never carried by the event ring.
    fn seat_conflict(&self) -> Option<String> {
        self.network
            .as_ref()
            .and_then(|net| net.handle.seat_conflict())
            .map(seat_conflict_message)
    }

    fn error_observable(&self) -> bool {
        self.mic_error()
            || self.error.get().is_some()
            || self.output_error()
            || self
                .playback
                .as_ref()
                .is_some_and(|p| p.state() == PlaybackState::Error)
    }

    fn show_settings(&self) -> bool {
        self.view == View::Settings
    }

    fn latency_view(&self) -> ui::LatencyView {
        let output = self
            .output
            .as_ref()
            .filter(|o| !o.frozen)
            .and_then(|o| o.latency);
        ui::LatencyView {
            input: self.input_latency.map(round_ms),
            output: output.map(round_ms),
        }
    }

    fn on_key(&mut self, key: KeyEvent) -> Outcome {
        if key.kind != KeyEventKind::Press {
            return Outcome::Continue;
        }
        match key.code {
            KeyCode::Char(',') => {
                self.view = match self.view {
                    View::Controls => View::Settings,
                    View::Settings => View::Controls,
                };
                Outcome::Continue
            }
            KeyCode::Esc => {
                self.view = View::Controls;
                Outcome::Continue
            }
            KeyCode::Char('v') => {
                if self.view == View::Settings && !self.error_observable() {
                    self.mode = match self.mode {
                        VisualMode::Spectrum => VisualMode::Amplitude,
                        VisualMode::Amplitude => VisualMode::Spectrum,
                    };
                    self.visualiser = Self::adapter(self.mode, self.sample_rate);
                    self.levels = Vec::new();
                    if let Some(output) = &mut self.output {
                        output.visualiser = Self::adapter(self.mode, output.sample_rate);
                        output.levels = Vec::new();
                    }
                }
                Outcome::Continue
            }
            KeyCode::Char('e') => {
                if self.view == View::Settings && !self.error_observable() {
                    self.aec = match self.aec.take() {
                        Some(_) => None,
                        None => Some(self.aec_session()),
                    };
                }
                Outcome::Continue
            }
            KeyCode::Char('s') => {
                let voice_mix = self
                    .playback
                    .as_ref()
                    .is_some_and(|p| !p.voices().is_empty());
                if self.view == View::Settings
                    && !self.error_observable()
                    && (voice_mix || self.network.is_some())
                {
                    self.render_mode = match self.render_mode {
                        RenderMode::Spatial => RenderMode::Centred,
                        RenderMode::Centred => RenderMode::Dry,
                        RenderMode::Dry => RenderMode::Spatial,
                    };
                    if let Some(handle) = &self.playback {
                        handle.request_mode(self.render_mode);
                    }
                }
                Outcome::Continue
            }
            KeyCode::Char('p') => {
                if let Some(playback) = &self.playback {
                    playback.request_play();
                }
                Outcome::Continue
            }
            KeyCode::Char('m') => {
                if let Some(net) = &self.network {
                    net.handle.set_muted(!net.handle.muted());
                }
                Outcome::Continue
            }
            KeyCode::Char('q') => Outcome::Quit,
            _ => Outcome::Continue,
        }
    }

    fn aec_session(&self) -> Aec {
        match &self.playback {
            Some(handle) => Aec {
                session: Session::playback(
                    self.sample_rate,
                    handle.output_rate(),
                    handle.reference_channels() as u16,
                ),
                fed_by_playback: true,
            },
            None => Aec {
                session: Session::silence(self.sample_rate),
                fed_by_playback: false,
            },
        }
    }

    fn frame(&mut self, bucket_width: usize) {
        self.frozen = self.frozen || self.error.get().is_some();
        self.latch_output();
        self.drain_network();
        self.drain_reference();
        if self.frozen {
            self.input_latency = None;
        } else {
            self.drain_mic();
            self.levels = self.visualiser.tick(bucket_width).to_vec();
        }
        self.drain_output_visual(bucket_width);
    }

    fn drain_network(&mut self) {
        let Some(net) = &mut self.network else {
            return;
        };
        for event in net.handle.drain_events() {
            if event == PeerEvent::Connected {
                net.announced = true;
            }
        }
        net.connection = net.handle.connection();
        net.peer_muted = net.handle.peer_muted();
        net.own_seat = net.handle.own_seat();
        net.peer_seat = net.handle.peer_seat();
        net.conflict = net.handle.peer_conflict();
        net.announced |= net.connection != Connection::Waiting;
    }

    fn latch_output(&mut self) {
        let (Some(output), Some(playback)) = (&mut self.output, &mut self.playback) else {
            return;
        };
        output.state = playback.state();
        let newly_frozen = !output.frozen && output.state == PlaybackState::Error;
        output.frozen = output.frozen || newly_frozen;
        output.latency = playback.output_latency();
        if newly_frozen
            && let Some(aec) = &mut self.aec
            && aec.fed_by_playback
        {
            *aec = Aec {
                session: Session::silence(self.sample_rate),
                fed_by_playback: false,
            };
        }
    }

    fn drain_reference(&mut self) {
        let Some(playback) = &mut self.playback else {
            return;
        };
        let frozen = self.frozen;
        let session = self
            .aec
            .as_mut()
            .filter(|aec| aec.fed_by_playback && !frozen)
            .map(|aec| &mut aec.session);
        match session {
            Some(session) => {
                // A fault must keep this frame's capture bypassed: a later clean
                // chunk in the same drain would un-latch it, so stop feeding and
                // drain the rest to discard.
                let mut faulted = false;
                self.reference_pairing.drain(
                    &mut playback.reference_meta,
                    &mut playback.reference,
                    |chunk, attribution| {
                        if !faulted {
                            faulted = session.push_reference(chunk, attribution);
                        }
                    },
                );
            }
            None => {
                self.reference_pairing.drain(
                    &mut playback.reference_meta,
                    &mut playback.reference,
                    |_, _| {},
                );
            }
        }
    }

    fn drain_mic(&mut self) {
        let visualiser = &mut self.visualiser;
        let network = &mut self.network;
        let outcome = match &mut self.aec {
            Some(aec) => {
                let session = &mut aec.session;
                let mut processed = Vec::new();
                let outcome =
                    self.pairing
                        .drain(&mut self.meta, &mut self.consumer, |chunk, attribution| {
                            session.push_capture(chunk, attribution, &mut processed);
                        });
                visualiser.push_samples(&processed);
                if let Some(net) = network.as_mut() {
                    net.handle.push_samples(&processed);
                }
                outcome
            }
            None => self
                .pairing
                .drain(&mut self.meta, &mut self.consumer, |chunk, _| {
                    visualiser.push_samples(chunk);
                    if let Some(net) = network.as_mut() {
                        net.handle.push_samples(chunk);
                    }
                }),
        };
        if outcome.discontinuity {
            self.input_latency = None;
        } else if let Some(entry) = outcome.oldest {
            self.input_latency = Some(entry.device_latency + entry.instant.elapsed());
        }
    }

    fn drain_output_visual(&mut self, bucket_width: usize) {
        let (Some(output), Some(playback)) = (&mut self.output, &mut self.playback) else {
            return;
        };
        if !output.frozen {
            let mut buf = [0.0f32; DRAIN_BUF];
            loop {
                let n = playback.drain_visual(&mut buf);
                if n == 0 {
                    break;
                }
                output.visualiser.push_samples(&buf[..n]);
            }
            output.levels = output.visualiser.tick(bucket_width).to_vec();
        }
    }
}

fn round_ms(latency: Duration) -> u64 {
    ((latency.as_micros() + 500) / 1000) as u64
}

// relative_azimuth asserts distinct seats < 6, so only resolved, differing seats reach it.
fn heard_direction(own: Option<u8>, peer: Option<u8>) -> Option<&'static str> {
    match (own, peer) {
        (Some(own), Some(peer)) if own != peer => Some(relative_azimuth(own, peer).label()),
        _ => None,
    }
}

pub async fn run(
    mut terminal: DefaultTerminal,
    capture: Capture,
    playback: Option<Playback>,
    network: Option<NetworkHandle>,
) -> Result<()> {
    let Capture {
        stream: _stream,
        consumer,
        meta,
        sample_rate,
        device_name,
        error,
    } = capture;
    let (_playback_stream, playback_handle) = match playback {
        Some(Playback { stream, handle }) => (Some(stream), Some(handle)),
        None => (None, None),
    };
    let mut app = App::new(consumer, meta, sample_rate, error);
    if let Some(handle) = playback_handle {
        app.attach_playback(handle);
    }
    if let Some(handle) = network {
        app.attach_network(handle);
    }
    let mut ticker = interval(FRAME);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut events = EventStream::new();

    // The inner block funnels every exit path, error or quit, past the network shutdown.
    let result = async {
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let size = terminal.size()?;
                    let area = Rect::new(0, 0, size.width, size.height);
                    let bucket_width = ui::visual_content(ui::panels(area).visual).width as usize;
                    app.frame(bucket_width);
                    if let Some(message) = app.seat_conflict() {
                        return Err(anyhow::anyhow!(message));
                    }
                    let mic_error = app.mic_error();
                    let show_settings = app.show_settings();
                    let latency = app.latency_view();
                    let aec = app.aec.is_some();
                    let playback = app.playback_view();
                    let network = app.network_view();
                    terminal.draw(|frame| {
                        ui::render(
                            frame,
                            &app.levels,
                            app.mode,
                            &device_name,
                            mic_error,
                            show_settings,
                            playback,
                            network,
                            latency,
                            aec,
                        )
                    })?;
                }
                Some(event) = events.next() => {
                    if let Event::Key(key) = event?
                        && app.on_key(key) == Outcome::Quit
                    {
                        return Ok(());
                    }
                }
            }
        }
    }
    .await;

    if let Some(net) = app.network.take() {
        net.handle.shutdown();
    }

    result
}

#[cfg(test)]
mod tests {
    use super::{App, Net, Outcome, View};
    use crate::audio::batch::{BatchMeta, Feed};
    use crate::audio::brir::Brirs;
    use crate::audio::playback::{
        PlaybackHandle, PlaybackState, RenderMode, Renderer, live_core, test_playback,
        test_playback_with_modes, test_playback_with_voices,
    };
    use crate::dsp::spectrum::{SpectrumAnalyser, effective_buckets};
    use crate::dsp::{VisualMode, Visualiser};
    use crate::net::protocol::encode_ping;
    use crate::net::session::Connection;
    use crate::net::thread::{PeerEvent, seat_conflict_message, start, test_handle};
    use crate::tuning::{DECAY_S, FPS, fft_length};
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use ringbuf::HeapRb;
    use ringbuf::traits::{Consumer, Observer, Producer, Split};
    use std::cell::RefCell;
    use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
    use std::rc::Rc;
    use std::sync::{Arc, OnceLock};
    use std::time::{Duration, Instant};

    const RATE: u32 = 48_000;
    const WINDOW: usize = fft_length(RATE);
    const WIDTH: usize = 24;
    const META_CAP: usize = 64;

    fn mic_rig_with(
        sample_cap: usize,
        meta_cap: usize,
        error: Arc<OnceLock<String>>,
    ) -> (Feed<f32>, App) {
        let (producer, consumer) = HeapRb::<f32>::new(sample_cap).split();
        let (meta_producer, meta) = HeapRb::<BatchMeta>::new(meta_cap).split();
        let app = App::new(consumer, meta, RATE, error);
        (Feed::new(producer, meta_producer), app)
    }

    fn mic_rig(sample_cap: usize) -> (Feed<f32>, App) {
        mic_rig_with(sample_cap, META_CAP, Arc::new(OnceLock::new()))
    }

    fn push_mic(feed: &mut Feed<f32>, samples: &[f32]) {
        push_mic_at(feed, samples, Instant::now(), Duration::ZERO);
    }

    fn push_mic_at(feed: &mut Feed<f32>, samples: &[f32], instant: Instant, latency: Duration) {
        feed.push(samples.iter().copied(), instant, latency);
    }

    fn transition(start: View, key: KeyEvent) -> (View, Outcome) {
        let (_mic, mut app) = mic_rig(WINDOW);
        app.view = start;
        let outcome = app.on_key(key);
        (app.view, outcome)
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn default_view_is_controls() {
        let (_mic, app) = mic_rig(WINDOW);
        assert_eq!(app.view, View::Controls);
    }

    #[test]
    fn default_mode_is_spectrum() {
        let (_mic, app) = mic_rig(WINDOW);
        assert_eq!(app.mode, VisualMode::Spectrum);
    }

    #[test]
    fn press_comma_toggles_between_views() {
        assert_eq!(
            transition(View::Controls, press(KeyCode::Char(','))),
            (View::Settings, Outcome::Continue)
        );
        assert_eq!(
            transition(View::Settings, press(KeyCode::Char(','))),
            (View::Controls, Outcome::Continue)
        );
    }

    #[test]
    fn press_esc_selects_controls_from_either_view() {
        assert_eq!(
            transition(View::Controls, press(KeyCode::Esc)),
            (View::Controls, Outcome::Continue)
        );
        assert_eq!(
            transition(View::Settings, press(KeyCode::Esc)),
            (View::Controls, Outcome::Continue)
        );
    }

    #[test]
    fn press_q_quits_without_changing_view() {
        assert_eq!(
            transition(View::Controls, press(KeyCode::Char('q'))),
            (View::Controls, Outcome::Quit)
        );
        assert_eq!(
            transition(View::Settings, press(KeyCode::Char('q'))),
            (View::Settings, Outcome::Quit)
        );
    }

    #[test]
    fn press_other_key_continues_unchanged() {
        assert_eq!(
            transition(View::Controls, press(KeyCode::Char('x'))),
            (View::Controls, Outcome::Continue)
        );
        assert_eq!(
            transition(View::Settings, press(KeyCode::Char('x'))),
            (View::Settings, Outcome::Continue)
        );
    }

    #[test]
    fn repeat_and_release_of_recognised_keys_are_inert() {
        for code in [KeyCode::Char(','), KeyCode::Esc, KeyCode::Char('q')] {
            for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
                for start in [View::Controls, View::Settings] {
                    let key = KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind);
                    assert_eq!(
                        transition(start, key),
                        (start, Outcome::Continue),
                        "{code:?} {kind:?} from {start:?} must be inert"
                    );
                }
            }
        }
    }

    fn bin_sine(k: usize, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| 0.7 * (std::f32::consts::TAU * k as f32 * i as f32 / WINDOW as f32).sin())
            .collect()
    }

    fn peak(levels: &[f32]) -> usize {
        levels
            .iter()
            .cloned()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap()
            .0
    }

    fn fresh_peak(k: usize) -> usize {
        let (mut mic, mut app) = mic_rig(WINDOW);
        push_mic(&mut mic, &bin_sine(k, WINDOW));
        app.frame(WIDTH);
        peak(&app.levels)
    }

    #[test]
    fn frame_drains_whole_backlog_then_holds_latest_window() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        push_mic(&mut mic, &bin_sine(21, 2 * WINDOW));
        push_mic(&mut mic, &bin_sine(50, WINDOW));
        assert_eq!(app.consumer.occupied_len(), 3 * WINDOW);

        app.frame(WIDTH);
        assert_eq!(
            app.consumer.occupied_len(),
            0,
            "one frame must consume the whole backlog"
        );
        let bucket = peak(&app.levels);
        assert_eq!(
            bucket,
            fresh_peak(50),
            "window must hold the latest samples"
        );
        assert_ne!(bucket, fresh_peak(21), "earlier backlog must not win");
        let attacked = app.levels[bucket];
        assert!(attacked > 0.0);

        push_mic(&mut mic, &vec![0.0; WINDOW]);
        app.frame(WIDTH);
        let decayed = app.levels[bucket];
        let alpha = 0.1f32.powf(1.0 / (FPS as f32 * DECAY_S));
        assert!(
            (decayed - alpha * attacked).abs() < 1e-4,
            "second frame should decay ({decayed}) not re-attack ({attacked})"
        );
    }

    #[test]
    fn zero_width_frame_still_drains_the_ring() {
        let (mut mic, mut app) = mic_rig(2 * WINDOW);
        push_mic(&mut mic, &bin_sine(21, WINDOW));

        app.frame(0);
        assert_eq!(app.consumer.occupied_len(), 0);
        assert!(app.levels.is_empty(), "analyser idles without a tick");
    }

    #[test]
    fn error_slot_freezes_levels_and_stops_draining() {
        let error = Arc::new(OnceLock::new());
        let (mut mic, mut app) = mic_rig_with(4 * WINDOW, META_CAP, error.clone());
        push_mic(&mut mic, &bin_sine(21, WINDOW));

        app.frame(WIDTH);
        assert!(!app.mic_error());
        let attacked = app.levels.clone();

        push_mic(&mut mic, &vec![0.0; WINDOW]);
        app.frame(WIDTH);
        let frozen = app.levels.clone();
        assert!(
            frozen.iter().any(|&l| l > 0.0),
            "levels must be non-zero before the freeze"
        );
        assert_ne!(
            frozen, attacked,
            "freeze must start mid-decay so a stray tick would move the levels"
        );

        error.set("stream died".to_string()).unwrap();

        for _ in 0..2 {
            push_mic(&mut mic, &bin_sine(50, WINDOW));
            let backlog = app.consumer.occupied_len();
            app.frame(WIDTH);
            assert!(app.mic_error());
            assert_eq!(
                app.levels, frozen,
                "levels must be bit-identical after the freeze"
            );
            assert_eq!(
                app.consumer.occupied_len(),
                backlog,
                "a frozen app must not drain the ring"
            );
        }
    }

    #[test]
    fn settings_v_toggles_mode_both_directions() {
        let (_mic, mut app) = mic_rig(WINDOW);
        app.view = View::Settings;

        assert_eq!(app.mode, VisualMode::Spectrum);
        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude);
        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Spectrum);
    }

    #[test]
    fn settings_v_swaps_adapter_behaviourally() {
        const WIDE: usize = 900;
        assert!(
            WIDE > effective_buckets(WIDE, RATE),
            "width must exceed the spectrum cap"
        );

        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        push_mic(&mut mic, &bin_sine(21, WINDOW));
        app.view = View::Settings;

        app.frame(WIDE);
        assert_eq!(app.levels.len(), effective_buckets(WIDE, RATE));
        assert!(
            app.levels.iter().cloned().fold(0.0f32, f32::max) > 0.0,
            "spectrum must attack the pushed signal"
        );

        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude);
        app.frame(WIDE);
        assert_eq!(
            app.levels.len(),
            WIDE,
            "amplitude returns exactly width levels"
        );
        assert!(app.levels.iter().all(|&l| l == 0.0));

        push_mic(&mut mic, &vec![0.2f32; WINDOW]);
        app.frame(WIDE);
        assert!(app.levels.iter().any(|&l| l > 0.0));

        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Spectrum);
        app.frame(WIDE);
        assert_eq!(app.levels.len(), effective_buckets(WIDE, RATE));
        assert!(
            app.levels.iter().all(|&l| l == 0.0),
            "a fresh cold spectrum adapter with no samples must be all zero"
        );

        app.on_key(press(KeyCode::Char('v')));
        app.frame(WIDE);
        assert_eq!(app.levels.len(), WIDE);
        assert!(
            app.levels.iter().all(|&l| l == 0.0),
            "a fresh amplitude adapter must have empty history"
        );
    }

    #[test]
    fn v_in_controls_is_inert() {
        let (_mic, mut app) = mic_rig(WINDOW);
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('v')));
        app.view = View::Controls;

        let outcome = app.on_key(press(KeyCode::Char('v')));
        assert_eq!(outcome, Outcome::Continue);
        assert_eq!(app.view, View::Controls);
        assert_eq!(
            app.mode,
            VisualMode::Amplitude,
            "v in Controls must not reset mode"
        );
    }

    #[test]
    fn v_repeat_and_release_are_inert_in_both_views() {
        for start in [View::Controls, View::Settings] {
            for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
                let (_mic, mut app) = mic_rig(WINDOW);
                app.view = View::Settings;
                app.on_key(press(KeyCode::Char('v')));
                app.view = start;
                let key = KeyEvent::new_with_kind(KeyCode::Char('v'), KeyModifiers::NONE, kind);
                let outcome = app.on_key(key);
                assert_eq!(outcome, Outcome::Continue);
                assert_eq!(
                    app.view, start,
                    "{kind:?} from {start:?} must not change view"
                );
                assert_eq!(
                    app.mode,
                    VisualMode::Amplitude,
                    "{kind:?} from {start:?} must not reset mode"
                );
            }
        }
    }

    #[test]
    fn v_after_latch_is_inert() {
        let error = Arc::new(OnceLock::new());
        let (mut mic, mut app) = mic_rig_with(4 * WINDOW, META_CAP, error.clone());
        push_mic(&mut mic, &bin_sine(21, WINDOW));
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('v')));
        app.view = View::Controls;

        app.frame(WIDTH);
        assert!(app.levels.iter().any(|&l| l > 0.0));

        error.set("stream died".to_string()).unwrap();
        app.frame(WIDTH);
        assert!(app.frozen);
        let frozen = app.levels.clone();

        app.on_key(press(KeyCode::Char(',')));
        assert_eq!(
            app.view,
            View::Settings,
            "the view still opens after the latch"
        );

        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(
            app.mode,
            VisualMode::Amplitude,
            "v must not reset mode once frozen"
        );
        app.frame(WIDTH);
        assert_eq!(
            app.levels, frozen,
            "frozen levels and adapter state must remain latched"
        );
    }

    #[test]
    fn frozen_amplitude_mode_neither_drains_nor_ticks() {
        let error = Arc::new(OnceLock::new());
        let (mut mic, mut app) = mic_rig_with(8 * WINDOW, META_CAP, error.clone());
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude);

        push_mic(&mut mic, &vec![0.05f32; WINDOW]);
        app.frame(WIDTH);
        assert!(
            app.levels.iter().any(|&l| l > 0.0),
            "amplitude levels must be non-zero before the freeze"
        );
        let frozen = app.levels.clone();

        error.set("stream died".to_string()).unwrap();
        push_mic(&mut mic, &vec![0.9f32; WINDOW]);
        let backlog = app.consumer.occupied_len();
        app.frame(WIDTH);
        assert!(app.frozen);
        assert_eq!(
            app.levels, frozen,
            "amplitude levels must be bit-identical after the freeze"
        );
        assert_eq!(
            app.consumer.occupied_len(),
            backlog,
            "a frozen amplitude app must not drain the ring"
        );
    }

    #[test]
    fn amplitude_mode_frame_drains_whole_backlog() {
        let (mut mic, mut app) = mic_rig(8 * WINDOW);
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude);

        push_mic(&mut mic, &vec![0.3f32; 3 * WINDOW]);
        app.frame(WIDTH);
        assert_eq!(
            app.consumer.occupied_len(),
            0,
            "an amplitude-mode frame must drain the whole backlog"
        );
    }

    fn playback_handle(samples: Vec<f32>) -> (PlaybackHandle, Renderer) {
        test_playback(samples, 1, 1, 48_000, 4096, 4096, "Speakers", "song.wav")
    }

    fn app_with_playback(samples: Vec<f32>) -> (App, Renderer) {
        let (_mic, mut app) = mic_rig(WINDOW);
        let (handle, renderer) = playback_handle(samples);
        app.attach_playback(handle);
        (app, renderer)
    }

    #[test]
    fn view_carries_the_handle_voices_in_order() {
        let (_mic, mut app) = mic_rig(WINDOW);
        let (handle, _renderer) = test_playback_with_voices(
            vec![0.1, 0.2],
            1,
            1,
            48_000,
            4096,
            4096,
            "Speakers",
            "alice.wav",
            vec!["alice".to_string(), "bob".to_string()],
            vec!["R30\u{b0}", "L30\u{b0}"],
        );
        app.attach_playback(handle);
        let view = app.playback_view().unwrap();
        assert_eq!(view.voices, ["alice", "bob"]);
        assert_eq!(view.seat_labels, ["R30\u{b0}", "L30\u{b0}"]);
    }

    fn state(app: &App) -> PlaybackState {
        app.playback.as_ref().unwrap().state()
    }

    #[test]
    fn p_from_controls_requests_playback() {
        let (mut app, mut renderer) = app_with_playback(vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6]);
        app.view = View::Controls;
        assert_eq!(state(&app), PlaybackState::Ready);

        assert_eq!(app.on_key(press(KeyCode::Char('p'))), Outcome::Continue);
        let mut out = [0.0f32; 3];
        renderer.render(&mut out);
        assert_eq!(state(&app), PlaybackState::Playing);
    }

    #[test]
    fn p_from_settings_requests_playback() {
        let (mut app, mut renderer) = app_with_playback(vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6]);
        app.view = View::Settings;

        app.on_key(press(KeyCode::Char('p')));
        let mut out = [0.0f32; 3];
        renderer.render(&mut out);
        assert_eq!(state(&app), PlaybackState::Playing);
    }

    #[test]
    fn p_without_a_file_is_inert() {
        let (_mic, mut app) = mic_rig(WINDOW);
        assert_eq!(app.on_key(press(KeyCode::Char('p'))), Outcome::Continue);
        assert!(app.playback.is_none());
    }

    #[test]
    fn p_while_already_playing_does_not_restart() {
        let samples = vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8];
        let (mut app, mut renderer) = app_with_playback(samples.clone());

        app.on_key(press(KeyCode::Char('p')));
        let mut first = [0.0f32; 3];
        renderer.render(&mut first);
        assert_eq!(state(&app), PlaybackState::Playing);

        app.on_key(press(KeyCode::Char('p')));
        let mut second = [0.0f32; 3];
        renderer.render(&mut second);
        assert_eq!(second.to_vec(), samples[3..6].to_vec());
        assert_eq!(state(&app), PlaybackState::Playing);
    }

    #[test]
    fn p_repeat_and_release_do_not_request_playback() {
        for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
            let (mut app, mut renderer) = app_with_playback(vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6]);
            let key = KeyEvent::new_with_kind(KeyCode::Char('p'), KeyModifiers::NONE, kind);
            assert_eq!(app.on_key(key), Outcome::Continue);
            let mut out = [0.0f32; 3];
            renderer.render(&mut out);
            assert_eq!(
                state(&app),
                PlaybackState::Ready,
                "{kind:?} must not request playback"
            );
        }
    }

    fn app_with_voices(voices: Vec<String>) -> (App, Renderer) {
        let (_mic, mut app) = mic_rig(WINDOW);
        let (handle, renderer) = test_playback_with_voices(
            vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6],
            1,
            1,
            48_000,
            4096,
            4096,
            "Speakers",
            "alice.wav",
            voices,
            Vec::new(),
        );
        app.attach_playback(handle);
        (app, renderer)
    }

    fn app_voices_with_error(error: Arc<OnceLock<String>>, voices: Vec<String>) -> App {
        let (_mic, mut app) = mic_rig_with(WINDOW, META_CAP, error);
        let (handle, _renderer) = test_playback_with_voices(
            vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6],
            1,
            1,
            48_000,
            4096,
            4096,
            "Speakers",
            "alice.wav",
            voices,
            Vec::new(),
        );
        app.attach_playback(handle);
        app
    }

    fn requested_mode(app: &App) -> RenderMode {
        app.playback.as_ref().unwrap().requested_mode()
    }

    #[test]
    fn settings_s_switches_the_rendered_audio() {
        let frames = 2_000;
        let (_mic, mut app) = mic_rig(WINDOW);
        let (handle, mut renderer) = test_playback_with_modes(
            vec![0.8; frames * 2],
            vec![0.2; frames * 2],
            vec![0.5; frames * 2],
            2,
            48_000,
            8192,
            8192,
            "Speakers",
            "alice.wav",
            vec!["alice".to_string(), "bob".to_string()],
            vec!["R30\u{b0}", "L30\u{b0}"],
        );
        app.attach_playback(handle);
        app.view = View::Settings;

        app.on_key(press(KeyCode::Char('p')));
        let mut out = [9.0f32; 2];
        renderer.render(&mut out);
        assert_eq!(out, [0.2, 0.2], "playback starts in spatial");

        app.on_key(press(KeyCode::Char('s')));
        let fade = 480;
        let mut rest = vec![9.0f32; (fade + 2) * 2];
        renderer.render(&mut rest);
        let first = rest[0];
        assert!(
            0.2 < first && first < 0.5,
            "the switch crossfades rather than jumping: {first}"
        );
        assert_eq!(
            rest[rest.len() - 2..],
            [0.5, 0.5],
            "pressing s in settings lands the audio on centred"
        );
    }

    #[test]
    fn settings_s_cycles_render_mode_and_wraps() {
        let (mut app, _renderer) = app_with_voices(vec!["alice".to_string(), "bob".to_string()]);
        app.view = View::Settings;
        assert_eq!(app.render_mode, RenderMode::Spatial);
        assert_eq!(requested_mode(&app), RenderMode::Spatial);

        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Centred);
        assert_eq!(requested_mode(&app), RenderMode::Centred);

        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Dry);
        assert_eq!(requested_mode(&app), RenderMode::Dry);

        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Spatial, "the cycle wraps");
        assert_eq!(requested_mode(&app), RenderMode::Spatial);
    }

    #[test]
    fn s_in_controls_is_inert() {
        let (mut app, _renderer) = app_with_voices(vec!["alice".to_string()]);
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Centred);
        app.view = View::Controls;
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(
            app.render_mode,
            RenderMode::Centred,
            "s in Controls must not cycle or reset the mode"
        );
        assert_eq!(requested_mode(&app), RenderMode::Centred);
    }

    #[test]
    fn s_inert_when_mic_error_observed_before_frame() {
        let error = Arc::new(OnceLock::new());
        let mut app = app_voices_with_error(error.clone(), vec!["alice".to_string()]);
        app.view = View::Settings;
        error.set("mic died".to_string()).unwrap();
        assert!(!app.mic_error(), "no frame has latched the error yet");
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Spatial);
        assert_eq!(requested_mode(&app), RenderMode::Spatial);
    }

    #[test]
    fn s_inert_after_a_latched_mic_error() {
        let error = Arc::new(OnceLock::new());
        let mut app = app_voices_with_error(error.clone(), vec!["alice".to_string()]);
        app.view = View::Settings;
        error.set("mic died".to_string()).unwrap();
        app.frame(WIDTH);
        assert!(app.mic_error());
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Spatial);
        assert_eq!(requested_mode(&app), RenderMode::Spatial);
    }

    #[test]
    fn s_inert_under_a_playback_error() {
        let (mut app, _renderer) = app_with_voices(vec!["alice".to_string()]);
        app.view = View::Settings;
        app.playback.as_ref().unwrap().fail();
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Spatial);
        assert_eq!(requested_mode(&app), RenderMode::Spatial);
    }

    #[test]
    fn s_on_mic_only_is_inert() {
        let (_mic, mut app) = mic_rig(WINDOW);
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Spatial);
        assert!(app.playback.is_none());
    }

    #[test]
    fn s_on_a_lone_stereo_handle_is_inert() {
        let (mut app, _renderer) = app_with_playback(vec![0.1, 0.2, 0.3, 0.4]);
        app.view = View::Settings;
        assert!(app.playback.as_ref().unwrap().voices().is_empty());
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Spatial);
        assert_eq!(requested_mode(&app), RenderMode::Spatial);
    }

    #[test]
    fn s_in_a_call_cycles_render_mode_and_requests_on_the_handle() {
        let (_mic, mut app) = mic_rig(WINDOW);
        let (handle, _rig) = test_handle(4);
        app.attach_network(handle);
        // A live core's handle, as a real call carries - not a file-playback rig.
        let core = live_core(48_000, 1, 1 << 14, 1 << 14, 1 << 14);
        app.attach_playback(core.handle);
        app.view = View::Settings;
        assert!(
            app.playback.as_ref().unwrap().voices().is_empty(),
            "a call carries a live handle with no voices"
        );

        assert_eq!(app.render_mode, RenderMode::Spatial);
        assert_eq!(requested_mode(&app), RenderMode::Spatial);

        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Centred);
        assert_eq!(requested_mode(&app), RenderMode::Centred);

        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Dry);
        assert_eq!(requested_mode(&app), RenderMode::Dry);

        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Spatial, "the cycle wraps");
        assert_eq!(requested_mode(&app), RenderMode::Spatial);
    }

    #[test]
    fn s_in_a_call_is_inert_in_controls() {
        let (_mic, mut app) = mic_rig(WINDOW);
        let (handle, _rig) = test_handle(4);
        app.attach_network(handle);
        let (playback, _renderer) = playback_handle(vec![0.1, 0.2, 0.3, 0.4]);
        app.attach_playback(playback);
        app.view = View::Controls;
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Spatial);
        assert_eq!(requested_mode(&app), RenderMode::Spatial);
    }

    #[test]
    fn s_in_a_call_is_inert_under_observable_error() {
        let error = Arc::new(OnceLock::new());
        let (_mic, mut app) = mic_rig_with(WINDOW, META_CAP, error.clone());
        let (handle, _rig) = test_handle(4);
        app.attach_network(handle);
        let (playback, _renderer) = playback_handle(vec![0.1, 0.2, 0.3, 0.4]);
        app.attach_playback(playback);
        app.view = View::Settings;
        error.set("mic died".to_string()).unwrap();
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Spatial);
        assert_eq!(requested_mode(&app), RenderMode::Spatial);
    }

    #[test]
    fn s_repeat_and_release_are_inert() {
        for start in [View::Controls, View::Settings] {
            for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
                let (mut app, _renderer) = app_with_voices(vec!["alice".to_string()]);
                app.view = View::Settings;
                app.on_key(press(KeyCode::Char('s')));
                assert_eq!(app.render_mode, RenderMode::Centred);
                app.view = start;
                let key = KeyEvent::new_with_kind(KeyCode::Char('s'), KeyModifiers::NONE, kind);
                app.on_key(key);
                assert_eq!(
                    app.render_mode,
                    RenderMode::Centred,
                    "{kind:?} from {start:?} must not cycle or reset the mode"
                );
                assert_eq!(requested_mode(&app), RenderMode::Centred);
            }
        }
    }

    #[test]
    fn accepted_mode_survives_play_and_end() {
        let (mut app, mut renderer) = app_with_voices(vec!["alice".to_string()]);
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Centred, "cycled while Ready");
        assert_eq!(requested_mode(&app), RenderMode::Centred);

        app.on_key(press(KeyCode::Char('p')));
        let mut out = [0.0f32; 6];
        renderer.render(&mut out);
        assert_eq!(state(&app), PlaybackState::Ended);

        assert_eq!(
            app.render_mode,
            RenderMode::Centred,
            "the accepted mode survives play then Ended"
        );
        assert_eq!(requested_mode(&app), RenderMode::Centred);
    }

    fn app_with_sources(
        output_rate: u32,
        output_samples: Vec<f32>,
        visual_capacity: usize,
    ) -> (App, Feed<f32>, Renderer, Arc<OnceLock<String>>) {
        let error = Arc::new(OnceLock::new());
        let (feed, mut app) = mic_rig_with(8 * WINDOW, META_CAP, error.clone());
        let (handle, renderer) = test_playback(
            output_samples,
            1,
            1,
            output_rate,
            visual_capacity,
            visual_capacity,
            "Speakers",
            "song.wav",
        );
        app.attach_playback(handle);
        (app, feed, renderer, error)
    }

    fn output_levels(app: &App) -> Vec<f32> {
        app.output.as_ref().unwrap().levels.clone()
    }

    fn view_state(app: &App) -> PlaybackState {
        app.playback_view().unwrap().state
    }

    fn drain_output(app: &mut App) -> usize {
        let mut total = 0;
        let mut buf = [0.0f32; 256];
        loop {
            let n = app.playback.as_mut().unwrap().drain_visual(&mut buf);
            if n == 0 {
                break;
            }
            total += n;
        }
        total
    }

    fn tone(k: usize) -> Vec<f32> {
        (0..WINDOW)
            .map(|i| 0.06 * (std::f32::consts::TAU * k as f32 * i as f32 / WINDOW as f32).sin())
            .collect()
    }

    #[test]
    fn frame_drains_both_input_and_output_rings() {
        let (mut app, mut mic, mut renderer, _error) =
            app_with_sources(RATE, bin_sine(21, 4 * WINDOW), 8 * WINDOW);
        push_mic(&mut mic, &bin_sine(21, 2 * WINDOW));
        app.on_key(press(KeyCode::Char('p')));
        let mut out = vec![0.0f32; 3 * WINDOW];
        renderer.render(&mut out);

        app.frame(WIDTH);
        assert_eq!(
            app.consumer.occupied_len(),
            0,
            "one frame must drain the whole input ring"
        );
        assert_eq!(
            drain_output(&mut app),
            0,
            "one frame must drain the whole output ring"
        );
    }

    #[test]
    fn output_spectrum_returns_to_zero_after_silence() {
        let (mut app, _mic, mut renderer, _error) =
            app_with_sources(RATE, bin_sine(21, WINDOW), 8 * WINDOW);
        app.on_key(press(KeyCode::Char('p')));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        assert!(
            output_levels(&app).iter().any(|&l| l > 0.0),
            "output spectrum must attack the pushed tone"
        );

        for _ in 0..(4 * FPS as usize) {
            let mut silence = vec![0.0f32; WINDOW];
            renderer.render(&mut silence);
            app.frame(WIDTH);
        }
        let peak = output_levels(&app).iter().cloned().fold(0.0f32, f32::max);
        assert!(
            peak < 1e-3,
            "ended-silence must decay the output spectrum back to zero, got {peak}"
        );
    }

    #[test]
    fn output_amplitude_returns_to_zero_after_silence() {
        let (mut app, _mic, mut renderer, _error) =
            app_with_sources(RATE, vec![0.3f32; WINDOW], 8 * WINDOW);
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude);
        app.on_key(press(KeyCode::Char('p')));

        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        assert!(
            output_levels(&app).iter().any(|&l| l > 0.0),
            "output amplitude must attack"
        );

        for _ in 0..(WIDTH + 2) {
            let mut silence = vec![0.0f32; WINDOW];
            renderer.render(&mut silence);
            app.frame(WIDTH);
        }
        assert!(
            output_levels(&app).iter().all(|&l| l == 0.0),
            "ended-silence must scroll the output amplitude history back to zero"
        );
    }

    #[test]
    fn output_adapter_analyses_at_output_rate_not_input_rate() {
        const OUTPUT_RATE: u32 = 44_100;
        assert_ne!(RATE, OUTPUT_RATE);
        let signal = tone(23);
        let (mut app, _mic, mut renderer, _error) =
            app_with_sources(OUTPUT_RATE, signal.clone(), 8 * WINDOW);
        app.on_key(press(KeyCode::Char('p')));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        let observed = peak(&output_levels(&app));

        let mut correct = SpectrumAnalyser::new(OUTPUT_RATE, effective_buckets(WIDTH, OUTPUT_RATE));
        Visualiser::push_samples(&mut correct, &signal);
        let correct_peak = peak(Visualiser::tick(&mut correct, WIDTH));

        let mut wrong = SpectrumAnalyser::new(RATE, effective_buckets(WIDTH, RATE));
        Visualiser::push_samples(&mut wrong, &signal);
        let wrong_peak = peak(Visualiser::tick(&mut wrong, WIDTH));

        assert_ne!(
            correct_peak, wrong_peak,
            "the tone must land in different buckets at the two rates"
        );
        assert_eq!(
            observed, correct_peak,
            "output adapter must analyse at the output rate"
        );
        assert_ne!(
            observed, wrong_peak,
            "output adapter must not analyse at the input rate"
        );
    }

    #[test]
    fn settings_v_swaps_both_adapters_cold() {
        let (mut app, mut mic, mut renderer, _error) =
            app_with_sources(RATE, vec![0.3f32; WINDOW], 8 * WINDOW);
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('p')));
        push_mic(&mut mic, &bin_sine(21, WINDOW));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        assert!(app.levels.iter().any(|&l| l > 0.0));
        assert!(output_levels(&app).iter().any(|&l| l > 0.0));

        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude);
        app.frame(WIDTH);
        assert_eq!(app.levels.len(), WIDTH);
        assert_eq!(output_levels(&app).len(), WIDTH);
        assert!(
            app.levels.iter().all(|&l| l == 0.0),
            "input adapter must be replaced cold"
        );
        assert!(
            output_levels(&app).iter().all(|&l| l == 0.0),
            "output adapter must be replaced cold"
        );
    }

    #[test]
    fn mic_failure_freezes_input_and_leaves_output_live() {
        let (mut app, mut mic, mut renderer, error) =
            app_with_sources(RATE, bin_sine(21, 8 * WINDOW), 16 * WINDOW);
        app.on_key(press(KeyCode::Char('p')));
        push_mic(&mut mic, &bin_sine(50, WINDOW));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        let input_attacked = app.levels.clone();
        assert!(input_attacked.iter().any(|&l| l > 0.0));
        assert!(output_levels(&app).iter().any(|&l| l > 0.0));

        error.set("mic died".to_string()).unwrap();
        push_mic(&mut mic, &bin_sine(21, WINDOW));
        let mic_backlog = app.consumer.occupied_len();
        let mut out2 = vec![0.0f32; WINDOW];
        renderer.render(&mut out2);

        app.frame(WIDTH);
        assert!(app.mic_error());
        assert!(!app.output_error());
        assert_eq!(app.levels, input_attacked, "input frozen bit-identical");
        assert_eq!(
            app.consumer.occupied_len(),
            mic_backlog,
            "frozen input must retain its backlog"
        );
        assert_eq!(drain_output(&mut app), 0, "live output must drain fully");
        assert!(
            output_levels(&app).iter().any(|&l| l > 0.0),
            "output must stay live"
        );
    }

    #[test]
    fn output_failure_freezes_output_and_leaves_mic_live() {
        let (mut app, mut mic, mut renderer, _error) =
            app_with_sources(RATE, bin_sine(21, 8 * WINDOW), 16 * WINDOW);
        app.on_key(press(KeyCode::Char('p')));
        push_mic(&mut mic, &bin_sine(50, WINDOW));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        let output_attacked = output_levels(&app);
        assert!(output_attacked.iter().any(|&l| l > 0.0));
        assert!(app.levels.iter().any(|&l| l > 0.0));

        app.playback.as_ref().unwrap().fail();
        let mut out2 = vec![0.0f32; WINDOW];
        renderer.render(&mut out2);
        push_mic(&mut mic, &bin_sine(21, WINDOW));

        app.frame(WIDTH);
        assert!(app.output_error());
        assert!(!app.mic_error());
        assert_eq!(
            output_levels(&app),
            output_attacked,
            "output frozen bit-identical"
        );
        assert_eq!(
            drain_output(&mut app),
            WINDOW,
            "frozen output must retain its backlog"
        );
        assert_eq!(
            app.consumer.occupied_len(),
            0,
            "live input must drain fully"
        );
        assert!(app.levels.iter().any(|&l| l > 0.0), "input must stay live");
    }

    #[test]
    fn both_sources_latch_independently() {
        let (mut app, mut mic, mut renderer, error) =
            app_with_sources(RATE, bin_sine(21, 8 * WINDOW), 16 * WINDOW);
        app.on_key(press(KeyCode::Char('p')));
        push_mic(&mut mic, &bin_sine(50, WINDOW));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        let input_attacked = app.levels.clone();
        let output_attacked = output_levels(&app);

        error.set("mic died".to_string()).unwrap();
        app.playback.as_ref().unwrap().fail();
        push_mic(&mut mic, &bin_sine(21, WINDOW));
        let mic_backlog = app.consumer.occupied_len();
        let mut out2 = vec![0.0f32; WINDOW];
        renderer.render(&mut out2);

        app.frame(WIDTH);
        assert!(app.mic_error() && app.output_error());
        assert_eq!(app.levels, input_attacked);
        assert_eq!(output_levels(&app), output_attacked);
        assert_eq!(app.consumer.occupied_len(), mic_backlog);
        assert_eq!(drain_output(&mut app), WINDOW);
    }

    #[test]
    fn v_inert_when_output_error_observed_before_frame() {
        let (mut app, _mic, _renderer, _error) =
            app_with_sources(RATE, vec![0.1f32; WINDOW], 8 * WINDOW);
        app.view = View::Settings;
        assert_eq!(app.mode, VisualMode::Spectrum);
        app.playback.as_ref().unwrap().fail();
        assert!(!app.output_error(), "no frame has latched the error yet");
        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(
            app.mode,
            VisualMode::Spectrum,
            "v must be inert under an observable but unlatched output error"
        );
    }

    #[test]
    fn v_inert_when_mic_error_observed_before_frame() {
        let error = Arc::new(OnceLock::new());
        let (_mic, mut app) = mic_rig_with(WINDOW, META_CAP, error.clone());
        app.view = View::Settings;
        error.set("mic died".to_string()).unwrap();
        assert!(!app.mic_error(), "no frame has latched the error yet");
        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(
            app.mode,
            VisualMode::Spectrum,
            "v must be inert under an observable but unlatched mic error"
        );
    }

    #[test]
    fn v_then_mic_failure_freezes_empty_new_mode_input() {
        let (mut app, mut mic, mut renderer, error) =
            app_with_sources(RATE, vec![0.3f32; 8 * WINDOW], 16 * WINDOW);
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('p')));
        push_mic(&mut mic, &bin_sine(21, WINDOW));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        assert_eq!(app.mode, VisualMode::Spectrum);
        let warm_input = app.levels.clone();
        assert!(warm_input.iter().any(|&l| l > 0.0), "spectrum input warmed");
        assert!(
            output_levels(&app).iter().any(|&l| l > 0.0),
            "spectrum output warmed"
        );

        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude, "v must swap successfully");

        error.set("mic died".to_string()).unwrap();
        let mut out2 = vec![0.0f32; WINDOW];
        renderer.render(&mut out2);
        app.frame(WIDTH);

        assert!(app.mic_error());
        assert!(!app.output_error());
        assert!(
            app.levels.is_empty(),
            "failed mic must freeze empty new-mode levels, not {} old spectrum bars",
            warm_input.len()
        );
        assert_eq!(
            output_levels(&app).len(),
            WIDTH,
            "healthy output is coherent amplitude"
        );
        assert!(
            output_levels(&app).iter().any(|&l| l > 0.0),
            "healthy output stays live"
        );
    }

    #[test]
    fn v_then_output_failure_freezes_empty_new_mode_output() {
        let (mut app, mut mic, mut renderer, _error) =
            app_with_sources(RATE, vec![0.3f32; 8 * WINDOW], 16 * WINDOW);
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('p')));
        push_mic(&mut mic, &bin_sine(21, WINDOW));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        assert_eq!(app.mode, VisualMode::Spectrum);
        let warm_output = output_levels(&app);
        assert!(app.levels.iter().any(|&l| l > 0.0), "spectrum input warmed");
        assert!(
            warm_output.iter().any(|&l| l > 0.0),
            "spectrum output warmed"
        );

        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude, "v must swap successfully");

        app.playback.as_ref().unwrap().fail();
        push_mic(&mut mic, &vec![0.2f32; WINDOW]);
        app.frame(WIDTH);

        assert!(app.output_error());
        assert!(!app.mic_error());
        assert!(
            output_levels(&app).is_empty(),
            "failed output must freeze empty new-mode levels, not {} old spectrum bars",
            warm_output.len()
        );
        assert_eq!(
            app.levels.len(),
            WIDTH,
            "healthy input is coherent amplitude"
        );
        assert!(
            app.levels.iter().any(|&l| l > 0.0),
            "healthy input stays live"
        );
    }

    #[test]
    fn output_failure_after_a_frame_defers_to_the_next_frame() {
        let (mut app, _mic, mut renderer, _error) =
            app_with_sources(RATE, bin_sine(21, 8 * WINDOW), 16 * WINDOW);
        app.on_key(press(KeyCode::Char('p')));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        assert_eq!(view_state(&app), PlaybackState::Playing);
        assert!(!app.output_error());
        let prior_levels = output_levels(&app);
        assert!(prior_levels.iter().any(|&l| l > 0.0));

        app.playback.as_ref().unwrap().fail();
        assert_eq!(state(&app), PlaybackState::Error, "live state has failed");
        assert_eq!(
            view_state(&app),
            PlaybackState::Playing,
            "the rendered state must hold the per-frame snapshot until the next frame"
        );
        assert!(
            !app.output_error(),
            "output must not freeze until the next frame observes the failure"
        );
        assert_eq!(
            output_levels(&app),
            prior_levels,
            "levels must not move between frames"
        );

        app.frame(WIDTH);
        assert_eq!(view_state(&app), PlaybackState::Error);
        assert!(app.output_error());
    }

    #[test]
    fn view_output_is_none_once_the_error_frame_latches() {
        let (mut app, _mic, _renderer, _error) =
            app_with_sources(RATE, vec![0.1f32; WINDOW], 8 * WINDOW);
        let handle = app.playback.as_ref().unwrap();
        handle.publish_output_latency(Duration::from_millis(12));
        app.frame(WIDTH);
        assert_eq!(app.latency_view().output, Some(12));

        app.playback.as_ref().unwrap().fail();
        app.frame(WIDTH);
        assert!(
            app.playback.as_ref().unwrap().output_latency().is_some(),
            "the handle still returns a value"
        );
        assert_eq!(app.latency_view().output, None);
    }

    #[test]
    fn publication_after_frame_does_not_alter_the_prepared_view() {
        let (mut app, _mic, _renderer, _error) =
            app_with_sources(RATE, vec![0.1f32; WINDOW], 8 * WINDOW);
        app.playback
            .as_ref()
            .unwrap()
            .publish_output_latency(Duration::from_millis(12));
        app.frame(WIDTH);
        assert_eq!(app.latency_view().output, Some(12));

        app.playback
            .as_ref()
            .unwrap()
            .publish_output_latency(Duration::from_millis(99));
        assert_eq!(
            app.latency_view().output,
            Some(12),
            "the view reads the per-frame snapshot, not the live atomic"
        );

        app.frame(WIDTH);
        assert_eq!(app.latency_view().output, Some(99));
    }

    #[test]
    fn view_output_is_none_without_playback() {
        let (_mic, app) = mic_rig(WINDOW);
        assert_eq!(app.latency_view().output, None);
        assert_eq!(app.latency_view().input, None);
    }

    #[test]
    fn latency_rounds_to_the_nearest_millisecond() {
        let (mut app, _mic, _renderer, _error) =
            app_with_sources(RATE, vec![0.1f32; WINDOW], 8 * WINDOW);
        app.playback
            .as_ref()
            .unwrap()
            .publish_output_latency(Duration::from_micros(12_400));
        app.frame(WIDTH);
        assert_eq!(app.latency_view().output, Some(12));

        app.playback
            .as_ref()
            .unwrap()
            .publish_output_latency(Duration::from_micros(12_500));
        app.frame(WIDTH);
        assert_eq!(app.latency_view().output, Some(13));
    }

    #[test]
    fn in_latency_brackets_the_oldest_paired_batch() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        let t = Instant::now() - Duration::from_millis(100);
        let d = Duration::from_millis(50);
        push_mic_at(&mut mic, &bin_sine(21, 480), t, d);

        let before = Instant::now();
        app.frame(WIDTH);
        let after = Instant::now();

        let latency = app.input_latency.unwrap();
        assert!(latency >= d + before.duration_since(t));
        assert!(latency <= d + after.duration_since(t));
    }

    #[test]
    fn in_latency_reports_the_oldest_batch_under_backlog() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        let t_old = Instant::now() - Duration::from_millis(200);
        let d_old = Duration::from_millis(50);
        push_mic_at(&mut mic, &bin_sine(21, 480), t_old, d_old);
        let t_new = Instant::now();
        push_mic_at(&mut mic, &bin_sine(21, 480), t_new, Duration::ZERO);

        let before = Instant::now();
        app.frame(WIDTH);
        let after = Instant::now();

        let latency = app.input_latency.unwrap();
        assert!(latency >= d_old + before.duration_since(t_old));
        assert!(latency <= d_old + after.duration_since(t_old));
        assert!(
            latency > after.duration_since(t_new),
            "a newest-batch figure would sit below the oldest batch's age"
        );
    }

    #[test]
    fn zero_drain_frames_hold_the_previous_in_latency() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        push_mic(&mut mic, &bin_sine(21, 480));
        app.frame(WIDTH);
        let held = app.input_latency;
        assert!(held.is_some());

        app.frame(WIDTH);
        assert_eq!(app.input_latency, held);
    }

    #[test]
    fn discontinuity_clears_in_latency_until_a_clean_frame() {
        let (mut mic, mut app) = mic_rig(512);
        push_mic(&mut mic, &vec![0.1f32; 600]);
        app.frame(WIDTH);
        assert!(
            app.input_latency.is_some(),
            "the partial batch itself still pairs cleanly"
        );

        push_mic(&mut mic, &vec![0.1f32; 100]);
        app.frame(WIDTH);
        assert_eq!(app.input_latency, None, "the loss lands on the next entry");

        push_mic(&mut mic, &vec![0.1f32; 100]);
        app.frame(WIDTH);
        assert!(app.input_latency.is_some(), "a clean frame recovers");
    }

    #[test]
    fn resync_after_lost_metadata_recovers_without_misattribution() {
        let (mut mic, mut app) = mic_rig_with(8 * WINDOW, 1, Arc::new(OnceLock::new()));
        let t_a = Instant::now() - Duration::from_millis(50);
        push_mic_at(&mut mic, &vec![0.1f32; 480], t_a, Duration::from_millis(10));
        push_mic(&mut mic, &vec![0.2f32; 480]);

        app.frame(WIDTH);
        assert!(app.input_latency.is_some(), "older pair drains normally");
        assert_eq!(
            app.consumer.occupied_len(),
            480,
            "orphans wait for the next entry"
        );

        push_mic(&mut mic, &vec![0.3f32; 480]);
        app.frame(WIDTH);
        assert_eq!(
            app.input_latency, None,
            "an orphan drain must not report a latency"
        );
        assert_eq!(
            app.consumer.occupied_len(),
            0,
            "orphans and the flagged batch both drain to the visualiser"
        );

        let t_d = Instant::now() - Duration::from_millis(30);
        let d_d = Duration::from_millis(5);
        push_mic_at(&mut mic, &vec![0.4f32; 480], t_d, d_d);
        let before = Instant::now();
        app.frame(WIDTH);
        let after = Instant::now();
        let latency = app.input_latency.expect("a fully paired frame recovers");
        assert!(latency >= d_d + before.duration_since(t_d));
        assert!(latency <= d_d + after.duration_since(t_d));
    }

    #[test]
    fn latched_mic_error_clears_in_latency() {
        let error = Arc::new(OnceLock::new());
        let (mut mic, mut app) = mic_rig_with(4 * WINDOW, META_CAP, error.clone());
        push_mic(&mut mic, &bin_sine(21, 480));
        app.frame(WIDTH);
        assert!(app.input_latency.is_some());

        error.set("stream died".to_string()).unwrap();
        app.frame(WIDTH);
        assert_eq!(app.input_latency, None);
    }

    #[test]
    fn samples_beyond_metadata_coverage_wait_for_their_entry() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        push_mic(&mut mic, &vec![0.1f32; 480]);
        app.frame(WIDTH);
        let held = app.input_latency;

        mic.samples.push_slice(&vec![0.2f32; 480]);
        app.frame(WIDTH);
        assert_eq!(
            app.consumer.occupied_len(),
            480,
            "samples beyond coverage must wait for their metadata"
        );
        assert_eq!(app.input_latency, held);

        let entry = BatchMeta {
            instant: Instant::now(),
            device_latency: Duration::ZERO,
            admitted: 480,
            start_total: mic.total,
            discontinuity: false,
        };
        mic.meta.try_push(entry).unwrap();
        mic.total += 480;
        app.frame(WIDTH);
        assert_eq!(app.consumer.occupied_len(), 0);
        assert!(app.input_latency.is_some());
    }

    struct TapVisualiser(Rc<RefCell<Vec<f32>>>);

    impl Visualiser for TapVisualiser {
        fn push_samples(&mut self, samples: &[f32]) {
            self.0.borrow_mut().extend_from_slice(samples);
        }

        fn tick(&mut self, _width: usize) -> &[f32] {
            &[]
        }
    }

    fn tap_visualiser(app: &mut App) -> Rc<RefCell<Vec<f32>>> {
        let sink = Rc::new(RefCell::new(Vec::new()));
        app.visualiser = Box::new(TapVisualiser(sink.clone()));
        sink
    }

    fn enable_aec(app: &mut App) {
        let view = app.view;
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('e')));
        app.view = view;
        assert!(app.aec.is_some(), "enabling must build a session");
    }

    fn ramp(len: usize) -> Vec<f32> {
        (0..len).map(|i| i as f32 / len as f32).collect()
    }

    #[test]
    fn a_playback_echo_cancels_through_the_app_pipeline() {
        const FRAME: usize = 480;
        const FRAMES_FED: usize = 600;
        const TAIL: usize = 20;
        const ECHO_DELAY: usize = FRAME;
        const ECHO_GAIN: f32 = 0.5;

        let mut lcg: u64 = 0x2545_F491_4F6C_DD1D;
        let noise: Vec<f32> = (0..FRAMES_FED * FRAME)
            .map(|_| {
                lcg = lcg
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                0.25 * (((lcg >> 33) as f32 / (1u64 << 30) as f32) - 1.0)
            })
            .collect();

        let (mut app, mut mic, mut renderer, _error) = app_with_sources(RATE, noise, 8 * WINDOW);
        enable_aec(&mut app);
        let tap = tap_visualiser(&mut app);
        app.on_key(press(KeyCode::Char('p')));

        let mut echo_energy = 0.0f64;
        let mut delay_line = vec![0.0f32; ECHO_DELAY];
        for i in 0..FRAMES_FED {
            let mut out = [0.0f32; FRAME];
            renderer.render(&mut out);
            delay_line.extend_from_slice(&out);
            let echo: Vec<f32> = delay_line.drain(..FRAME).map(|s| ECHO_GAIN * s).collect();
            push_mic(&mut mic, &echo);
            app.frame(WIDTH);
            if i >= FRAMES_FED - TAIL {
                echo_energy += echo
                    .iter()
                    .map(|&s| f64::from(s) * f64::from(s))
                    .sum::<f64>();
            }
        }

        let seen = tap.borrow();
        let out_tail = &seen[seen.len() - TAIL * FRAME..];
        let out_energy: f64 = out_tail.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        assert!(
            out_energy < 0.10 * echo_energy,
            "an echo of playback must cancel end to end: out {out_energy}, echo {echo_energy}"
        );
    }

    #[test]
    fn aec_defaults_off_and_e_toggles_it_in_settings() {
        let (_mic, mut app) = mic_rig(WINDOW);
        assert!(app.aec.is_none());
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('e')));
        assert!(app.aec.is_some());
        app.on_key(press(KeyCode::Char('e')));
        assert!(app.aec.is_none());
    }

    #[test]
    fn e_is_inert_in_controls_and_on_repeat_or_release() {
        let (_mic, mut app) = mic_rig(WINDOW);
        app.view = View::Controls;
        app.on_key(press(KeyCode::Char('e')));
        assert!(app.aec.is_none(), "e in Controls must be inert");

        app.view = View::Settings;
        for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
            let key = KeyEvent::new_with_kind(KeyCode::Char('e'), KeyModifiers::NONE, kind);
            app.on_key(key);
            assert!(app.aec.is_none(), "{kind:?} must be inert");
        }
    }

    #[test]
    fn e_is_inert_under_latched_and_observable_errors() {
        let error = Arc::new(OnceLock::new());
        let (_mic, mut app) = mic_rig_with(WINDOW, META_CAP, error.clone());
        app.view = View::Settings;
        error.set("mic died".to_string()).unwrap();
        app.on_key(press(KeyCode::Char('e')));
        assert!(
            app.aec.is_none(),
            "e must be inert under an observable but unlatched mic error"
        );
        app.frame(WIDTH);
        app.on_key(press(KeyCode::Char('e')));
        assert!(app.aec.is_none(), "e must be inert after the latch");

        let (mut app, _mic, _renderer, _error) =
            app_with_sources(RATE, vec![0.1f32; WINDOW], 8 * WINDOW);
        app.view = View::Settings;
        app.playback.as_ref().unwrap().fail();
        app.on_key(press(KeyCode::Char('e')));
        assert!(
            app.aec.is_none(),
            "e must be inert under an observable but unlatched output error"
        );
    }

    #[test]
    fn aec_holds_back_the_ten_ms_remainder() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        enable_aec(&mut app);
        let tap = tap_visualiser(&mut app);

        push_mic(&mut mic, &vec![0.1f32; 513]);
        app.frame(WIDTH);
        assert_eq!(
            tap.borrow().len(),
            480,
            "10 ms framing must hold 33 samples back"
        );
    }

    #[test]
    fn toggling_aec_off_restores_the_direct_path_byte_identically() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        enable_aec(&mut app);
        let tap = tap_visualiser(&mut app);
        push_mic(&mut mic, &vec![0.1f32; 513]);
        app.frame(WIDTH);

        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('e')));
        assert!(app.aec.is_none());

        let direct = ramp(100);
        push_mic(&mut mic, &direct);
        app.frame(WIDTH);
        let seen = tap.borrow();
        assert_eq!(&seen[seen.len() - 100..], direct.as_slice());
    }

    #[test]
    fn toggling_aec_off_and_on_discards_the_staged_remainder() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        enable_aec(&mut app);
        let tap = tap_visualiser(&mut app);
        push_mic(&mut mic, &vec![0.1f32; 513]);
        app.frame(WIDTH);
        assert_eq!(tap.borrow().len(), 480, "33 samples staged");

        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('e')));
        app.on_key(press(KeyCode::Char('e')));
        assert!(app.aec.is_some(), "back on with a cold session");

        push_mic(&mut mic, &vec![0.2f32; 447]);
        app.frame(WIDTH);
        assert_eq!(
            tap.borrow().len(),
            480,
            "a stale remainder would have completed a frame and emitted 480 more"
        );

        push_mic(&mut mic, &[0.2f32; 33]);
        app.frame(WIDTH);
        assert_eq!(tap.borrow().len(), 960, "447 + 33 completes the next frame");
    }

    #[test]
    fn output_failure_swaps_to_a_silence_session_and_discards_queued_reference() {
        let (mut app, mut mic, mut renderer, _error) =
            app_with_sources(RATE, vec![0.3f32; 4 * WINDOW], 8 * WINDOW);
        enable_aec(&mut app);
        assert!(app.aec.as_ref().unwrap().fed_by_playback);
        let tap = tap_visualiser(&mut app);

        app.on_key(press(KeyCode::Char('p')));
        let mut out = vec![0.0f32; 1024];
        renderer.render(&mut out);
        assert!(
            app.playback.as_ref().unwrap().reference.occupied_len() > 0,
            "non-zero reference is queued"
        );

        app.playback.as_ref().unwrap().fail();
        app.frame(WIDTH);

        let aec = app.aec.as_ref().unwrap();
        assert!(!aec.fed_by_playback, "the session must be silence-sourced");
        assert_eq!(
            aec.session.staged_reference_len(),
            0,
            "queued reference must never reach the rebuilt session"
        );
        assert_eq!(
            app.playback.as_ref().unwrap().reference.occupied_len(),
            0,
            "the reference ring must drain fully"
        );

        push_mic(&mut mic, &vec![0.1f32; 480]);
        app.frame(WIDTH);
        assert_eq!(tap.borrow().len(), 480, "the mic view stays live");
    }

    #[test]
    fn orphan_reference_bypasses_that_frames_capture_byte_identically() {
        let (mut app, mut mic, mut renderer, _error) =
            app_with_sources(RATE, vec![0.3f32; 4 * WINDOW], 16 * WINDOW);
        enable_aec(&mut app);
        let tap = tap_visualiser(&mut app);

        for _ in 0..65 {
            let mut out = [0.0f32; 16];
            renderer.render(&mut out);
        }
        app.frame(WIDTH);

        let mut out = [0.0f32; 16];
        renderer.render(&mut out);

        let capture = ramp(480);
        push_mic(&mut mic, &capture);
        app.frame(WIDTH);
        assert_eq!(
            tap.borrow().as_slice(),
            capture.as_slice(),
            "the lost-metadata frame must bypass byte-identically"
        );
        assert_eq!(app.aec.as_ref().unwrap().session.processed_frames(), 0);

        let mut out = [0.0f32; 16];
        renderer.render(&mut out);
        push_mic(&mut mic, &vec![0.1f32; 480]);
        app.frame(WIDTH);
        assert_eq!(
            app.aec.as_ref().unwrap().session.processed_frames(),
            1,
            "processing resumes on the next clean input"
        );
    }

    #[test]
    fn e_toggles_during_live_playback() {
        let (mut app, mut mic, mut renderer, _error) =
            app_with_sources(RATE, vec![0.3f32; 4 * WINDOW], 16 * WINDOW);
        let tap = tap_visualiser(&mut app);
        app.on_key(press(KeyCode::Char('p')));
        let mut out = [0.0f32; 512];
        renderer.render(&mut out);
        app.frame(WIDTH);
        assert_eq!(view_state(&app), PlaybackState::Playing);

        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('e')));
        assert!(app.aec.as_ref().unwrap().fed_by_playback);

        let mut out = [0.0f32; 512];
        renderer.render(&mut out);
        push_mic(&mut mic, &vec![0.1f32; 480]);
        app.frame(WIDTH);
        assert_eq!(
            app.aec.as_ref().unwrap().session.processed_frames(),
            1,
            "live reference must feed the session enabled mid-playback"
        );

        app.on_key(press(KeyCode::Char('e')));
        assert!(app.aec.is_none());
        let mut out = [0.0f32; 512];
        renderer.render(&mut out);
        let direct = ramp(100);
        push_mic(&mut mic, &direct);
        app.frame(WIDTH);
        let seen = tap.borrow();
        assert_eq!(
            &seen[seen.len() - 100..],
            direct.as_slice(),
            "off mid-playback restores the direct path"
        );
        assert_eq!(
            app.playback.as_ref().unwrap().reference.occupied_len(),
            0,
            "the reference ring still drains with aec off"
        );
    }

    #[test]
    fn both_errors_with_aec_on_swap_to_silence_and_stop_feeding() {
        let (mut app, mut mic, mut renderer, error) =
            app_with_sources(RATE, bin_sine(21, 4 * WINDOW), 16 * WINDOW);
        enable_aec(&mut app);
        assert!(app.aec.as_ref().unwrap().fed_by_playback);
        app.on_key(press(KeyCode::Char('p')));
        push_mic(&mut mic, &bin_sine(50, 480));
        let mut out = [0.0f32; 512];
        renderer.render(&mut out);
        app.frame(WIDTH);

        error.set("mic died".to_string()).unwrap();
        app.playback.as_ref().unwrap().fail();
        let mut out2 = [0.0f32; 512];
        renderer.render(&mut out2);
        push_mic(&mut mic, &bin_sine(21, 480));
        let mic_backlog = app.consumer.occupied_len();
        app.frame(WIDTH);

        assert!(app.mic_error() && app.output_error());
        let aec = app.aec.as_ref().unwrap();
        assert!(
            !aec.fed_by_playback,
            "the output failure must swap to a silence source"
        );
        assert_eq!(aec.session.staged_reference_len(), 0);
        assert_eq!(
            app.consumer.occupied_len(),
            mic_backlog,
            "the frozen mic keeps its backlog"
        );
        assert_eq!(
            app.playback.as_ref().unwrap().reference.occupied_len(),
            0,
            "the reference ring drains to discard"
        );
    }

    #[test]
    fn a_mid_drain_reference_fault_bypasses_that_frames_capture() {
        let (mut app, mut mic, mut renderer, _error) =
            app_with_sources(RATE, vec![0.3f32; 4 * WINDOW], 16 * WINDOW);
        enable_aec(&mut app);
        let tap = tap_visualiser(&mut app);

        // Five queued callbacks: the fourth chunk trips the backlog valve mid-drain,
        // the fifth is clean and must not un-latch the bypass within the same frame.
        for _ in 0..5 {
            let mut out = [0.0f32; 512];
            renderer.render(&mut out);
        }
        let capture = ramp(480);
        push_mic(&mut mic, &capture);
        app.frame(WIDTH);
        assert_eq!(
            tap.borrow().as_slice(),
            capture.as_slice(),
            "a mid-backlog fault must still bypass this frame's capture byte-identically"
        );
        assert_eq!(app.aec.as_ref().unwrap().session.processed_frames(), 0);

        let mut out = [0.0f32; 512];
        renderer.render(&mut out);
        push_mic(&mut mic, &vec![0.1f32; 480]);
        app.frame(WIDTH);
        assert_eq!(
            app.aec.as_ref().unwrap().session.processed_frames(),
            1,
            "processing resumes on the next frame's clean reference"
        );
    }

    #[test]
    fn a_latched_mic_error_stops_feeding_the_session_reference() {
        let (mut app, _mic, mut renderer, error) =
            app_with_sources(RATE, vec![0.3f32; 4 * WINDOW], 8 * WINDOW);
        enable_aec(&mut app);
        app.on_key(press(KeyCode::Char('p')));

        error.set("mic died".to_string()).unwrap();
        for _ in 0..13 {
            let mut out = vec![0.0f32; 512];
            renderer.render(&mut out);
            app.frame(WIDTH);
        }
        assert!(app.mic_error());
        let aec = app.aec.as_ref().unwrap();
        assert_eq!(
            aec.session.staged_reference_len(),
            0,
            "a frozen mic must not accumulate reference into the session"
        );
        assert_eq!(
            app.playback.as_ref().unwrap().reference.occupied_len(),
            0,
            "the ring still drains to discard"
        );
    }

    #[test]
    fn reference_rings_drain_every_frame_with_aec_off() {
        let (mut app, _mic, mut renderer, _error) =
            app_with_sources(RATE, vec![0.3f32; 4 * WINDOW], 8 * WINDOW);
        assert!(app.aec.is_none());
        app.on_key(press(KeyCode::Char('p')));
        let mut out = vec![0.0f32; 1024];
        renderer.render(&mut out);
        assert!(app.playback.as_ref().unwrap().reference.occupied_len() > 0);

        app.frame(WIDTH);
        assert_eq!(app.playback.as_ref().unwrap().reference.occupied_len(), 0);
        assert_eq!(
            app.playback.as_ref().unwrap().reference_meta.occupied_len(),
            0
        );
    }

    #[test]
    fn output_state_snapshot_tracks_playing_then_ended() {
        let (mut app, _mic, mut renderer, _error) =
            app_with_sources(RATE, bin_sine(21, WINDOW), 8 * WINDOW);
        app.on_key(press(KeyCode::Char('p')));
        let mut playing = vec![0.0f32; WINDOW / 2];
        renderer.render(&mut playing);
        app.frame(WIDTH);
        assert_eq!(view_state(&app), PlaybackState::Playing);

        let mut rest = vec![0.0f32; WINDOW];
        renderer.render(&mut rest);
        assert_eq!(state(&app), PlaybackState::Ended, "live state has ended");
        assert_eq!(
            view_state(&app),
            PlaybackState::Playing,
            "the snapshot holds Playing until the next frame observes the end"
        );

        app.frame(WIDTH);
        assert_eq!(view_state(&app), PlaybackState::Ended);
    }

    fn drain_ring(ring: &mut ringbuf::HeapCons<f32>) -> Vec<f32> {
        let mut out = Vec::new();
        while let Some(sample) = ring.try_pop() {
            out.push(sample);
        }
        out
    }

    fn self_muted(app: &App) -> bool {
        app.network.as_ref().unwrap().handle.muted()
    }

    fn net(app: &App) -> &Net {
        app.network.as_ref().unwrap()
    }

    #[test]
    fn frame_forwards_mic_samples_to_the_outbound_ring() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        let (handle, mut rig) = test_handle(4 * WINDOW);
        app.attach_network(handle);

        let samples = bin_sine(21, WINDOW);
        push_mic(&mut mic, &samples);
        app.frame(WIDTH);

        assert_eq!(
            drain_ring(&mut rig.outbound),
            samples,
            "the raw capture is forwarded verbatim"
        );
    }

    #[test]
    fn aec_forwards_processed_capture_not_the_raw_ring() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        let (handle, mut rig) = test_handle(4 * WINDOW);
        app.attach_network(handle);
        enable_aec(&mut app);
        let tap = tap_visualiser(&mut app);

        let raw = bin_sine(21, 480);
        push_mic(&mut mic, &raw);
        app.frame(WIDTH);

        let forwarded = drain_ring(&mut rig.outbound);
        assert!(!forwarded.is_empty(), "a full 10 ms frame forwards");
        assert_eq!(
            forwarded,
            tap.borrow().clone(),
            "the outbound ring carries exactly the AEC-processed output"
        );
        assert_ne!(
            forwarded, raw,
            "the forwarded samples are processed, not the raw ring contents"
        );
    }

    #[test]
    fn full_outbound_ring_drops_newest_and_counts() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        let (handle, mut rig) = test_handle(4);
        app.attach_network(handle);

        push_mic(&mut mic, &[0.5f32; 10]);
        app.frame(WIDTH);

        assert_eq!(
            drain_ring(&mut rig.outbound).len(),
            4,
            "only ring-capacity samples are kept"
        );
        assert_eq!(
            net(&app).handle.outbound_overflows(),
            6,
            "the six newest samples are dropped and counted"
        );
    }

    #[test]
    fn without_network_no_forwarding_and_m_is_inert() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        assert!(app.network.is_none());
        push_mic(&mut mic, &bin_sine(21, WINDOW));
        app.frame(WIDTH);

        for view in [View::Controls, View::Settings] {
            app.view = view;
            assert_eq!(app.on_key(press(KeyCode::Char('m'))), Outcome::Continue);
            assert_eq!(app.view, view, "m must not change the view");
        }
        assert!(app.network.is_none());
    }

    #[test]
    fn m_toggles_the_shared_mute_flag_from_both_views() {
        let (_mic, mut app) = mic_rig(WINDOW);
        let (handle, _rig) = test_handle(4);
        app.attach_network(handle);
        assert!(!self_muted(&app));

        app.on_key(press(KeyCode::Char('m')));
        assert!(self_muted(&app), "m mutes from controls");
        app.on_key(press(KeyCode::Char('m')));
        assert!(!self_muted(&app), "m unmutes again");

        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('m')));
        assert!(self_muted(&app), "m also toggles from settings");
    }

    #[test]
    fn m_repeat_and_release_are_inert() {
        for start in [View::Controls, View::Settings] {
            for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
                let (_mic, mut app) = mic_rig(WINDOW);
                let (handle, _rig) = test_handle(4);
                app.attach_network(handle);
                app.view = start;
                let key = KeyEvent::new_with_kind(KeyCode::Char('m'), KeyModifiers::NONE, kind);
                app.on_key(key);
                assert!(
                    !self_muted(&app),
                    "{kind:?} from {start:?} must not toggle mute"
                );
            }
        }
    }

    #[test]
    fn frame_surfaces_peer_transitions_and_mute() {
        let (_mic, mut app) = mic_rig(WINDOW);
        let (handle, mut rig) = test_handle(4);
        app.attach_network(handle);

        app.frame(WIDTH);
        assert!(!net(&app).announced);
        assert_eq!(net(&app).connection, Connection::Waiting);

        rig.events.try_push(PeerEvent::Connected).unwrap();
        rig.set_connection(Connection::Connected);
        app.frame(WIDTH);
        assert!(net(&app).announced);
        assert_eq!(net(&app).connection, Connection::Connected);

        rig.events.try_push(PeerEvent::Muted(true)).unwrap();
        rig.set_peer_muted(true);
        app.frame(WIDTH);
        assert!(net(&app).peer_muted);

        rig.events.try_push(PeerEvent::Gone).unwrap();
        rig.set_connection(Connection::Gone);
        app.frame(WIDTH);
        assert!(net(&app).announced, "announced persists across gone");
        assert_eq!(net(&app).connection, Connection::Gone);

        rig.events.try_push(PeerEvent::Connected).unwrap();
        rig.set_connection(Connection::Connected);
        rig.set_peer_muted(false);
        rig.events.try_push(PeerEvent::Muted(false)).unwrap();
        app.frame(WIDTH);
        assert_eq!(net(&app).connection, Connection::Connected);
        assert!(!net(&app).peer_muted);
    }

    #[test]
    fn seat_conflict_polls_through_a_saturated_event_ring() {
        let (_mic, mut app) = mic_rig(WINDOW);
        let (handle, mut rig) = test_handle(4);
        app.attach_network(handle);

        // Saturate the event ring so any further edge is dropped on the floor.
        while rig.events.try_push(PeerEvent::Connected).is_ok() {}
        // The terminal verdict is a polled atomic, so the exit survives the dropped events.
        rig.set_seat_conflict(3);

        app.frame(WIDTH);
        assert_eq!(
            app.seat_conflict(),
            Some(seat_conflict_message(3)),
            "a dropped event must not lose the polled exit verdict"
        );
    }

    #[test]
    fn drain_network_surfaces_seats_and_conflict() {
        let (_mic, mut app) = mic_rig(WINDOW);
        let (handle, rig) = test_handle(4);
        app.attach_network(handle);
        rig.set_own_seat(2);
        rig.set_peer_seat(3);
        rig.set_peer_conflict(true);

        app.frame(WIDTH);

        let view = app.network_view().unwrap();
        assert_eq!(view.own_seat, Some(2));
        assert_eq!(view.peer_seat, Some(3));
        assert!(view.conflict);
    }

    #[test]
    fn network_view_computes_the_heard_direction_for_a_resolved_pair() {
        let (_mic, mut app) = mic_rig(WINDOW);
        let (handle, rig) = test_handle(4);
        app.attach_network(handle);
        rig.set_own_seat(0);
        rig.set_peer_seat(2);

        app.frame(WIDTH);

        assert_eq!(
            app.network_view().unwrap().direction,
            Some("L60\u{b0}"),
            "seat 0 hears seat 2 at L60\u{b0}"
        );
    }

    #[test]
    fn network_view_yields_no_direction_for_equal_seats() {
        let (_mic, mut app) = mic_rig(WINDOW);
        let (handle, rig) = test_handle(4);
        app.attach_network(handle);
        rig.set_own_seat(1);
        rig.set_peer_seat(1);

        app.frame(WIDTH);

        assert_eq!(
            app.network_view().unwrap().direction,
            None,
            "equal seats never call relative_azimuth"
        );
    }

    fn bind_loopback() -> UdpSocket {
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()
    }

    fn attach_real_handle(app: &mut App, peer: SocketAddr) {
        let core = live_core(48_000, 1, 1 << 16, 1 << 16, 1 << 16);
        let handle = start(
            0,
            peer,
            48_000,
            48_000,
            None,
            Brirs::prepare(48_000).unwrap(),
            core.playout,
            core.reset,
            core.underruns,
        )
        .unwrap();
        app.attach_network(handle);
    }

    fn handle_dest(app: &App) -> SocketAddr {
        let port = net(app).handle.local_addr().port();
        SocketAddr::from((Ipv4Addr::LOCALHOST, port))
    }

    fn poll_until(app: &mut App, cap: Duration, mut done: impl FnMut(&App) -> bool) -> bool {
        let start = Instant::now();
        loop {
            app.frame(WIDTH);
            if done(app) {
                return true;
            }
            if start.elapsed() >= cap {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn shutdown_network(app: &mut App) {
        if let Some(net) = app.network.take() {
            net.handle.shutdown();
        }
    }

    #[test]
    fn restart_recovers_a_muted_peer_in_the_view() {
        let (_mic, mut app) = mic_rig(WINDOW);
        let peer = bind_loopback();
        attach_real_handle(&mut app, peer.local_addr().unwrap());
        let dest = handle_dest(&app);
        let cap = Duration::from_secs(10);

        peer.send_to(&encode_ping(1_000, 0, true, None), dest)
            .unwrap();
        assert!(
            poll_until(&mut app, cap, |a| net(a).connection
                == Connection::Connected
                && net(a).peer_muted),
            "the muted peer connects and shows muted"
        );

        peer.send_to(&encode_ping(2_000, 0, false, None), dest)
            .unwrap();
        assert!(
            poll_until(&mut app, cap, |a| net(a).connection
                == Connection::Connected
                && !net(a).peer_muted),
            "a higher-epoch restart lands connected and unmuted"
        );
        assert!(net(&app).announced);

        shutdown_network(&mut app);
    }

    #[test]
    fn gone_adoption_recovers_a_muted_peer_in_the_view() {
        let (_mic, mut app) = mic_rig(WINDOW);
        let peer = bind_loopback();
        attach_real_handle(&mut app, peer.local_addr().unwrap());
        let dest = handle_dest(&app);
        let cap = Duration::from_secs(10);

        peer.send_to(&encode_ping(1_000, 0, true, None), dest)
            .unwrap();
        assert!(
            poll_until(&mut app, cap, |a| net(a).peer_muted),
            "the muted peer surfaces as peer-muted"
        );

        // Stop sending; only the real ~3 s liveness timeout can mark the peer gone.
        assert!(
            poll_until(&mut app, cap, |a| net(a).connection == Connection::Gone),
            "the peer goes gone after the liveness timeout"
        );

        peer.send_to(&encode_ping(1_000, 9, false, None), dest)
            .unwrap();
        assert!(
            poll_until(&mut app, cap, |a| net(a).connection
                == Connection::Connected
                && !net(a).peer_muted),
            "gone-adoption lands connected and unmuted"
        );
        assert!(net(&app).announced);

        shutdown_network(&mut app);
    }

    #[test]
    fn peer_mute_propagates_through_the_frame() {
        let (_mic, mut app) = mic_rig(WINDOW);
        let peer = bind_loopback();
        attach_real_handle(&mut app, peer.local_addr().unwrap());
        let dest = handle_dest(&app);
        let cap = Duration::from_secs(10);

        peer.send_to(&encode_ping(1_000, 0, true, None), dest)
            .unwrap();
        assert!(
            poll_until(&mut app, cap, |a| net(a).peer_muted),
            "a flagged ping surfaces as peer-muted"
        );

        peer.send_to(&encode_ping(1_000, 1, false, None), dest)
            .unwrap();
        assert!(
            poll_until(&mut app, cap, |a| !net(a).peer_muted
                && net(a).connection == Connection::Connected),
            "an unflagged successor clears peer-muted"
        );

        shutdown_network(&mut app);
    }
}
