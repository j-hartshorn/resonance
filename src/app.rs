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
use crate::audio::playback::{Playback, PlaybackHandle};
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
        }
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
                if self.view == View::Settings && !self.frozen {
                    self.mode = match self.mode {
                        VisualMode::Spectrum => VisualMode::Amplitude,
                        VisualMode::Amplitude => VisualMode::Spectrum,
                    };
                    self.visualiser = Self::adapter(self.mode, self.sample_rate);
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
        if self.frozen {
            return;
        }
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
    app.playback = playback_handle;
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
                let playback = app.playback.as_ref().map(|handle| ui::PlaybackView {
                    state: handle.state(),
                    output_device: handle.output_device(),
                    file_name: handle.file_name(),
                });
                terminal.draw(|frame| {
                    ui::render(
                        frame,
                        &app.levels,
                        app.mode,
                        &device_name,
                        app.mic_error(),
                        app.show_settings(),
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
    use crate::dsp::VisualMode;
    use crate::dsp::spectrum::effective_buckets;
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
        app.playback = Some(handle);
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
}
