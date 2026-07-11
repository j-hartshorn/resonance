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
