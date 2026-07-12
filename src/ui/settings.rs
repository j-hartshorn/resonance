use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Padding, Paragraph, Widget};

use crate::dsp::VisualMode;

pub struct Settings<'a> {
    device: &'a str,
    mode: VisualMode,
}

impl<'a> Settings<'a> {
    pub fn new(device: &'a str, mode: VisualMode) -> Self {
        Self { device, mode }
    }
}

impl Widget for Settings<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered()
            .title(" Settings ")
            .padding(Padding::horizontal(1));
        let visual = match self.mode {
            VisualMode::Spectrum => "spectrum",
            VisualMode::Amplitude => "amplitude",
        };
        Paragraph::new(format!("device: {}\n[v] visual: {}", self.device, visual))
            .block(block)
            .render(area, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::Settings;
    use crate::dsp::VisualMode;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::Widget;

    fn row(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    #[test]
    fn long_device_label_clips_on_one_line_without_wrapping() {
        let area = Rect::new(0, 0, 30, 5);
        let mut buf = Buffer::empty(area);
        Settings::new(
            "Extremely Long Microphone Device Label",
            VisualMode::Spectrum,
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 1), "│ device: Extremely Long Mic │");
        assert_eq!(row(&buf, 2), "│ [v] visual: spectrum       │");
    }

    #[test]
    fn amplitude_mode_shows_amplitude_visual_line() {
        let area = Rect::new(0, 0, 30, 5);
        let mut buf = Buffer::empty(area);
        Settings::new("Test Microphone", VisualMode::Amplitude).render(area, &mut buf);
        assert_eq!(row(&buf, 2), "│ [v] visual: amplitude      │");
    }
}
