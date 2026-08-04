use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Padding, Paragraph, Widget};

use super::layout::OutputView;
use super::single_line;
use crate::audio::playback::RenderMode;
use crate::dsp::VisualMode;

pub struct Settings<'a> {
    device: &'a str,
    mode: VisualMode,
    output: Option<OutputView<'a>>,
    aec: bool,
}

impl<'a> Settings<'a> {
    pub fn new(
        device: &'a str,
        mode: VisualMode,
        output: Option<OutputView<'a>>,
        aec: bool,
    ) -> Self {
        Self {
            device,
            mode,
            output,
            aec,
        }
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
        let aec = if self.aec { "on" } else { "off" };
        let text = match self.output {
            Some(output) => {
                let render = match output.mode {
                    RenderMode::Spatial => "spatial",
                    RenderMode::Centred => "centred",
                    RenderMode::Dry => "dry",
                };
                format!(
                    "input: {}\noutput: {}\n[v] visual: {}\n[e] aec: {}\n[s] render: {render}",
                    single_line(self.device),
                    single_line(output.output_device),
                    visual,
                    aec
                )
            }
            None => format!(
                "device: {}\n[v] visual: {}\n[e] aec: {}",
                single_line(self.device),
                visual,
                aec
            ),
        };
        Paragraph::new(text).block(block).render(area, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::{OutputView, Settings};
    use crate::audio::playback::RenderMode;
    use crate::dsp::VisualMode;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::Widget;

    fn row(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    fn content_row(text: &str) -> String {
        format!("│ {text:<26} │")
    }

    fn view(output_device: &str, mode: RenderMode) -> OutputView<'_> {
        OutputView {
            output_device,
            levels: &[],
            mode,
            error: false,
        }
    }

    #[test]
    fn long_device_label_clips_on_one_line_without_wrapping() {
        let area = Rect::new(0, 0, 30, 5);
        let mut buf = Buffer::empty(area);
        Settings::new(
            "Extremely Long Microphone Device Label",
            VisualMode::Spectrum,
            None,
            false,
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 1), "│ device: Extremely Long Mic │");
        assert_eq!(row(&buf, 2), "│ [v] visual: spectrum       │");
    }

    #[test]
    fn amplitude_mode_shows_amplitude_visual_line() {
        let area = Rect::new(0, 0, 30, 5);
        let mut buf = Buffer::empty(area);
        Settings::new("Test Microphone", VisualMode::Amplitude, None, false).render(area, &mut buf);
        assert_eq!(row(&buf, 2), "│ [v] visual: amplitude      │");
    }

    #[test]
    fn output_mode_has_no_file_row_and_includes_render_mode() {
        let area = Rect::new(0, 0, 30, 8);
        let mut buf = Buffer::empty(area);
        Settings::new(
            "Mic",
            VisualMode::Spectrum,
            Some(view("Speakers", RenderMode::Spatial)),
            false,
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 1), content_row("input: Mic"));
        assert_eq!(row(&buf, 2), content_row("output: Speakers"));
        assert_eq!(row(&buf, 3), content_row("[v] visual: spectrum"));
        assert_eq!(row(&buf, 4), content_row("[e] aec: off"));
        assert_eq!(row(&buf, 5), content_row("[s] render: spatial"));
    }

    #[test]
    fn control_chars_in_device_labels_stay_on_their_rows() {
        let area = Rect::new(0, 0, 30, 8);
        let mut buf = Buffer::empty(area);
        Settings::new(
            "Mi\rc",
            VisualMode::Spectrum,
            Some(view("Spea\tkers", RenderMode::Spatial)),
            false,
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 1), content_row("input: Mi\u{fffd}c"));
        assert_eq!(row(&buf, 2), content_row("output: Spea\u{fffd}kers"));
        assert_eq!(row(&buf, 3), content_row("[v] visual: spectrum"));
    }

    #[test]
    fn aec_line_renders_in_the_mic_only_branch() {
        let area = Rect::new(0, 0, 30, 6);
        let mut buf = Buffer::empty(area);
        Settings::new("Mic", VisualMode::Spectrum, None, false).render(area, &mut buf);
        assert_eq!(row(&buf, 3), content_row("[e] aec: off"));
    }

    #[test]
    fn aec_line_renders_in_the_output_branch() {
        let area = Rect::new(0, 0, 30, 8);
        let mut buf = Buffer::empty(area);
        Settings::new(
            "Mic",
            VisualMode::Spectrum,
            Some(view("Speakers", RenderMode::Spatial)),
            false,
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 4), content_row("[e] aec: off"));
    }

    #[test]
    fn aec_line_renders_on_when_enabled() {
        let area = Rect::new(0, 0, 30, 6);
        let mut buf = Buffer::empty(area);
        Settings::new("Mic", VisualMode::Spectrum, None, true).render(area, &mut buf);
        assert_eq!(row(&buf, 3), content_row("[e] aec: on"));
    }

    #[test]
    fn render_line_reflects_the_cycled_mode() {
        for (mode, label) in [(RenderMode::Centred, "centred"), (RenderMode::Dry, "dry")] {
            let area = Rect::new(0, 0, 30, 8);
            let mut buf = Buffer::empty(area);
            Settings::new(
                "Mic",
                VisualMode::Spectrum,
                Some(view("Speakers", mode)),
                false,
            )
            .render(area, &mut buf);
            assert_eq!(row(&buf, 5), content_row(&format!("[s] render: {label}")));
        }
    }

    #[test]
    fn mic_only_has_no_render_line() {
        let area = Rect::new(0, 0, 30, 8);
        let mut buf = Buffer::empty(area);
        Settings::new("Mic", VisualMode::Spectrum, None, false).render(area, &mut buf);
        assert!(
            !(0..8).any(|y| row(&buf, y).contains("render")),
            "a mic-only view must have no [s] render line"
        );
    }
}
