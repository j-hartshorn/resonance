use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode};
use futures::StreamExt;
use ratatui::DefaultTerminal;
use ratatui::layout::Rect;
use ringbuf::traits::Consumer;
use tokio::time::{MissedTickBehavior, interval};

use crate::audio::capture::{Capture, RingConsumer};
use crate::dsp::spectrum::SpectrumAnalyser;
use crate::tuning::FPS;
use crate::ui;

const FRAME: Duration = Duration::from_nanos(1_000_000_000 / FPS as u64);
const DRAIN_BUF: usize = 1024;

struct App {
    analyser: SpectrumAnalyser,
    consumer: RingConsumer,
    levels: Vec<f32>,
    error: Arc<OnceLock<String>>,
    frozen: bool,
}

impl App {
    fn new(consumer: RingConsumer, sample_rate: u32, error: Arc<OnceLock<String>>) -> Self {
        Self {
            analyser: SpectrumAnalyser::new(sample_rate, 1),
            consumer,
            levels: Vec::new(),
            error,
            frozen: false,
        }
    }

    fn mic_error(&self) -> bool {
        self.frozen
    }

    fn frame(&mut self, bucket_width: usize) {
        self.frozen = self.frozen || self.error.get().is_some();
        if self.frozen {
            return;
        }
        if bucket_width > 0 {
            self.analyser.resize_to(bucket_width);
        }
        let mut buf = [0.0f32; DRAIN_BUF];
        loop {
            let n = self.consumer.pop_slice(&mut buf);
            if n == 0 {
                break;
            }
            self.analyser.push_samples(&buf[..n]);
        }
        if bucket_width == 0 {
            return;
        }
        self.levels = self.analyser.tick().to_vec();
    }
}

pub async fn run(mut terminal: DefaultTerminal, capture: Capture) -> Result<()> {
    let Capture {
        stream: _stream,
        consumer,
        sample_rate,
        device_name,
        error,
    } = capture;
    let mut app = App::new(consumer, sample_rate, error);
    let mut ticker = interval(FRAME);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut events = EventStream::new();

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let size = terminal.size()?;
                let area = Rect::new(0, 0, size.width, size.height);
                let bucket_width = ui::panels(area)
                    .map_or(0, |p| ui::input_inner(p.input).width as usize);
                app.frame(bucket_width);
                terminal.draw(|frame| {
                    ui::render(frame, &app.levels, &device_name, app.mic_error())
                })?;
            }
            Some(event) = events.next() => {
                if let Event::Key(key) = event?
                    && key.code == KeyCode::Char('q')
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
    use super::App;
    use crate::tuning::{DECAY_S, FPS, fft_length};
    use ringbuf::HeapRb;
    use ringbuf::traits::{Observer, Producer, Split};
    use std::sync::{Arc, OnceLock};

    const RATE: u32 = 48_000;
    const WINDOW: usize = fft_length(RATE);
    const WIDTH: usize = 24;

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
}
