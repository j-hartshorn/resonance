use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Padding, Paragraph, Widget, Wrap};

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
                let reply = if direct.accepts_reply {
                    "[r] paste reply code\n"
                } else {
                    ""
                };
                format!("[l] link\n[j] join\n{reply}[m] {mute}\n[,] settings\n[q] quit")
            }
            None => "[,] settings\n[q] quit".to_string(),
        };
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .block(block)
            .render(area, buf);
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
            peer_address: None,
            direction: None,
            accepts_reply: false,
        }
    }

    fn render_at_size(direct: Option<DirectView>, width: u16, height: u16) -> Buffer {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        Controls::new(direct).render(area, &mut buf);
        buf
    }

    fn render(direct: Option<DirectView>) -> Buffer {
        render_at_size(direct, 54, 9)
    }

    fn compact_content(buf: &Buffer) -> String {
        (1..buf.area.height - 1)
            .flat_map(|y| (2..buf.area.width - 2).map(move |x| buf[(x, y)].symbol()))
            .flat_map(str::chars)
            .filter(|character| !character.is_whitespace())
            .collect()
    }

    #[test]
    fn every_disconnected_state_exposes_link_join_mute_settings_and_quit() {
        for state in [
            DirectState::Idle,
            DirectState::Listening,
            DirectState::Connecting,
            DirectState::Relistening,
            DirectState::Redialling,
            DirectState::Unreachable,
            DirectState::Rejected,
            DirectState::TimedOut,
            DirectState::RoomFull,
        ] {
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
    fn narrow_connected_controls_wrap_the_complete_two_person_explanation() {
        let buf = render_at_size(Some(view(DirectState::SecurelyConnected, false)), 16, 14);

        assert_eq!(
            compact_content(&buf),
            "[l]linkunavailable[j]joinunavailableCallssupport2people.[m]mute[,]settings[q]quit"
        );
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

    #[test]
    fn reply_codes_are_offered_only_when_they_can_be_used() {
        let waiting = DirectView {
            accepts_reply: true,
            ..view(DirectState::Listening, false)
        };
        assert_eq!(line(&render(Some(waiting)), 3), "[r] paste reply code");

        let reconnecting = DirectView {
            accepts_reply: true,
            ..view(DirectState::Reconnecting, false)
        };
        let buf = render(Some(reconnecting));
        assert_eq!(line(&buf, 1), "[l] link");
        assert_eq!(line(&buf, 3), "[r] paste reply code");
    }
}
