use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::widgets::Paragraph;

use super::input_panel::Input;
use super::menu::Call;
use super::room::Room;
use super::settings::Settings;

const MIN_WIDTH: u16 = 80;
const MIN_HEIGHT: u16 = 24;
const TOO_SMALL: &str = "terminal too small (min 80×24)";

pub fn render(frame: &mut Frame, levels: &[f32]) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        let line = Rect::new(area.x, area.y + area.height / 2, area.width, 1);
        frame.render_widget(Paragraph::new(TOO_SMALL).centered(), line);
        return;
    }

    let [top, bottom] =
        Layout::vertical([Constraint::Percentage(70), Constraint::Percentage(30)]).areas(area);
    let [room, call] =
        Layout::horizontal([Constraint::Percentage(67), Constraint::Percentage(33)]).areas(top);
    let [settings, input] =
        Layout::horizontal([Constraint::Percentage(67), Constraint::Percentage(33)]).areas(bottom);

    frame.render_widget(Room, room);
    frame.render_widget(Call, call);
    frame.render_widget(Settings, settings);
    frame.render_widget(Input::new(levels), input);
}

#[cfg(test)]
mod tests {
    use super::render;
    use crate::app::App;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn draw(width: u16, height: u16) -> Terminal<TestBackend> {
        let app = App::new();
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| render(frame, app.levels())).unwrap();
        terminal
    }

    #[test]
    fn full_layout() {
        insta::assert_snapshot!(draw(100, 30).backend());
    }

    #[test]
    fn minimum_size_layout() {
        insta::assert_snapshot!(draw(80, 24).backend());
    }

    #[test]
    fn too_small_width() {
        insta::assert_snapshot!(draw(79, 24).backend());
    }

    #[test]
    fn too_small_height() {
        insta::assert_snapshot!(draw(80, 23).backend());
    }

    #[test]
    fn zero_size_does_not_panic() {
        draw(0, 0);
    }
}
