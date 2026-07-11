use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Widget};

use super::spectrum::SpectrumWidget;

pub struct Input<'a> {
    levels: &'a [f32],
}

impl<'a> Input<'a> {
    pub fn new(levels: &'a [f32]) -> Self {
        Self { levels }
    }
}

impl Widget for Input<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered().title(" Input ");
        let inner = block.inner(area);
        block.render(area, buf);
        SpectrumWidget::new(self.levels).render(inner, buf);
    }
}
