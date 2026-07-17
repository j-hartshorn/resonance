use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Padding, Paragraph, Widget};

use crate::audio::playback::PlaybackState;

pub struct Controls {
    playback: Option<PlaybackState>,
    muted: Option<bool>,
}

impl Controls {
    pub fn new(playback: Option<PlaybackState>, muted: Option<bool>) -> Self {
        Self { playback, muted }
    }
}

impl Widget for Controls {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered()
            .title(" Controls ")
            .padding(Padding::horizontal(1));
        let text = match self.muted {
            Some(muted) => {
                let hint = if muted { "[m] unmute" } else { "[m] mute" };
                format!("{hint}\n[,] settings\n[q] quit")
            }
            None => match self.playback {
                Some(state) => format!("{}\n[,] settings\n[q] quit", playback_line(state)),
                None => "[,] settings\n[q] quit".to_string(),
            },
        };
        Paragraph::new(text).block(block).render(area, buf);
    }
}

fn playback_line(state: PlaybackState) -> &'static str {
    match state {
        PlaybackState::Ready => "[p] play",
        PlaybackState::Playing => "playing",
        PlaybackState::Ended => "[p] replay",
        PlaybackState::Error => "output error",
    }
}

#[cfg(test)]
mod tests {
    use super::Controls;
    use crate::audio::playback::PlaybackState;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::Widget;

    fn line(buf: &Buffer, y: u16) -> String {
        let width = buf.area.width;
        (2..width - 2)
            .map(|x| buf[(x, y)].symbol())
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    fn render(playback: Option<PlaybackState>, muted: Option<bool>) -> Buffer {
        let area = Rect::new(0, 0, 18, 6);
        let mut buf = Buffer::empty(area);
        Controls::new(playback, muted).render(area, &mut buf);
        buf
    }

    #[test]
    fn mic_only_shows_settings_and_quit() {
        let buf = render(None, None);
        assert_eq!(line(&buf, 1), "[,] settings");
        assert_eq!(line(&buf, 2), "[q] quit");
        assert_eq!(line(&buf, 3), "");
    }

    #[test]
    fn ready_prepends_play_line() {
        let buf = render(Some(PlaybackState::Ready), None);
        assert_eq!(line(&buf, 1), "[p] play");
        assert_eq!(line(&buf, 2), "[,] settings");
        assert_eq!(line(&buf, 3), "[q] quit");
    }

    #[test]
    fn playing_prepends_playing_line() {
        let buf = render(Some(PlaybackState::Playing), None);
        assert_eq!(line(&buf, 1), "playing");
        assert_eq!(line(&buf, 2), "[,] settings");
        assert_eq!(line(&buf, 3), "[q] quit");
    }

    #[test]
    fn ended_prepends_replay_line() {
        let buf = render(Some(PlaybackState::Ended), None);
        assert_eq!(line(&buf, 1), "[p] replay");
        assert_eq!(line(&buf, 2), "[,] settings");
        assert_eq!(line(&buf, 3), "[q] quit");
    }

    #[test]
    fn error_prepends_output_error_line() {
        let buf = render(Some(PlaybackState::Error), None);
        assert_eq!(line(&buf, 1), "output error");
        assert_eq!(line(&buf, 2), "[,] settings");
        assert_eq!(line(&buf, 3), "[q] quit");
    }

    #[test]
    fn network_unmuted_shows_mute_hint_without_play() {
        let buf = render(Some(PlaybackState::Ready), Some(false));
        assert_eq!(line(&buf, 1), "[m] mute");
        assert_eq!(line(&buf, 2), "[,] settings");
        assert_eq!(line(&buf, 3), "[q] quit");
    }

    #[test]
    fn network_muted_shows_unmute_hint() {
        let buf = render(Some(PlaybackState::Ready), Some(true));
        assert_eq!(line(&buf, 1), "[m] unmute");
        assert_eq!(line(&buf, 2), "[,] settings");
        assert_eq!(line(&buf, 3), "[q] quit");
    }
}
