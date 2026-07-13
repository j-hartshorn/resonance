use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::Line;
use ratatui::widgets::{Block, Padding, Paragraph, Widget};

use super::layout::LatencyView;

pub struct Participants {
    latency: LatencyView,
}

impl Participants {
    pub fn new(latency: LatencyView) -> Self {
        Self { latency }
    }
}

impl Widget for Participants {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered()
            .title(" Participants ")
            .padding(Padding::horizontal(1));
        let lines = vec![
            Line::raw("◉ you"),
            latency_line("in", self.latency.input),
            latency_line("out", self.latency.output),
        ];
        Paragraph::new(lines).block(block).render(area, buf);
    }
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
    use super::{LatencyView, Participants};
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Modifier;
    use ratatui::widgets::Widget;

    fn render(latency: LatencyView, width: u16) -> Buffer {
        let area = Rect::new(0, 0, width, 6);
        let mut buf = Buffer::empty(area);
        Participants::new(latency).render(area, &mut buf);
        buf
    }

    fn row(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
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
}
