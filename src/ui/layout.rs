use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::widgets::{Block, Paragraph};

use super::controls::Controls;
use super::participants::Participants;
use super::settings::Settings;
use super::spectrum::Spectrum;
use crate::tuning::SPECTRUM_CONTENT_CAP;

const MIN_WIDTH: u16 = 80;
const MIN_HEIGHT: u16 = 24;
const TOO_SMALL: &str = "terminal too small (min 80×24)";
const BORDERED_SPECTRUM_CAP: u16 = SPECTRUM_CONTENT_CAP as u16 + 2;

pub struct Panels {
    pub spectrum: Rect,
    pub participants: Rect,
    pub right: Rect,
}

fn is_wide(area: Rect) -> bool {
    2 * u32::from(area.width) > 3 * u32::from(area.height)
}

pub fn panels(area: Rect) -> Option<Panels> {
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        return None;
    }
    Some(if is_wide(area) {
        wide_panels(area)
    } else {
        stacked_panels(area)
    })
}

fn wide_panels(area: Rect) -> Panels {
    let [spectrum, participants, right] = Layout::horizontal([
        Constraint::Percentage(60),
        Constraint::Percentage(20),
        Constraint::Percentage(20),
    ])
    .areas(area);
    if spectrum.width < BORDERED_SPECTRUM_CAP {
        return Panels {
            spectrum,
            participants,
            right,
        };
    }
    let remainder = area.width - BORDERED_SPECTRUM_CAP;
    let participants_width = remainder.div_ceil(2);
    let spectrum = Rect::new(area.x, area.y, BORDERED_SPECTRUM_CAP, area.height);
    let participants = Rect::new(spectrum.right(), area.y, participants_width, area.height);
    let right = Rect::new(
        participants.right(),
        area.y,
        remainder - participants_width,
        area.height,
    );
    Panels {
        spectrum,
        participants,
        right,
    }
}

fn stacked_panels(area: Rect) -> Panels {
    let [spectrum, bottom] =
        Layout::vertical([Constraint::Percentage(70), Constraint::Percentage(30)]).areas(area);
    let participants_width = bottom.width.div_ceil(2);
    let participants = Rect::new(bottom.x, bottom.y, participants_width, bottom.height);
    let right = Rect::new(
        participants.right(),
        bottom.y,
        bottom.width - participants_width,
        bottom.height,
    );
    Panels {
        spectrum,
        participants,
        right,
    }
}

pub fn spectrum_content(panel: Rect) -> Rect {
    let inner = Block::bordered().inner(panel);
    let cap = SPECTRUM_CONTENT_CAP as u16;
    if inner.width <= cap {
        return inner;
    }
    let left = (inner.width - cap) / 2;
    Rect::new(inner.x + left, inner.y, cap, inner.height)
}

pub fn render(
    frame: &mut Frame,
    levels: &[f32],
    device: &str,
    mic_error: bool,
    show_settings: bool,
) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let Some(p) = panels(area) else {
        let line = Rect::new(area.x, area.y + area.height / 2, area.width, 1);
        frame.render_widget(Paragraph::new(TOO_SMALL).centered(), line);
        return;
    };

    frame.render_widget(Spectrum::new(levels, mic_error), p.spectrum);
    frame.render_widget(Participants, p.participants);
    if show_settings {
        frame.render_widget(Settings::new(device), p.right);
    } else {
        frame.render_widget(Controls, p.right);
    }
}

#[cfg(test)]
mod tests {
    use super::{is_wide, panels, render, spectrum_content};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::widgets::Block;

    fn draw(
        width: u16,
        height: u16,
        mic_error: bool,
        show_settings: bool,
    ) -> Terminal<TestBackend> {
        let levels: Vec<f32> = (0..900)
            .map(|i: usize| ((i * 37 + 13) % 100) as f32 / 99.0)
            .collect();
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| render(frame, &levels, "Test Microphone", mic_error, show_settings))
            .unwrap();
        terminal
    }

    #[test]
    fn boundary_ratio_switches_at_three_to_two() {
        assert!(!is_wide(Rect::new(0, 0, 81, 54)));
        assert!(is_wide(Rect::new(0, 0, 82, 54)));
    }

    #[test]
    fn maximum_rect_ratio_does_not_overflow_and_is_stacked() {
        assert!(!is_wide(Rect::MAX));
    }

    #[test]
    fn stacked_lower_row_splits_with_participants_taking_odd_cell() {
        let p = panels(Rect::new(0, 0, 81, 54)).unwrap();
        assert_eq!(p.spectrum.width, 81);
        assert_eq!(p.participants.width, 41);
        assert_eq!(p.right.width, 40);
    }

    #[test]
    fn wide_uses_percentages_below_cap() {
        let p = panels(Rect::new(0, 0, 1412, 24)).unwrap();
        assert_eq!(p.spectrum.width, 847);
        assert_eq!(p.participants.width, 283);
        assert_eq!(p.right.width, 282);
    }

    #[test]
    fn wide_caps_spectrum_and_splits_remainder() {
        let p = panels(Rect::new(0, 0, 1413, 24)).unwrap();
        assert_eq!(p.spectrum.width, 848);
        assert_eq!(p.participants.width, 283);
        assert_eq!(p.right.width, 282);
    }

    #[test]
    fn capped_odd_remainder_gives_extra_cell_to_participants() {
        let p = panels(Rect::new(0, 0, 1415, 24)).unwrap();
        assert_eq!(p.spectrum.width, 848);
        assert_eq!(p.participants.width, 284);
        assert_eq!(p.right.width, 283);
        assert_eq!(
            p.spectrum.width + p.participants.width + p.right.width,
            1415
        );
    }

    #[test]
    fn very_wide_stacked_spectrum_centres_capped_content() {
        let p = panels(Rect::new(0, 0, 849, 566)).unwrap();
        assert_eq!(p.spectrum.width, 849);
        assert_eq!(Block::bordered().inner(p.spectrum).width, 847);
        assert_eq!(spectrum_content(p.spectrum), Rect::new(1, 1, 846, 394));
    }

    #[test]
    fn wide_controls_layout() {
        insta::assert_snapshot!(draw(100, 30, false, false).backend());
    }

    #[test]
    fn stacked_controls_layout() {
        insta::assert_snapshot!(draw(81, 54, false, false).backend());
    }

    #[test]
    fn wide_controls_mic_error_layout() {
        insta::assert_snapshot!(draw(100, 30, true, false).backend());
    }

    #[test]
    fn minimum_controls_layout() {
        insta::assert_snapshot!(draw(80, 24, false, false).backend());
    }

    #[test]
    fn wide_settings_layout() {
        insta::assert_snapshot!(draw(100, 30, false, true).backend());
    }

    #[test]
    fn stacked_settings_layout() {
        insta::assert_snapshot!(draw(81, 54, false, true).backend());
    }

    #[test]
    fn too_small_width() {
        insta::assert_snapshot!(draw(79, 24, false, false).backend());
    }

    #[test]
    fn too_small_height() {
        insta::assert_snapshot!(draw(80, 23, false, false).backend());
    }

    #[test]
    fn zero_size_does_not_panic() {
        draw(0, 0, false, false);
    }
}
