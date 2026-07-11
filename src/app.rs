use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode};
use futures::StreamExt;
use ratatui::DefaultTerminal;
use ratatui::layout::Rect;
use tokio::time::{MissedTickBehavior, interval};

use crate::audio::synthetic::SweepSource;
use crate::dsp::spectrum::SpectrumAnalyser;
use crate::tuning::{FPS, SAMPLE_RATE};
use crate::ui;

const FRAME: Duration = Duration::from_nanos(1_000_000_000 / FPS as u64);

pub struct App {
    analyser: SpectrumAnalyser,
    source: SweepSource,
    levels: Vec<f32>,
}

impl App {
    pub fn new() -> Self {
        Self {
            analyser: SpectrumAnalyser::new(SAMPLE_RATE, 1),
            source: SweepSource::new(),
            levels: Vec::new(),
        }
    }

    pub fn levels(&self) -> &[f32] {
        &self.levels
    }

    fn frame(&mut self, bucket_width: usize) {
        if bucket_width == 0 {
            return;
        }
        self.analyser.resize_to(bucket_width);
        let samples = self.source.next_block();
        self.analyser.push_samples(&samples);
        self.levels = self.analyser.tick().to_vec();
    }
}

pub async fn run(mut terminal: DefaultTerminal) -> Result<()> {
    let mut app = App::new();
    let mut ticker = interval(FRAME);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut events = EventStream::new();

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let size = terminal.size()?;
                let area = Rect::new(0, 0, size.width, size.height);
                let bucket_width = ui::panels(area)
                    .map_or(0, |p| p.input.width.saturating_sub(2) as usize);
                app.frame(bucket_width);
                terminal.draw(|frame| ui::render(frame, app.levels()))?;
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
