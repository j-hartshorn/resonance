use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Widget};

pub struct Input;

impl Widget for Input {
    fn render(self, area: Rect, buf: &mut Buffer) {
        Block::bordered().title(" Input ").render(area, buf);
    }
}
