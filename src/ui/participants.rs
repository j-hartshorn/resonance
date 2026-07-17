use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::Line;
use ratatui::widgets::{Block, Padding, Paragraph, Widget};

use super::layout::{LatencyView, NetworkView};
use super::single_line;
use crate::net::session::Connection;

pub struct Participants<'a> {
    latency: LatencyView,
    voices: &'a [String],
    seat_labels: &'a [&'static str],
    network: Option<NetworkView<'a>>,
}

impl<'a> Participants<'a> {
    pub fn new(
        latency: LatencyView,
        voices: &'a [String],
        seat_labels: &'a [&'static str],
        network: Option<NetworkView<'a>>,
    ) -> Self {
        Self {
            latency,
            voices,
            seat_labels,
            network,
        }
    }
}

impl Widget for Participants<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered()
            .title(" Participants ")
            .padding(Padding::horizontal(1));
        let you = match self.network {
            Some(net) if net.self_muted => "◉ you (muted)",
            _ => "◉ you",
        };
        let mut lines = vec![
            Line::raw(you),
            latency_line("in", self.latency.input),
            latency_line("out", self.latency.output),
        ];
        for (i, voice) in self.voices.iter().enumerate() {
            let stem = single_line(voice);
            let line = match self.seat_labels.get(i) {
                Some(label) => format!("○ {stem} {label}"),
                None => format!("○ {stem}"),
            };
            lines.push(Line::raw(line));
        }
        if let Some(net) = self.network.filter(|net| net.announced) {
            lines.push(Line::raw(peer_row(net)));
        }
        Paragraph::new(lines).block(block).render(area, buf);
    }
}

fn peer_row(net: NetworkView) -> String {
    let marker = match net.connection {
        Connection::Gone => " (gone)",
        _ if net.peer_muted => " (muted)",
        _ => "",
    };
    format!("○ {}{marker}", net.peer)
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
    use super::{Connection, LatencyView, NetworkView, Participants};
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Modifier;
    use ratatui::widgets::Widget;

    fn render(latency: LatencyView, width: u16) -> Buffer {
        let area = Rect::new(0, 0, width, 6);
        let mut buf = Buffer::empty(area);
        Participants::new(latency, &[], &[], None).render(area, &mut buf);
        buf
    }

    fn peer_view(
        announced: bool,
        connection: Connection,
        peer_muted: bool,
        self_muted: bool,
    ) -> NetworkView<'static> {
        NetworkView {
            peer: "127.0.0.1:7002",
            announced,
            connection,
            peer_muted,
            self_muted,
        }
    }

    fn render_network(network: NetworkView) -> Buffer {
        let area = Rect::new(0, 0, 40, 6);
        let mut buf = Buffer::empty(area);
        Participants::new(view(Some(8), Some(12)), &[], &[], Some(network)).render(area, &mut buf);
        buf
    }

    fn render_voices(
        latency: LatencyView,
        voices: &[String],
        seat_labels: &[&'static str],
        height: u16,
    ) -> Buffer {
        let area = Rect::new(0, 0, 20, height);
        let mut buf = Buffer::empty(area);
        Participants::new(latency, voices, seat_labels, None).render(area, &mut buf);
        buf
    }

    fn stems(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn row(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    fn content(buf: &Buffer, y: u16) -> String {
        row(buf, y).trim_matches('│').trim().to_string()
    }

    fn view(input: Option<u64>, output: Option<u64>) -> LatencyView {
        LatencyView { input, output }
    }

    #[test]
    fn renders_name_and_both_latency_lines() {
        let buf = render(view(Some(8), Some(12)), 20);
        assert!(row(&buf, 1).contains("◉ you"));
        assert!(row(&buf, 2).contains("in 8 ms"));
        assert!(row(&buf, 3).contains("out 12 ms"));
    }

    #[test]
    fn missing_output_renders_a_dash() {
        let buf = render(view(Some(8), None), 20);
        assert!(row(&buf, 2).contains("in 8 ms"));
        assert!(row(&buf, 3).contains("out —"));
    }

    #[test]
    fn missing_both_render_dashes() {
        let buf = render(view(None, None), 20);
        assert!(row(&buf, 2).contains("in —"));
        assert!(row(&buf, 3).contains("out —"));
    }

    #[test]
    fn latency_lines_are_dimmed_and_the_name_is_not() {
        let buf = render(view(Some(8), Some(12)), 20);
        assert!(!buf[(2, 1)].modifier.contains(Modifier::DIM));
        assert!(buf[(2, 2)].modifier.contains(Modifier::DIM));
        assert!(buf[(2, 3)].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn three_digit_values_fit_sixteen_content_cells() {
        let buf = render(view(Some(341), Some(341)), 20);
        assert!(row(&buf, 2).contains("in 341 ms"));
        assert!(row(&buf, 3).contains("out 341 ms"));
    }

    #[test]
    fn voices_render_after_the_latency_lines_in_order() {
        let buf = render_voices(view(Some(8), Some(12)), &stems(&["alice", "bob"]), &[], 10);
        assert!(row(&buf, 1).contains("\u{25c9} you"));
        assert!(row(&buf, 2).contains("in 8 ms"));
        assert!(row(&buf, 3).contains("out 12 ms"));
        assert!(row(&buf, 4).contains("\u{25cb} alice"));
        assert!(row(&buf, 5).contains("\u{25cb} bob"));
    }

    #[test]
    fn no_voices_renders_only_the_three_lines() {
        let buf = render_voices(view(Some(8), Some(12)), &[], &[], 10);
        assert!(row(&buf, 3).contains("out 12 ms"));
        assert!(
            content(&buf, 4).is_empty(),
            "no line follows the latency lines"
        );
    }

    #[test]
    fn five_voices_all_render() {
        let names = stems(&["one", "two", "three", "four", "five"]);
        let buf = render_voices(view(Some(8), Some(12)), &names, &[], 12);
        assert!(row(&buf, 4).contains("\u{25cb} one"));
        assert!(row(&buf, 5).contains("\u{25cb} two"));
        assert!(row(&buf, 6).contains("\u{25cb} three"));
        assert!(row(&buf, 7).contains("\u{25cb} four"));
        assert!(row(&buf, 8).contains("\u{25cb} five"));
    }

    #[test]
    fn control_chars_in_a_stem_render_sanitised_on_one_line() {
        let buf = render_voices(view(Some(8), Some(12)), &stems(&["a\nb"]), &[], 10);
        assert!(row(&buf, 4).contains("\u{25cb} a\u{fffd}b"));
        assert!(
            content(&buf, 5).is_empty(),
            "the stem must not spill onto a second line"
        );
    }

    #[test]
    fn voice_lines_are_not_dimmed() {
        let buf = render_voices(view(Some(8), Some(12)), &stems(&["alice"]), &[], 10);
        assert!(!buf[(2, 4)].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn voices_render_with_seat_labels_in_order() {
        let buf = render_voices(
            view(Some(8), Some(12)),
            &stems(&["alice", "bob"]),
            &["R30\u{b0}", "L30\u{b0}"],
            10,
        );
        assert!(row(&buf, 4).contains("\u{25cb} alice R30\u{b0}"));
        assert!(row(&buf, 5).contains("\u{25cb} bob L30\u{b0}"));
    }

    #[test]
    fn a_long_stem_with_a_label_still_renders_on_one_line() {
        let buf = render_voices(
            view(Some(8), Some(12)),
            &stems(&["an-extremely-long-stem-name"]),
            &["R30\u{b0}"],
            10,
        );
        assert!(row(&buf, 4).contains("\u{25cb} an-extremely"));
        assert!(
            content(&buf, 5).is_empty(),
            "the labelled stem must not spill onto a second line"
        );
    }

    #[test]
    fn waiting_renders_no_peer_row() {
        let buf = render_network(peer_view(false, Connection::Waiting, false, false));
        assert!(row(&buf, 1).contains("◉ you"));
        assert!(row(&buf, 2).contains("in 8 ms"));
        assert!(row(&buf, 3).contains("out 12 ms"));
        assert!(
            content(&buf, 4).is_empty(),
            "no peer row before the first accepted packet"
        );
    }

    #[test]
    fn announced_renders_the_peer_address() {
        let buf = render_network(peer_view(true, Connection::Connected, false, false));
        assert_eq!(content(&buf, 4), "○ 127.0.0.1:7002");
    }

    #[test]
    fn self_mute_marks_the_you_row_and_keeps_latency_lines() {
        let buf = render_network(peer_view(true, Connection::Connected, false, true));
        assert_eq!(content(&buf, 1), "◉ you (muted)");
        assert!(row(&buf, 2).contains("in 8 ms"));
        assert!(row(&buf, 3).contains("out 12 ms"));
    }

    #[test]
    fn peer_mute_marks_the_peer_row() {
        let buf = render_network(peer_view(true, Connection::Connected, true, false));
        assert_eq!(content(&buf, 4), "○ 127.0.0.1:7002 (muted)");
    }

    #[test]
    fn gone_keeps_the_peer_row_marked_gone() {
        let buf = render_network(peer_view(true, Connection::Gone, false, false));
        assert_eq!(content(&buf, 4), "○ 127.0.0.1:7002 (gone)");
    }

    #[test]
    fn the_peer_row_is_not_dimmed() {
        let buf = render_network(peer_view(true, Connection::Connected, false, false));
        assert!(!buf[(2, 4)].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn a_voice_without_a_label_renders_plain() {
        let buf = render_voices(
            view(Some(8), Some(12)),
            &stems(&["alice", "bob"]),
            &["R30\u{b0}"],
            10,
        );
        assert!(row(&buf, 4).contains("\u{25cb} alice R30\u{b0}"));
        assert_eq!(
            content(&buf, 5),
            "\u{25cb} bob",
            "a voice with no label renders the plain circle and stem"
        );
    }
}
