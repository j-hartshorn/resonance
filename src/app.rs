use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode};
use futures::StreamExt;
use ratatui::DefaultTerminal;
use tokio::time::interval;

use crate::ui;

const FRAME: Duration = Duration::from_millis(33);

pub async fn run(mut terminal: DefaultTerminal) -> Result<()> {
    let mut ticker = interval(FRAME);
    let mut events = EventStream::new();

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                terminal.draw(ui::render)?;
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
