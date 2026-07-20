use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Padding, Paragraph, Widget};

use super::layout::PlaybackView;
use super::single_line;
use crate::audio::playback::RenderMode;
use crate::dsp::VisualMode;

pub struct Settings<'a> {
    device: &'a str,
    mode: VisualMode,
    playback: Option<PlaybackView<'a>>,
    aec: bool,
    in_call: bool,
}

impl<'a> Settings<'a> {
    pub fn new(
        device: &'a str,
        mode: VisualMode,
        playback: Option<PlaybackView<'a>>,
        aec: bool,
        in_call: bool,
    ) -> Self {
        Self {
            device,
            mode,
            playback,
            aec,
            in_call,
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
        let text = match self.playback {
            Some(playback) => {
                let file_line = if playback.voices.len() > 1 {
                    format!("files: {}", playback.voices.len())
                } else {
                    format!("file: {}", single_line(playback.file_name))
                };
                let base = format!(
                    "input: {}\noutput: {}\n{}\n[v] visual: {}\n[e] aec: {}",
                    single_line(self.device),
                    single_line(playback.output_device),
                    file_line,
                    visual,
                    aec
                );
                if playback.voices.is_empty() && !self.in_call {
                    base
                } else {
                    let render = match playback.mode {
                        RenderMode::Spatial => "spatial",
                        RenderMode::Centred => "centred",
                        RenderMode::Dry => "dry",
                    };
                    format!("{base}\n[s] render: {render}")
                }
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
    use super::{PlaybackView, Settings};
    use crate::audio::playback::{PlaybackState, RenderMode};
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

    fn bottom_border(width: usize) -> String {
        format!("└{}┘", "─".repeat(width - 2))
    }

    fn view<'a>(output_device: &'a str, file_name: &'a str) -> PlaybackView<'a> {
        PlaybackView {
            state: PlaybackState::Ready,
            output_device,
            file_name,
            output_levels: &[],
            voices: &[],
            mode: RenderMode::Spatial,
            seat_labels: &[],
        }
    }

    fn view_with<'a>(
        output_device: &'a str,
        file_name: &'a str,
        voices: &'a [String],
    ) -> PlaybackView<'a> {
        PlaybackView {
            state: PlaybackState::Ready,
            output_device,
            file_name,
            output_levels: &[],
            voices,
            mode: RenderMode::Spatial,
            seat_labels: &[],
        }
    }

    fn view_render(voices: &[String], mode: RenderMode) -> PlaybackView<'_> {
        PlaybackView {
            state: PlaybackState::Ready,
            output_device: "Speakers",
            file_name: "alice.wav",
            output_levels: &[],
            voices,
            mode,
            seat_labels: &[],
        }
    }

    fn stems(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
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
        Settings::new("Test Microphone", VisualMode::Amplitude, None, false, false)
            .render(area, &mut buf);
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
            false,
            false,
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 1), "│ input: Mic                 │");
        assert_eq!(row(&buf, 2), "│ output: Speakers           │");
        assert_eq!(row(&buf, 3), "│ file: song.wav             │");
        assert_eq!(row(&buf, 4), "│ [v] visual: spectrum       │");
    }

    #[test]
    fn newline_in_basename_does_not_displace_rows() {
        let area = Rect::new(0, 0, 30, 6);
        let mut buf = Buffer::empty(area);
        Settings::new(
            "Mic",
            VisualMode::Spectrum,
            Some(view("Speakers", "a\nb.wav")),
            false,
            false,
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 3), content_row("file: a\u{fffd}b.wav"));
        assert_eq!(row(&buf, 4), content_row("[v] visual: spectrum"));
        assert_eq!(row(&buf, 5), bottom_border(30));
    }

    #[test]
    fn control_chars_in_metadata_normalised_and_stay_single_line() {
        let area = Rect::new(0, 0, 30, 6);
        let mut buf = Buffer::empty(area);
        Settings::new(
            "Mi\rc",
            VisualMode::Spectrum,
            Some(view("Spea\tkers", "so\u{1b}ng.wav")),
            false,
            false,
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 1), content_row("input: Mi\u{fffd}c"));
        assert_eq!(row(&buf, 2), content_row("output: Spea\u{fffd}kers"));
        assert_eq!(row(&buf, 3), content_row("file: so\u{fffd}ng.wav"));
        assert_eq!(row(&buf, 4), content_row("[v] visual: spectrum"));
        assert_eq!(row(&buf, 5), bottom_border(30));
    }

    #[test]
    fn aec_line_renders_in_the_mic_only_branch() {
        let area = Rect::new(0, 0, 30, 6);
        let mut buf = Buffer::empty(area);
        Settings::new("Mic", VisualMode::Spectrum, None, false, false).render(area, &mut buf);
        assert_eq!(row(&buf, 3), content_row("[e] aec: off"));
    }

    #[test]
    fn aec_line_renders_in_the_playback_branch() {
        let area = Rect::new(0, 0, 30, 8);
        let mut buf = Buffer::empty(area);
        Settings::new(
            "Mic",
            VisualMode::Spectrum,
            Some(view("Speakers", "song.wav")),
            false,
            false,
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 4), content_row("[v] visual: spectrum"));
        assert_eq!(row(&buf, 5), content_row("[e] aec: off"));
    }

    #[test]
    fn aec_line_renders_on_when_enabled() {
        let area = Rect::new(0, 0, 30, 6);
        let mut buf = Buffer::empty(area);
        Settings::new("Mic", VisualMode::Spectrum, None, true, false).render(area, &mut buf);
        assert_eq!(row(&buf, 3), content_row("[e] aec: on"));
    }

    #[test]
    fn single_voice_keeps_the_file_line() {
        let area = Rect::new(0, 0, 30, 6);
        let mut buf = Buffer::empty(area);
        let voices = stems(&["alice"]);
        Settings::new(
            "Mic",
            VisualMode::Spectrum,
            Some(view_with("Speakers", "alice.wav", &voices)),
            false,
            false,
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 3), content_row("file: alice.wav"));
    }

    #[test]
    fn multiple_voices_show_the_files_count_without_a_file_line() {
        let area = Rect::new(0, 0, 30, 6);
        let mut buf = Buffer::empty(area);
        let voices = stems(&["a", "b", "c"]);
        Settings::new(
            "Mic",
            VisualMode::Spectrum,
            Some(view_with("Speakers", "a.wav", &voices)),
            false,
            false,
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 3), content_row("files: 3"));
        let rendered: Vec<String> = (0..6).map(|y| row(&buf, y)).collect();
        assert!(
            rendered.iter().all(|line| !line.contains("file: ")),
            "no singular file: line with multiple voices"
        );
    }

    #[test]
    fn lone_stereo_keeps_the_file_line() {
        let area = Rect::new(0, 0, 30, 6);
        let mut buf = Buffer::empty(area);
        Settings::new(
            "Mic",
            VisualMode::Spectrum,
            Some(view("Speakers", "music.wav")),
            false,
            false,
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 3), content_row("file: music.wav"));
    }

    #[test]
    fn long_basename_clips_on_one_line_without_wrapping() {
        let area = Rect::new(0, 0, 30, 6);
        let mut buf = Buffer::empty(area);
        Settings::new(
            "Mic",
            VisualMode::Spectrum,
            Some(view("Speakers", "an-extremely-long-file-name.wav")),
            false,
            false,
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 3), "│ file: an-extremely-long-fi │");
        assert_eq!(row(&buf, 4), "│ [v] visual: spectrum       │");
    }

    #[test]
    fn voice_mix_shows_the_render_line_after_aec() {
        let area = Rect::new(0, 0, 30, 8);
        let mut buf = Buffer::empty(area);
        let voices = stems(&["alice", "bob"]);
        Settings::new(
            "Mic",
            VisualMode::Spectrum,
            Some(view_render(&voices, RenderMode::Spatial)),
            false,
            false,
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 5), content_row("[e] aec: off"));
        assert_eq!(row(&buf, 6), content_row("[s] render: spatial"));
    }

    #[test]
    fn render_line_reflects_the_cycled_mode() {
        for (mode, label) in [(RenderMode::Centred, "centred"), (RenderMode::Dry, "dry")] {
            let area = Rect::new(0, 0, 30, 8);
            let mut buf = Buffer::empty(area);
            let voices = stems(&["alice", "bob"]);
            Settings::new(
                "Mic",
                VisualMode::Spectrum,
                Some(view_render(&voices, mode)),
                false,
                false,
            )
            .render(area, &mut buf);
            assert_eq!(row(&buf, 6), content_row(&format!("[s] render: {label}")));
        }
    }

    #[test]
    fn a_call_shows_the_render_line_with_no_voices() {
        let area = Rect::new(0, 0, 30, 8);
        let mut buf = Buffer::empty(area);
        Settings::new(
            "Mic",
            VisualMode::Spectrum,
            Some(view_render(&[], RenderMode::Centred)),
            false,
            true,
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 6), content_row("[s] render: centred"));
    }

    #[test]
    fn lone_stereo_has_no_render_line() {
        let area = Rect::new(0, 0, 30, 8);
        let mut buf = Buffer::empty(area);
        Settings::new(
            "Mic",
            VisualMode::Spectrum,
            Some(view("Speakers", "music.wav")),
            false,
            false,
        )
        .render(area, &mut buf);
        assert_eq!(row(&buf, 5), content_row("[e] aec: off"));
        assert!(
            !(0..8).any(|y| row(&buf, y).contains("render")),
            "a lone-stereo view must have no [s] render line"
        );
    }

    #[test]
    fn mic_only_has_no_render_line() {
        let area = Rect::new(0, 0, 30, 8);
        let mut buf = Buffer::empty(area);
        Settings::new("Mic", VisualMode::Spectrum, None, false, false).render(area, &mut buf);
        assert!(
            !(0..8).any(|y| row(&buf, y).contains("render")),
            "a mic-only view must have no [s] render line"
        );
    }
}
