use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::Line;
use ratatui::widgets::{Block, Padding, Paragraph, Widget, Wrap};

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
            if direct.state.has_peer() {
                lines.push(Line::raw(peer_identity_row(direct)));
                lines.push(Line::raw(peer_details_row(direct)));
            }
        }
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block)
            .render(area, buf);
    }
}

fn state_label(state: DirectState) -> &'static str {
    match state {
        DirectState::Idle => "Idle",
        DirectState::PreparingLink => "Preparing link",
        DirectState::Listening => "Listening",
        DirectState::LinkStale => "Link out of date",
        DirectState::Connecting => "Connecting",
        DirectState::AwaitingPaste => "Waiting for them to paste your code",
        DirectState::SecurelyConnected => "Securely connected",
        DirectState::Reconnecting => "Reconnecting",
        DirectState::Relistening => "Relistening",
        DirectState::Redialling => "Redialling",
        DirectState::Unreachable => "Unreachable",
        DirectState::Rejected => "Rejected",
        DirectState::TimedOut => "Timed out",
        DirectState::RoomFull => "Room is full (2/2)",
        DirectState::CallEnded => "Call ended",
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

fn peer_identity_row(direct: DirectView) -> String {
    match direct.peer_address {
        Some(address) => format!("○ {address}"),
        None => "○ peer".to_owned(),
    }
}

fn peer_details_row(direct: DirectView) -> String {
    let seat = match direct.peer_seat {
        Some(seat) => format!("#{seat}"),
        None => String::new(),
    };
    let direction = match direct.direction {
        Some(direction) => format!(" {direction}"),
        None => String::new(),
    };
    let muted = if direct.peer_muted { " (muted)" } else { "" };
    format!("  {seat}{direction}{muted}")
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
            peer_address: None,
            direction: None,
            accepts_reply: false,
        }
    }

    fn render_at_size(direct: Option<DirectView>, width: u16, height: u16) -> Buffer {
        let area = Rect::new(0, 0, width, height);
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

    fn render_at_width(direct: Option<DirectView>, width: u16) -> Buffer {
        render_at_size(direct, width, 9)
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

    fn compact_content(buf: &Buffer, start_y: u16) -> String {
        (start_y..buf.area.height - 1)
            .flat_map(|y| (2..buf.area.width - 2).map(move |x| buf[(x, y)].symbol()))
            .flat_map(str::chars)
            .filter(|character| !character.is_whitespace())
            .collect()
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
    fn renders_every_exact_direct_status_without_a_peer() {
        for (state, label) in [
            (DirectState::Idle, "Idle"),
            (DirectState::Listening, "Listening"),
            (DirectState::Connecting, "Connecting"),
            (DirectState::Relistening, "Relistening"),
            (DirectState::Redialling, "Redialling"),
            (DirectState::Unreachable, "Unreachable"),
            (DirectState::Rejected, "Rejected"),
            (DirectState::TimedOut, "Timed out"),
            (DirectState::RoomFull, "Room is full (2/2)"),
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
            peer_address: Some("127.0.0.1:7000".parse().unwrap()),
            direction: Some("0°"),
            accepts_reply: false,
            ..direct(DirectState::SecurelyConnected)
        }));
        assert_eq!(content(&buf, 1), "◉ you #0");
        assert_eq!(content(&buf, 4), "Securely connected");
        assert_eq!(content(&buf, 5), "○ 127.0.0.1:7000");
        assert_eq!(content(&buf, 6), "#1 0°");
    }

    #[test]
    fn self_and_peer_mute_are_visible() {
        let buf = render(Some(DirectView {
            state: DirectState::SecurelyConnected,
            self_muted: true,
            peer_muted: true,
            peer_address: Some("127.0.0.1:7000".parse().unwrap()),
            ..direct(DirectState::SecurelyConnected)
        }));
        assert_eq!(content(&buf, 1), "◉ you (muted)");
        assert_eq!(content(&buf, 5), "○ 127.0.0.1:7000");
        assert_eq!(content(&buf, 6), "(muted)");
    }

    #[test]
    fn connected_peer_row_fits_the_normal_wide_panel() {
        let buf = render_at_width(
            Some(DirectView {
                state: DirectState::SecurelyConnected,
                peer_muted: true,
                peer_seat: Some(1),
                peer_address: Some("127.0.0.1:7000".parse().unwrap()),
                direction: Some("0°"),
                accepts_reply: false,
                ..direct(DirectState::SecurelyConnected)
            }),
            30,
        );

        assert_eq!(content(&buf, 5), "○ 127.0.0.1:7000");
        assert_eq!(content(&buf, 6), "#1 0° (muted)");
    }

    #[test]
    fn narrow_panel_wraps_complete_connected_and_room_full_details() {
        let connected = render_at_size(
            Some(DirectView {
                state: DirectState::SecurelyConnected,
                peer_muted: true,
                peer_seat: Some(1),
                peer_address: Some("255.255.255.255:65535".parse().unwrap()),
                direction: Some("0°"),
                accepts_reply: false,
                ..direct(DirectState::SecurelyConnected)
            }),
            16,
            16,
        );
        assert_eq!(
            compact_content(&connected, 4),
            "Securelyconnected○255.255.255.255:65535#10°(muted)"
        );

        let room_full = render_at_size(Some(direct(DirectState::RoomFull)), 16, 16);
        assert_eq!(compact_content(&room_full, 4), "Roomisfull(2/2)");
    }

    #[test]
    fn peer_identity_is_gated_by_secure_state() {
        let buf = render(Some(DirectView {
            state: DirectState::Redialling,
            peer_address: Some("127.0.0.1:7000".parse().unwrap()),
            ..direct(DirectState::Redialling)
        }));

        assert_eq!(content(&buf, 4), "Redialling");
        assert_eq!(content(&buf, 5), "");
        assert_eq!(content(&buf, 6), "");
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
