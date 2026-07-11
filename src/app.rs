use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode};
use futures::StreamExt;
use ratatui::DefaultTerminal;
use tokio::time::interval;

use crate::ui;

const FRAME: Duration = Duration::from_millis(33);

pub struct App {
    levels: Vec<f32>,
}

impl App {
    pub fn new() -> Self {
        let levels = (0..24).map(|i| i as f32 / 23.0).collect();
        Self { levels }
    }

    pub fn levels(&self) -> &[f32] {
        &self.levels
    }
}

pub async fn run(mut terminal: DefaultTerminal) -> Result<()> {
    let app = App::new();
    let mut ticker = interval(FRAME);
    let mut events = EventStream::new();

    loop {
        tokio::select! {
            _ = ticker.tick() => {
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
