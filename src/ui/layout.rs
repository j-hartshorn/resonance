use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::widgets::{Block, Paragraph};

use super::input_panel::Input;
use super::menu::Call;
use super::room::Room;
use super::settings::Settings;

const MIN_WIDTH: u16 = 80;
const MIN_HEIGHT: u16 = 24;
const TOO_SMALL: &str = "terminal too small (min 80×24)";

pub struct Panels {
    pub room: Rect,
    pub call: Rect,
    pub settings: Rect,
    pub input: Rect,
}

pub fn panels(area: Rect) -> Option<Panels> {
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        return None;
    }
    let [top, bottom] =
        Layout::vertical([Constraint::Percentage(70), Constraint::Percentage(30)]).areas(area);
    let [room, call] =
        Layout::horizontal([Constraint::Percentage(67), Constraint::Percentage(33)]).areas(top);
    let [settings, input] =
        Layout::horizontal([Constraint::Percentage(67), Constraint::Percentage(33)]).areas(bottom);
    Some(Panels {
        room,
        call,
        settings,
        input,
    })
}

pub fn input_inner(input: Rect) -> Rect {
    Block::bordered().inner(input)
}

pub fn render(frame: &mut Frame, levels: &[f32], device: &str, mic_error: bool) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let Some(p) = panels(area) else {
        let line = Rect::new(area.x, area.y + area.height / 2, area.width, 1);
        frame.render_widget(Paragraph::new(TOO_SMALL).centered(), line);
        return;
    };

    frame.render_widget(Room, p.room);
    frame.render_widget(Call, p.call);
    frame.render_widget(Settings::new(device), p.settings);
    frame.render_widget(Input::new(levels, mic_error), p.input);
}

#[cfg(test)]
mod tests {
    use super::render;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn draw(width: u16, height: u16, mic_error: bool) -> Terminal<TestBackend> {
        let levels: Vec<f32> = (0..24).map(|i| i as f32 / 23.0).collect();
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| render(frame, &levels, "Test Microphone", mic_error))
            .unwrap();
        terminal
    }

    #[test]
    fn full_layout() {
        insta::assert_snapshot!(draw(100, 30, false).backend());
    }

    #[test]
    fn full_layout_mic_error() {
        insta::assert_snapshot!(draw(100, 30, true).backend());
    }

    #[test]
    fn minimum_size_layout() {
        insta::assert_snapshot!(draw(80, 24, false).backend());
    }

    #[test]
    fn too_small_width() {
        insta::assert_snapshot!(draw(79, 24, false).backend());
    }

    #[test]
    fn too_small_height() {
        insta::assert_snapshot!(draw(80, 23, false).backend());
    }

    #[test]
    fn zero_size_does_not_panic() {
        draw(0, 0, false);
    }
}
