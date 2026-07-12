use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Padding, Paragraph, Widget};

pub struct Participants;

impl Widget for Participants {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered()
            .title(" Participants ")
            .padding(Padding::horizontal(1));
        Paragraph::new("◉ you").block(block).render(area, buf);
    }
}
