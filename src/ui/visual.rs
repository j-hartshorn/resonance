use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Widget};

use super::theme::TIDE;
use crate::dsp::VisualMode;

const FULL: &str = "█";
const CAPS: [&str; 8] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇"];

pub struct Visual<'a> {
    input: &'a [f32],
    output: Option<&'a [f32]>,
    mode: VisualMode,
    mic_error: bool,
    output_error: bool,
}

impl<'a> Visual<'a> {
    pub fn new(
        input: &'a [f32],
        output: Option<&'a [f32]>,
        mode: VisualMode,
        mic_error: bool,
        output_error: bool,
    ) -> Self {
        Self {
            input,
            output,
            mode,
            mic_error,
            output_error,
        }
    }
}

impl Widget for Visual<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let content = super::layout::visual_content(area);
        let name = match self.mode {
            VisualMode::Spectrum => "Spectrum",
            VisualMode::Amplitude => "Amplitude",
        };
        let suffix = match (self.mic_error, self.output_error) {
            (false, false) => "",
            (true, false) => " (mic error)",
            (false, true) => " (output error)",
            (true, true) => " (mic error, output error)",
        };
        let title = format!(" {name}{suffix} ");
        let mut block = Block::bordered().title(title);
        if self.output.is_some() {
            block = block.title_bottom(legend());
        }
        block.render(area, buf);
        VisualWidget::new(self.input, self.output).render(content, buf);
    }
}

fn legend() -> Line<'static> {
    Line::from(vec![
        Span::raw(" "),
        Span::styled("input", Style::default().fg(TIDE.input)),
        Span::raw(" / "),
        Span::styled("output", Style::default().fg(TIDE.output)),
        Span::raw(" "),
    ])
}

struct VisualWidget<'a> {
    input: &'a [f32],
    output: Option<&'a [f32]>,
}

impl<'a> VisualWidget<'a> {
    fn new(input: &'a [f32], output: Option<&'a [f32]>) -> Self {
        Self { input, output }
    }

    fn cell_style(
        &self,
        input_eighths: u16,
        output_eighths: u16,
        cell: u16,
        fill_background: bool,
    ) -> Style {
        if self.output.is_none() {
            return Style::default();
        }
        let base = cell * 8;
        let color = match (input_eighths > base, output_eighths > base) {
            (true, true) => TIDE.combined,
            (false, true) => TIDE.output,
            _ => TIDE.input,
        };
        let style = Style::default().fg(color);
        if fill_background {
            style.bg(color)
        } else {
            style
        }
    }
}

fn eighths(levels: &[f32], offset: u16, height: u16) -> u16 {
    match levels.get(offset as usize) {
        Some(&level) => (level.clamp(0.0, 1.0) * f32::from(height) * 8.0).round() as u16,
        None => 0,
    }
}

impl Widget for VisualWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.height == 0 {
            return;
        }
        let bottom = area.y + area.height - 1;
        for offset in 0..area.width {
            let input_eighths = eighths(self.input, offset, area.height);
            let output_eighths = self
                .output
                .map_or(0, |output| eighths(output, offset, area.height));
            let extent = input_eighths.max(output_eighths);
            let full = extent / 8;
            let cap = extent % 8;
            let x = area.x + offset;
            for cell in 0..full {
                let style = self.cell_style(input_eighths, output_eighths, cell, true);
                buf.set_string(x, bottom - cell, FULL, style);
            }
            if cap > 0 {
                let style = self.cell_style(input_eighths, output_eighths, full, false);
                buf.set_string(x, bottom - full, CAPS[cap as usize], style);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{TIDE, Visual, VisualWidget};
    use crate::dsp::VisualMode;
    use ratatui::buffer::{Buffer, Cell};
    use ratatui::layout::Rect;
    use ratatui::style::Color;
    use ratatui::widgets::Widget;

    fn render(levels: &[f32], width: u16, height: u16) -> Buffer {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        VisualWidget::new(levels, None).render(area, &mut buf);
        buf
    }

    fn overlay(input: &[f32], output: &[f32], width: u16, height: u16) -> Buffer {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        VisualWidget::new(input, Some(output)).render(area, &mut buf);
        buf
    }

    fn sym(buf: &Buffer, x: u16, y: u16) -> String {
        buf.cell((x, y)).unwrap().symbol().to_string()
    }

    fn fg(buf: &Buffer, x: u16, y: u16) -> Color {
        buf.cell((x, y)).unwrap().fg
    }

    fn bg(buf: &Buffer, x: u16, y: u16) -> Color {
        buf.cell((x, y)).unwrap().bg
    }

    fn title_row(mode: VisualMode, mic_error: bool) -> String {
        let width = 40;
        let area = Rect::new(0, 0, width, 3);
        let mut buf = Buffer::empty(area);
        Visual::new(&[], None, mode, mic_error, false).render(area, &mut buf);
        (0..width)
            .map(|x| buf.cell((x, 0)).unwrap().symbol().to_string())
            .collect()
    }

    fn overlay_title_row(mode: VisualMode, mic_error: bool, output_error: bool) -> String {
        let width = 40;
        let area = Rect::new(0, 0, width, 3);
        let mut buf = Buffer::empty(area);
        Visual::new(&[], Some(&[]), mode, mic_error, output_error).render(area, &mut buf);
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
    fn overlay_no_error_title() {
        assert_eq!(
            overlay_title_row(VisualMode::Spectrum, false, false),
            expected_row(" Spectrum ")
        );
        assert_eq!(
            overlay_title_row(VisualMode::Amplitude, false, false),
            expected_row(" Amplitude ")
        );
    }

    #[test]
    fn overlay_mic_error_title() {
        assert_eq!(
            overlay_title_row(VisualMode::Spectrum, true, false),
            expected_row(" Spectrum (mic error) ")
        );
        assert_eq!(
            overlay_title_row(VisualMode::Amplitude, true, false),
            expected_row(" Amplitude (mic error) ")
        );
    }

    #[test]
    fn overlay_output_error_title() {
        assert_eq!(
            overlay_title_row(VisualMode::Spectrum, false, true),
            expected_row(" Spectrum (output error) ")
        );
        assert_eq!(
            overlay_title_row(VisualMode::Amplitude, false, true),
            expected_row(" Amplitude (output error) ")
        );
    }

    #[test]
    fn overlay_both_errors_title() {
        assert_eq!(
            overlay_title_row(VisualMode::Spectrum, true, true),
            expected_row(" Spectrum (mic error, output error) ")
        );
        assert_eq!(
            overlay_title_row(VisualMode::Amplitude, true, true),
            expected_row(" Amplitude (mic error, output error) ")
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

    #[test]
    fn mic_only_cells_use_default_style() {
        let buf = render(&[1.0], 1, 1);
        assert_eq!(sym(&buf, 0, 0), "█");
        assert_eq!(fg(&buf, 0, 0), Color::Reset);
    }

    #[test]
    fn overlay_input_only_cells_use_input_colour() {
        let buf = overlay(&[1.0], &[0.0], 1, 2);
        assert_eq!(sym(&buf, 0, 1), "█");
        assert_eq!(sym(&buf, 0, 0), "█");
        assert_eq!(fg(&buf, 0, 1), TIDE.input);
        assert_eq!(fg(&buf, 0, 0), TIDE.input);
    }

    #[test]
    fn overlay_full_cells_fill_their_background_but_caps_do_not() {
        let buf = overlay(&[0.75], &[0.0], 1, 2);
        assert_eq!(sym(&buf, 0, 1), "█");
        assert_eq!(bg(&buf, 0, 1), TIDE.input);
        assert_eq!(sym(&buf, 0, 0), "▄");
        assert_eq!(bg(&buf, 0, 0), Color::Reset);
    }

    #[test]
    fn overlay_output_only_cells_use_output_colour() {
        let buf = overlay(&[0.0], &[1.0], 1, 2);
        assert_eq!(fg(&buf, 0, 1), TIDE.output);
        assert_eq!(fg(&buf, 0, 0), TIDE.output);
    }

    #[test]
    fn overlay_shared_cells_use_combined_colour() {
        let buf = overlay(&[1.0], &[1.0], 1, 2);
        assert_eq!(fg(&buf, 0, 1), TIDE.combined);
        assert_eq!(fg(&buf, 0, 0), TIDE.combined);
    }

    #[test]
    fn overlay_output_taller_uses_output_colour_above_input() {
        let buf = overlay(&[0.5], &[0.75], 1, 2);
        assert_eq!(sym(&buf, 0, 1), "█");
        assert_eq!(fg(&buf, 0, 1), TIDE.combined);
        assert_eq!(sym(&buf, 0, 0), "▄");
        assert_eq!(fg(&buf, 0, 0), TIDE.output);
    }

    #[test]
    fn overlay_transition_cell_combined_wins_when_both_touch() {
        let buf = overlay(&[0.75], &[0.625], 1, 2);
        assert_eq!(sym(&buf, 0, 1), "█");
        assert_eq!(fg(&buf, 0, 1), TIDE.combined);
        assert_eq!(sym(&buf, 0, 0), "▄");
        assert_eq!(fg(&buf, 0, 0), TIDE.combined);
    }

    #[test]
    fn overlay_transition_cell_is_input_only_when_output_stops_below() {
        let buf = overlay(&[0.75], &[0.5], 1, 2);
        assert_eq!(fg(&buf, 0, 1), TIDE.combined);
        assert_eq!(sym(&buf, 0, 0), "▄");
        assert_eq!(fg(&buf, 0, 0), TIDE.input);
    }

    #[test]
    fn overlay_clamps_both_sources() {
        let buf = overlay(&[2.0, -1.0], &[-1.0, 2.0], 2, 1);
        assert_eq!(sym(&buf, 0, 0), "█");
        assert_eq!(fg(&buf, 0, 0), TIDE.input);
        assert_eq!(sym(&buf, 1, 0), "█");
        assert_eq!(fg(&buf, 1, 0), TIDE.output);
    }

    #[test]
    fn overlay_zero_output_uses_input_and_missing_input_uses_output() {
        let buf = overlay(&[1.0], &[0.0, 1.0], 2, 1);
        assert_eq!(fg(&buf, 0, 0), TIDE.input);
        assert_eq!(fg(&buf, 1, 0), TIDE.output);
    }

    #[test]
    fn overlay_short_output_shares_first_cell_and_falls_back_on_missing_cell() {
        let buf = overlay(&[1.0, 1.0], &[1.0], 2, 1);
        assert_eq!(sym(&buf, 0, 0), "█");
        assert_eq!(fg(&buf, 0, 0), TIDE.combined);
        assert_eq!(sym(&buf, 1, 0), "█");
        assert_eq!(fg(&buf, 1, 0), TIDE.input);
    }

    #[test]
    fn overlay_truncates_to_area_width() {
        let buf = overlay(&[1.0, 1.0, 1.0], &[1.0, 1.0, 1.0], 2, 1);
        assert_eq!(buf.area.width, 2);
        assert_eq!(fg(&buf, 0, 0), TIDE.combined);
        assert_eq!(fg(&buf, 1, 0), TIDE.combined);
    }

    fn overlay_visual(width: u16, height: u16) -> Buffer {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        Visual::new(&[], Some(&[]), VisualMode::Spectrum, false, false).render(area, &mut buf);
        buf
    }

    #[test]
    fn overlay_keeps_top_title_and_adds_legend() {
        let buf = overlay_visual(30, 3);
        let top: String = (0..30).map(|x| sym(&buf, x, 0)).collect();
        assert_eq!(top, format!("┌ Spectrum {}┐", "─".repeat(30 - 2 - 10)));
        let bottom: String = (0..30).map(|x| sym(&buf, x, 2)).collect();
        assert_eq!(
            bottom,
            format!("└ input / output {}┘", "─".repeat(30 - 2 - 16))
        );
    }

    #[test]
    fn overlay_legend_words_use_source_colours() {
        let buf = overlay_visual(30, 3);
        for x in 2..=6 {
            assert_eq!(fg(&buf, x, 2), TIDE.input);
        }
        for x in 10..=15 {
            assert_eq!(fg(&buf, x, 2), TIDE.output);
        }
        assert_eq!(fg(&buf, 8, 2), Color::Reset);
    }

    #[test]
    fn overlay_narrow_areas_clip_legend_without_overflow() {
        let mut saw_input = false;
        let mut saw_output = false;
        for width in 1..=17u16 {
            for height in 1..=3u16 {
                let outer = Rect::new(0, 0, width + 2, height + 2);
                let inner = Rect::new(1, 1, width, height);
                let mut buf = Buffer::empty(outer);
                Visual::new(&[], Some(&[]), VisualMode::Spectrum, false, false)
                    .render(inner, &mut buf);

                for y in 0..outer.height {
                    for x in 0..outer.width {
                        let inside = (inner.x..inner.right()).contains(&x)
                            && (inner.y..inner.bottom()).contains(&y);
                        if !inside {
                            assert_eq!(
                                buf.cell((x, y)),
                                Some(&Cell::EMPTY),
                                "wrote outside area at {width}x{height} cell ({x},{y})"
                            );
                        }
                    }
                }

                let bottom = inner.bottom() - 1;
                let mut input_chars = String::new();
                let mut output_chars = String::new();
                for x in inner.x..inner.right() {
                    let cell = buf.cell((x, bottom)).unwrap();
                    if cell.fg == TIDE.input {
                        input_chars.push_str(cell.symbol());
                    } else if cell.fg == TIDE.output {
                        output_chars.push_str(cell.symbol());
                    }
                }
                assert!(
                    "input".starts_with(&input_chars),
                    "input legend garbled to {input_chars:?} at {width}x{height}"
                );
                assert!(
                    "output".starts_with(&output_chars),
                    "output legend garbled to {output_chars:?} at {width}x{height}"
                );
                saw_input |= !input_chars.is_empty();
                saw_output |= !output_chars.is_empty();
            }
        }
        assert!(
            saw_input && saw_output,
            "narrow sweep never rendered a coloured legend word"
        );
    }
}
