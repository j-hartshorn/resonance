use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Widget};

use super::spectrum::SpectrumWidget;

pub struct Input<'a> {
    levels: &'a [f32],
    mic_error: bool,
}

impl<'a> Input<'a> {
    pub fn new(levels: &'a [f32], mic_error: bool) -> Self {
        Self { levels, mic_error }
    }
}

impl Widget for Input<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let inner = super::layout::input_inner(area);
        let title = if self.mic_error {
            " Input (mic error) "
        } else {
            " Input "
        };
        Block::bordered().title(title).render(area, buf);
        SpectrumWidget::new(self.levels).render(inner, buf);
    }
}
