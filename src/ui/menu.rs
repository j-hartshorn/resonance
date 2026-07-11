use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Padding, Paragraph, Widget};

pub struct Call;

impl Widget for Call {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered()
            .title(" Call ")
            .padding(Padding::horizontal(1));
        Paragraph::new("0/6 in session\n\n[q] quit")
            .block(block)
            .render(area, buf);
    }
}
