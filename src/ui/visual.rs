use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::{Block, Widget};

use crate::dsp::VisualMode;

const FULL: &str = "█";
const CAPS: [&str; 8] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇"];

pub struct Visual<'a> {
    levels: &'a [f32],
    mode: VisualMode,
    mic_error: bool,
}

impl<'a> Visual<'a> {
    pub fn new(levels: &'a [f32], mode: VisualMode, mic_error: bool) -> Self {
        Self {
            levels,
            mode,
            mic_error,
        }
    }
}

impl Widget for Visual<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let content = super::layout::visual_content(area);
        let title = match (self.mode, self.mic_error) {
            (VisualMode::Spectrum, false) => " Spectrum ",
            (VisualMode::Spectrum, true) => " Spectrum (mic error) ",
            (VisualMode::Amplitude, false) => " Amplitude ",
            (VisualMode::Amplitude, true) => " Amplitude (mic error) ",
        };
        Block::bordered().title(title).render(area, buf);
        VisualWidget::new(self.levels).render(content, buf);
    }
}

struct VisualWidget<'a> {
    levels: &'a [f32],
}

impl<'a> VisualWidget<'a> {
    fn new(levels: &'a [f32]) -> Self {
        Self { levels }
    }
}

impl Widget for VisualWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.height == 0 {
            return;
        }
        let bottom = area.y + area.height - 1;
        for offset in 0..area.width {
            let Some(&level) = self.levels.get(offset as usize) else {
                break;
            };
            let eighths = (level.clamp(0.0, 1.0) * f32::from(area.height) * 8.0).round() as u16;
            let full = eighths / 8;
            let cap = eighths % 8;
            let x = area.x + offset;
            for i in 0..full {
                buf.set_string(x, bottom - i, FULL, Style::default());
            }
            if cap > 0 {
                buf.set_string(x, bottom - full, CAPS[cap as usize], Style::default());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Visual, VisualWidget};
    use crate::dsp::VisualMode;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::Widget;

    fn render(levels: &[f32], width: u16, height: u16) -> Buffer {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        VisualWidget::new(levels).render(area, &mut buf);
        buf
    }

    fn title_row(mode: VisualMode, mic_error: bool) -> String {
        let width = 40;
        let area = Rect::new(0, 0, width, 3);
        let mut buf = Buffer::empty(area);
        Visual::new(&[], mode, mic_error).render(area, &mut buf);
        (0..width)
            .map(|x| buf.cell((x, 0)).unwrap().symbol().to_string())
            .collect()
    }

    fn expected_row(title: &str) -> String {
        let width = 40usize;
        let dashes = width - 2 - title.chars().count();
        format!("┌{title}{}┐", "─".repeat(dashes))
    }

    #[test]
    fn spectrum_title() {
        assert_eq!(
            title_row(VisualMode::Spectrum, false),
            expected_row(" Spectrum ")
        );
    }

    #[test]
    fn spectrum_mic_error_title() {
        assert_eq!(
            title_row(VisualMode::Spectrum, true),
            expected_row(" Spectrum (mic error) ")
        );
    }

    #[test]
    fn amplitude_title() {
        assert_eq!(
            title_row(VisualMode::Amplitude, false),
            expected_row(" Amplitude ")
        );
    }

    #[test]
    fn amplitude_mic_error_title() {
        assert_eq!(
            title_row(VisualMode::Amplitude, true),
            expected_row(" Amplitude (mic error) ")
        );
    }

    #[test]
    fn all_zero_levels_render_blank() {
        let buf = render(&[0.0, 0.0, 0.0], 3, 2);
        assert_eq!(buf, Buffer::with_lines(["   ", "   "]));
    }

    #[test]
    fn all_one_levels_render_full_columns() {
        let buf = render(&[1.0, 1.0, 1.0], 3, 2);
        assert_eq!(buf, Buffer::with_lines(["███", "███"]));
    }

    #[test]
    fn every_eighth_cap_renders_its_glyph() {
        let levels: Vec<f32> = (1..8).map(|k| k as f32 / 8.0).collect();
        let buf = render(&levels, 7, 1);
        assert_eq!(buf, Buffer::with_lines(["▁▂▃▄▅▆▇"]));
    }

    #[test]
    fn fractional_levels_render_exact_caps() {
        let levels = [
            1.0 / 16.0,
            4.0 / 16.0,
            7.0 / 16.0,
            9.0 / 16.0,
            12.0 / 16.0,
            15.0 / 16.0,
        ];
        let buf = render(&levels, 6, 2);
        assert_eq!(buf, Buffer::with_lines(["   ▁▄▇", "▁▄▇███"]));
    }

    #[test]
    fn more_levels_than_columns_are_truncated() {
        let buf = render(&[1.0, 1.0, 1.0, 1.0], 2, 1);
        assert_eq!(buf, Buffer::with_lines(["██"]));
    }

    #[test]
    fn fewer_levels_leave_remaining_columns_blank() {
        let buf = render(&[1.0, 1.0], 4, 1);
        assert_eq!(buf, Buffer::with_lines(["██  "]));
    }

    #[test]
    fn levels_are_clamped() {
        let buf = render(&[-0.5, 2.0], 2, 1);
        assert_eq!(buf, Buffer::with_lines([" █"]));
    }

    #[test]
    fn single_cell_height_renders_empty_fractional_and_full() {
        let buf = render(&[0.0, 0.5, 1.0], 3, 1);
        assert_eq!(buf, Buffer::with_lines([" ▄█"]));
    }

    #[test]
    fn zero_dimension_area_does_not_panic() {
        render(&[1.0], 0, 0);
        render(&[1.0], 0, 3);
        render(&[1.0], 3, 0);
    }
}
