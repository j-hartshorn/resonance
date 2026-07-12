use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Padding, Paragraph, Widget};

pub struct Settings<'a> {
    device: &'a str,
}

impl<'a> Settings<'a> {
    pub fn new(device: &'a str) -> Self {
        Self { device }
    }
}

impl Widget for Settings<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered()
            .title(" Settings ")
            .padding(Padding::horizontal(1));
        Paragraph::new(format!("device: {}", self.device))
            .block(block)
            .render(area, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::Settings;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::Widget;

    fn row(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    #[test]
    fn long_device_label_clips_on_one_line_without_wrapping() {
        let area = Rect::new(0, 0, 18, 5);
        let mut buf = Buffer::empty(area);
        Settings::new("Extremely Long Microphone Device Label").render(area, &mut buf);
        assert!(row(&buf, 1).starts_with("│ device: "));
        assert_eq!(row(&buf, 2), "│                │");
    }
}
