use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Padding, Paragraph, Widget};

use super::layout::PlaybackView;
use crate::dsp::VisualMode;

pub struct Settings<'a> {
    device: &'a str,
    mode: VisualMode,
    playback: Option<PlaybackView<'a>>,
}

impl<'a> Settings<'a> {
    pub fn new(device: &'a str, mode: VisualMode, playback: Option<PlaybackView<'a>>) -> Self {
        Self {
            device,
            mode,
            playback,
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
        let text = match self.playback {
            Some(playback) => format!(
                "input: {}\noutput: {}\nfile: {}\n[v] visual: {}",
                self.device, playback.output_device, playback.file_name, visual
            ),
            None => format!("device: {}\n[v] visual: {}", self.device, visual),
        };
        Paragraph::new(text).block(block).render(area, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::{PlaybackView, Settings};
    use crate::audio::playback::PlaybackState;
    use crate::dsp::VisualMode;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::Widget;

    fn row(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    fn view<'a>(output_device: &'a str, file_name: &'a str) -> PlaybackView<'a> {
        PlaybackView {
            state: PlaybackState::Ready,
            output_device,
            file_name,
            output_levels: &[],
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
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 1), "│ device: Extremely Long Mic │");
        assert_eq!(row(&buf, 2), "│ [v] visual: spectrum       │");
    }

    #[test]
    fn amplitude_mode_shows_amplitude_visual_line() {
        let area = Rect::new(0, 0, 30, 5);
        let mut buf = Buffer::empty(area);
        Settings::new("Test Microphone", VisualMode::Amplitude, None).render(area, &mut buf);
        assert_eq!(row(&buf, 2), "│ [v] visual: amplitude      │");
    }

    #[test]
    fn playback_mode_labels_input_output_file_and_visual() {
        let area = Rect::new(0, 0, 30, 6);
        let mut buf = Buffer::empty(area);
        Settings::new(
            "Mic",
            VisualMode::Spectrum,
            Some(view("Speakers", "song.wav")),
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 1), "│ input: Mic                 │");
        assert_eq!(row(&buf, 2), "│ output: Speakers           │");
        assert_eq!(row(&buf, 3), "│ file: song.wav             │");
        assert_eq!(row(&buf, 4), "│ [v] visual: spectrum       │");
    }

    #[test]
    fn long_basename_clips_on_one_line_without_wrapping() {
        let area = Rect::new(0, 0, 30, 6);
        let mut buf = Buffer::empty(area);
        Settings::new(
            "Mic",
            VisualMode::Spectrum,
            Some(view("Speakers", "an-extremely-long-file-name.wav")),
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 3), "│ file: an-extremely-long-fi │");
        assert_eq!(row(&buf, 4), "│ [v] visual: spectrum       │");
    }
}
