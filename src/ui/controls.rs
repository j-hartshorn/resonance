use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Padding, Paragraph, Widget};

use super::layout::{DirectState, DirectView};

pub struct Controls {
    direct: Option<DirectView>,
}

impl Controls {
    pub fn new(direct: Option<DirectView>) -> Self {
        Self { direct }
    }
}

impl Widget for Controls {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered()
            .title(" Controls ")
            .padding(Padding::horizontal(1));
        let text = match self.direct {
            Some(direct) if direct.state == DirectState::SecurelyConnected => {
                let mute = if direct.self_muted { "unmute" } else { "mute" };
                format!(
                    "[l] link unavailable\n[j] join unavailable\nCalls support 2 people.\n[m] {mute}\n[,] settings\n[q] quit"
                )
            }
            Some(direct) => {
                let mute = if direct.self_muted { "unmute" } else { "mute" };
                format!("[l] link\n[j] join\n[m] {mute}\n[,] settings\n[q] quit")
            }
            None => "[,] settings\n[q] quit".to_string(),
        };
        Paragraph::new(text).block(block).render(area, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::{Controls, DirectState, DirectView};
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::Widget;

    fn line(buf: &Buffer, y: u16) -> String {
        let width = buf.area.width;
        (2..width - 2)
            .map(|x| buf[(x, y)].symbol())
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    fn view(state: DirectState, self_muted: bool) -> DirectView {
        DirectView {
            state,
            message: None,
            peer_muted: false,
            self_muted,
            own_seat: None,
            peer_seat: None,
            direction: None,
        }
    }

    fn render(direct: Option<DirectView>) -> Buffer {
        let area = Rect::new(0, 0, 54, 9);
        let mut buf = Buffer::empty(area);
        Controls::new(direct).render(area, &mut buf);
        buf
    }

    #[test]
    fn idle_and_listening_expose_link_join_mute_settings_and_quit() {
        for state in [DirectState::Idle, DirectState::Listening] {
            let buf = render(Some(view(state, false)));
            assert_eq!(line(&buf, 1), "[l] link");
            assert_eq!(line(&buf, 2), "[j] join");
            assert_eq!(line(&buf, 3), "[m] mute");
            assert_eq!(line(&buf, 4), "[,] settings");
            assert_eq!(line(&buf, 5), "[q] quit");
        }
    }

    #[test]
    fn desired_mute_changes_the_control() {
        let buf = render(Some(view(DirectState::Idle, true)));
        assert_eq!(line(&buf, 3), "[m] unmute");
    }

    #[test]
    fn connected_link_and_join_are_unavailable_with_the_two_person_limit() {
        let buf = render(Some(view(DirectState::SecurelyConnected, false)));
        assert_eq!(line(&buf, 1), "[l] link unavailable");
        assert_eq!(line(&buf, 2), "[j] join unavailable");
        assert_eq!(line(&buf, 3), "Calls support 2 people.");
        assert_eq!(line(&buf, 4), "[m] mute");
        assert_eq!(line(&buf, 5), "[,] settings");
        assert_eq!(line(&buf, 6), "[q] quit");
    }
}
