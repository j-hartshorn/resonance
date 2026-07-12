use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Padding, Paragraph, Widget};

pub struct Controls;

impl Widget for Controls {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered()
            .title(" Controls ")
            .padding(Padding::horizontal(1));
        Paragraph::new("[,] settings\n[q] quit")
            .block(block)
            .render(area, buf);
    }
}
