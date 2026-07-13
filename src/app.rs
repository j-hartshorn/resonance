use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind};
use futures::StreamExt;
use ratatui::DefaultTerminal;
use ratatui::layout::Rect;
use ringbuf::traits::Consumer;
use tokio::time::{MissedTickBehavior, interval};

use crate::audio::capture::{Capture, RingConsumer};
use crate::audio::playback::{Playback, PlaybackHandle, PlaybackState};
use crate::dsp::amplitude::AmplitudeMeter;
use crate::dsp::spectrum::SpectrumAnalyser;
use crate::dsp::{VisualMode, Visualiser};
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
}

struct App {
    mode: VisualMode,
    visualiser: Box<dyn Visualiser>,
    sample_rate: u32,
    consumer: RingConsumer,
    levels: Vec<f32>,
    error: Arc<OnceLock<String>>,
    frozen: bool,
    view: View,
    playback: Option<PlaybackHandle>,
    output: Option<Output>,
}

impl App {
    fn new(consumer: RingConsumer, sample_rate: u32, error: Arc<OnceLock<String>>) -> Self {
        let mode = VisualMode::default();
        Self {
            visualiser: Self::adapter(mode, sample_rate),
            mode,
            sample_rate,
            consumer,
            levels: Vec::new(),
            error,
            frozen: false,
            view: View::default(),
            playback: None,
            output: None,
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
        });
        self.playback = Some(handle);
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
            }),
            _ => None,
        }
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
            KeyCode::Char('p') => {
                if let Some(playback) = &self.playback {
                    playback.request_play();
                }
                Outcome::Continue
            }
            KeyCode::Char('q') => Outcome::Quit,
            _ => Outcome::Continue,
        }
    }

    fn frame(&mut self, bucket_width: usize) {
        self.frozen = self.frozen || self.error.get().is_some();
        if !self.frozen {
            let mut buf = [0.0f32; DRAIN_BUF];
            loop {
                let n = self.consumer.pop_slice(&mut buf);
                if n == 0 {
                    break;
                }
                self.visualiser.push_samples(&buf[..n]);
            }
            self.levels = self.visualiser.tick(bucket_width).to_vec();
        }
        if let (Some(output), Some(playback)) = (&mut self.output, &mut self.playback) {
            output.state = playback.state();
            output.frozen = output.frozen || output.state == PlaybackState::Error;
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
}

pub async fn run(
    mut terminal: DefaultTerminal,
    capture: Capture,
    playback: Option<Playback>,
) -> Result<()> {
    let Capture {
        stream: _stream,
        consumer,
        sample_rate,
        device_name,
        error,
    } = capture;
    let (_playback_stream, playback_handle) = match playback {
        Some(Playback { stream, handle }) => (Some(stream), Some(handle)),
        None => (None, None),
    };
    let mut app = App::new(consumer, sample_rate, error);
    if let Some(handle) = playback_handle {
        app.attach_playback(handle);
    }
    let mut ticker = interval(FRAME);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut events = EventStream::new();

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let size = terminal.size()?;
                let area = Rect::new(0, 0, size.width, size.height);
                let bucket_width = ui::visual_content(ui::panels(area).visual).width as usize;
                app.frame(bucket_width);
                let mic_error = app.mic_error();
                let show_settings = app.show_settings();
                let playback = app.playback_view();
                terminal.draw(|frame| {
                    ui::render(
                        frame,
                        &app.levels,
                        app.mode,
                        &device_name,
                        mic_error,
                        show_settings,
                        playback,
                    )
                })?;
            }
            Some(event) = events.next() => {
                if let Event::Key(key) = event?
                    && app.on_key(key) == Outcome::Quit
                {
                    break;
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{App, Outcome, View};
    use crate::audio::playback::{PlaybackHandle, PlaybackState, Renderer, test_playback};
    use crate::dsp::spectrum::{SpectrumAnalyser, effective_buckets};
    use crate::dsp::{VisualMode, Visualiser};
    use crate::tuning::{DECAY_S, FPS, fft_length};
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use ringbuf::HeapRb;
    use ringbuf::traits::{Observer, Producer, Split};
    use std::sync::{Arc, OnceLock};

    const RATE: u32 = 48_000;
    const WINDOW: usize = fft_length(RATE);
    const WIDTH: usize = 24;

    fn transition(start: View, key: KeyEvent) -> (View, Outcome) {
        let (_producer, consumer) = HeapRb::<f32>::new(WINDOW).split();
        let mut app = App::new(consumer, RATE, Arc::new(OnceLock::new()));
        app.view = start;
        let outcome = app.on_key(key);
        (app.view, outcome)
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn default_view_is_controls() {
        let (_producer, consumer) = HeapRb::<f32>::new(WINDOW).split();
        let app = App::new(consumer, RATE, Arc::new(OnceLock::new()));
        assert_eq!(app.view, View::Controls);
    }

    #[test]
    fn default_mode_is_spectrum() {
        let (_producer, consumer) = HeapRb::<f32>::new(WINDOW).split();
        let app = App::new(consumer, RATE, Arc::new(OnceLock::new()));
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
        let (mut producer, consumer) = HeapRb::<f32>::new(WINDOW).split();
        producer.push_slice(&bin_sine(k, WINDOW));
        let mut app = App::new(consumer, RATE, Arc::new(OnceLock::new()));
        app.frame(WIDTH);
        peak(&app.levels)
    }

    #[test]
    fn frame_drains_whole_backlog_then_holds_latest_window() {
        let (mut producer, consumer) = HeapRb::<f32>::new(4 * WINDOW).split();
        assert_eq!(producer.push_slice(&bin_sine(21, 2 * WINDOW)), 2 * WINDOW);
        assert_eq!(producer.push_slice(&bin_sine(50, WINDOW)), WINDOW);
        let mut app = App::new(consumer, RATE, Arc::new(OnceLock::new()));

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

        producer.push_slice(&vec![0.0; WINDOW]);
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
        let (mut producer, consumer) = HeapRb::<f32>::new(2 * WINDOW).split();
        producer.push_slice(&bin_sine(21, WINDOW));
        let mut app = App::new(consumer, RATE, Arc::new(OnceLock::new()));

        app.frame(0);
        assert_eq!(app.consumer.occupied_len(), 0);
        assert!(app.levels.is_empty(), "analyser idles without a tick");
    }

    #[test]
    fn error_slot_freezes_levels_and_stops_draining() {
        let (mut producer, consumer) = HeapRb::<f32>::new(4 * WINDOW).split();
        producer.push_slice(&bin_sine(21, WINDOW));
        let error = Arc::new(OnceLock::new());
        let mut app = App::new(consumer, RATE, error.clone());

        app.frame(WIDTH);
        assert!(!app.mic_error());
        let attacked = app.levels.clone();

        producer.push_slice(&vec![0.0; WINDOW]);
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
            assert_eq!(producer.push_slice(&bin_sine(50, WINDOW)), WINDOW);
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
        let (_producer, consumer) = HeapRb::<f32>::new(WINDOW).split();
        let mut app = App::new(consumer, RATE, Arc::new(OnceLock::new()));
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

        let (mut producer, consumer) = HeapRb::<f32>::new(4 * WINDOW).split();
        producer.push_slice(&bin_sine(21, WINDOW));
        let mut app = App::new(consumer, RATE, Arc::new(OnceLock::new()));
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

        producer.push_slice(&vec![0.2f32; WINDOW]);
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
        let (_producer, consumer) = HeapRb::<f32>::new(WINDOW).split();
        let mut app = App::new(consumer, RATE, Arc::new(OnceLock::new()));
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
                let (_producer, consumer) = HeapRb::<f32>::new(WINDOW).split();
                let mut app = App::new(consumer, RATE, Arc::new(OnceLock::new()));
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
        let (mut producer, consumer) = HeapRb::<f32>::new(4 * WINDOW).split();
        producer.push_slice(&bin_sine(21, WINDOW));
        let error = Arc::new(OnceLock::new());
        let mut app = App::new(consumer, RATE, error.clone());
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
        let (mut producer, consumer) = HeapRb::<f32>::new(8 * WINDOW).split();
        let error = Arc::new(OnceLock::new());
        let mut app = App::new(consumer, RATE, error.clone());
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude);

        producer.push_slice(&vec![0.05f32; WINDOW]);
        app.frame(WIDTH);
        assert!(
            app.levels.iter().any(|&l| l > 0.0),
            "amplitude levels must be non-zero before the freeze"
        );
        let frozen = app.levels.clone();

        error.set("stream died".to_string()).unwrap();
        assert_eq!(producer.push_slice(&vec![0.9f32; WINDOW]), WINDOW);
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
        let (mut producer, consumer) = HeapRb::<f32>::new(8 * WINDOW).split();
        let mut app = App::new(consumer, RATE, Arc::new(OnceLock::new()));
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude);

        producer.push_slice(&vec![0.3f32; 3 * WINDOW]);
        app.frame(WIDTH);
        assert_eq!(
            app.consumer.occupied_len(),
            0,
            "an amplitude-mode frame must drain the whole backlog"
        );
    }

    fn playback_handle(samples: Vec<f32>) -> (PlaybackHandle, Renderer) {
        test_playback(samples, 1, 1, 48_000, 4096, "Speakers", "song.wav")
    }

    fn app_with_playback(samples: Vec<f32>) -> (App, Renderer) {
        let (_producer, consumer) = HeapRb::<f32>::new(WINDOW).split();
        let mut app = App::new(consumer, RATE, Arc::new(OnceLock::new()));
        let (handle, renderer) = playback_handle(samples);
        app.attach_playback(handle);
        (app, renderer)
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
        let (_producer, consumer) = HeapRb::<f32>::new(WINDOW).split();
        let mut app = App::new(consumer, RATE, Arc::new(OnceLock::new()));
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

    fn app_with_sources(
        output_rate: u32,
        output_samples: Vec<f32>,
        visual_capacity: usize,
    ) -> (App, ringbuf::HeapProd<f32>, Renderer, Arc<OnceLock<String>>) {
        let (producer, consumer) = HeapRb::<f32>::new(8 * WINDOW).split();
        let error = Arc::new(OnceLock::new());
        let mut app = App::new(consumer, RATE, error.clone());
        let (handle, renderer) = test_playback(
            output_samples,
            1,
            1,
            output_rate,
            visual_capacity,
            "Speakers",
            "song.wav",
        );
        app.attach_playback(handle);
        (app, producer, renderer, error)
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
        assert_eq!(mic.push_slice(&bin_sine(21, 2 * WINDOW)), 2 * WINDOW);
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
        mic.push_slice(&bin_sine(21, WINDOW));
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
        mic.push_slice(&bin_sine(50, WINDOW));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        let input_attacked = app.levels.clone();
        assert!(input_attacked.iter().any(|&l| l > 0.0));
        assert!(output_levels(&app).iter().any(|&l| l > 0.0));

        error.set("mic died".to_string()).unwrap();
        assert_eq!(mic.push_slice(&bin_sine(21, WINDOW)), WINDOW);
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
        mic.push_slice(&bin_sine(50, WINDOW));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        let output_attacked = output_levels(&app);
        assert!(output_attacked.iter().any(|&l| l > 0.0));
        assert!(app.levels.iter().any(|&l| l > 0.0));

        app.playback.as_ref().unwrap().fail();
        let mut out2 = vec![0.0f32; WINDOW];
        renderer.render(&mut out2);
        assert_eq!(mic.push_slice(&bin_sine(21, WINDOW)), WINDOW);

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
        mic.push_slice(&bin_sine(50, WINDOW));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        let input_attacked = app.levels.clone();
        let output_attacked = output_levels(&app);

        error.set("mic died".to_string()).unwrap();
        app.playback.as_ref().unwrap().fail();
        assert_eq!(mic.push_slice(&bin_sine(21, WINDOW)), WINDOW);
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
        let (_producer, consumer) = HeapRb::<f32>::new(WINDOW).split();
        let error = Arc::new(OnceLock::new());
        let mut app = App::new(consumer, RATE, error.clone());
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
        mic.push_slice(&bin_sine(21, WINDOW));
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
        mic.push_slice(&bin_sine(21, WINDOW));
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
        mic.push_slice(&vec![0.2f32; WINDOW]);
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
}
