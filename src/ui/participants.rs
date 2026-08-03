use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::Line;
use ratatui::widgets::{Block, Padding, Paragraph, Widget};

use super::layout::{DirectState, DirectView, LatencyView};

pub struct Participants {
    latency: LatencyView,
    direct: Option<DirectView>,
}

impl Participants {
    pub fn new(latency: LatencyView, direct: Option<DirectView>) -> Self {
        Self { latency, direct }
    }
}

impl Widget for Participants {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered()
            .title(" Participants ")
            .padding(Padding::horizontal(1));
        let mut lines = vec![
            Line::raw(you_row(self.direct)),
            latency_line("in", self.latency.input),
            latency_line("out", self.latency.output),
        ];
        if let Some(direct) = self.direct {
            lines.push(Line::raw(state_label(direct.state)));
            if let Some(message) = direct.message {
                lines.push(Line::raw(message));
            }
            if direct.state == DirectState::SecurelyConnected {
                lines.push(Line::raw(peer_row(direct)));
            }
        }
        Paragraph::new(lines).block(block).render(area, buf);
    }
}

fn state_label(state: DirectState) -> &'static str {
    match state {
        DirectState::Idle => "Idle",
        DirectState::Listening => "Listening",
        DirectState::SecurelyConnected => "Securely connected",
    }
}

fn you_row(direct: Option<DirectView>) -> String {
    let seat = match direct.and_then(|view| view.own_seat) {
        Some(seat) => format!(" #{seat}"),
        None => String::new(),
    };
    let muted = if direct.is_some_and(|view| view.self_muted) {
        " (muted)"
    } else {
        ""
    };
    format!("◉ you{seat}{muted}")
}

fn peer_row(direct: DirectView) -> String {
    let seat = match direct.peer_seat {
        Some(seat) => format!(" #{seat}"),
        None => String::new(),
    };
    let direction = match direct.direction {
        Some(direction) => format!(" {direction}"),
        None => String::new(),
    };
    let muted = if direct.peer_muted { " (muted)" } else { "" };
    format!("○ peer{seat}{direction}{muted}")
}

fn latency_line(label: &str, value: Option<u64>) -> Line<'static> {
    let text = match value {
        Some(ms) => format!("{label} {ms} ms"),
        None => format!("{label} —"),
    };
    Line::styled(text, Modifier::DIM)
}

#[cfg(test)]
mod tests {
    use super::{DirectState, DirectView, LatencyView, Participants};
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Modifier;
    use ratatui::widgets::Widget;

    fn direct(state: DirectState) -> DirectView {
        DirectView {
            state,
            message: None,
            peer_muted: false,
            self_muted: false,
            own_seat: None,
            peer_seat: None,
            direction: None,
        }
    }

    fn render_at_width(direct: Option<DirectView>, width: u16) -> Buffer {
        let area = Rect::new(0, 0, width, 9);
        let mut buf = Buffer::empty(area);
        Participants::new(
            LatencyView {
                input: Some(8),
                output: Some(12),
            },
            direct,
        )
        .render(area, &mut buf);
        buf
    }

    fn render(direct: Option<DirectView>) -> Buffer {
        render_at_width(direct, 50)
    }

    fn content(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width)
            .map(|x| buf[(x, y)].symbol())
            .collect::<String>()
            .trim_matches('│')
            .trim()
            .to_string()
    }

    #[test]
    fn renders_name_and_both_latency_lines() {
        let buf = render(None);
        assert_eq!(content(&buf, 1), "◉ you");
        assert_eq!(content(&buf, 2), "in 8 ms");
        assert_eq!(content(&buf, 3), "out 12 ms");
        assert!(buf[(2, 2)].modifier.contains(Modifier::DIM));
        assert!(buf[(2, 3)].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn renders_exact_idle_and_listening_states_without_a_peer() {
        for (state, label) in [
            (DirectState::Idle, "Idle"),
            (DirectState::Listening, "Listening"),
        ] {
            let buf = render(Some(direct(state)));
            assert_eq!(content(&buf, 4), label);
            assert_eq!(content(&buf, 5), "");
        }
    }

    #[test]
    fn secure_participant_announcement_includes_seats_and_direction() {
        let buf = render(Some(DirectView {
            state: DirectState::SecurelyConnected,
            own_seat: Some(0),
            peer_seat: Some(1),
            direction: Some("0°"),
            ..direct(DirectState::SecurelyConnected)
        }));
        assert_eq!(content(&buf, 1), "◉ you #0");
        assert_eq!(content(&buf, 4), "Securely connected");
        assert_eq!(content(&buf, 5), "○ peer #1 0°");
    }

    #[test]
    fn self_and_peer_mute_are_visible() {
        let buf = render(Some(DirectView {
            state: DirectState::SecurelyConnected,
            self_muted: true,
            peer_muted: true,
            ..direct(DirectState::SecurelyConnected)
        }));
        assert_eq!(content(&buf, 1), "◉ you (muted)");
        assert_eq!(content(&buf, 5), "○ peer (muted)");
    }

    #[test]
    fn connected_peer_row_fits_the_normal_wide_panel() {
        let buf = render_at_width(
            Some(DirectView {
                state: DirectState::SecurelyConnected,
                peer_muted: true,
                peer_seat: Some(1),
                direction: Some("0°"),
                ..direct(DirectState::SecurelyConnected)
            }),
            30,
        );

        assert_eq!(content(&buf, 5), "○ peer #1 0° (muted)");
    }

    #[test]
    fn static_error_status_is_visible_without_replacing_idle() {
        let buf = render(Some(DirectView {
            state: DirectState::Idle,
            message: Some("Could not start direct-link listening."),
            ..direct(DirectState::Idle)
        }));
        assert_eq!(content(&buf, 4), "Idle");
        assert_eq!(content(&buf, 5), "Could not start direct-link listening.");
    }
}
