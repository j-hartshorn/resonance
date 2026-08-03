use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Padding, Paragraph, Widget};

pub struct Controls {
    muted: Option<bool>,
}

impl Controls {
    pub fn new(muted: Option<bool>) -> Self {
        Self { muted }
    }
}

impl Widget for Controls {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered()
            .title(" Controls ")
            .padding(Padding::horizontal(1));
        let text = match self.muted {
            Some(true) => "[m] unmute\n[,] settings\n[q] quit",
            Some(false) => "[m] mute\n[,] settings\n[q] quit",
            None => "[,] settings\n[q] quit",
        };
        Paragraph::new(text).block(block).render(area, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::Controls;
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

    fn render(muted: Option<bool>) -> Buffer {
        let area = Rect::new(0, 0, 18, 6);
        let mut buf = Buffer::empty(area);
        Controls::new(muted).render(area, &mut buf);
        buf
    }

    #[test]
    fn shows_settings_and_quit_without_network() {
        let buf = render(None);
        assert_eq!(line(&buf, 1), "[,] settings");
        assert_eq!(line(&buf, 2), "[q] quit");
        assert_eq!(line(&buf, 3), "");
    }

    #[test]
    fn network_unmuted_shows_mute_hint() {
        let buf = render(Some(false));
        assert_eq!(line(&buf, 1), "[m] mute");
        assert_eq!(line(&buf, 2), "[,] settings");
        assert_eq!(line(&buf, 3), "[q] quit");
    }

    #[test]
    fn network_muted_shows_unmute_hint() {
        let buf = render(Some(true));
        assert_eq!(line(&buf, 1), "[m] unmute");
        assert_eq!(line(&buf, 2), "[,] settings");
        assert_eq!(line(&buf, 3), "[q] quit");
    }
}
