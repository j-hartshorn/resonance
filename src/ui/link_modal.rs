use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Clear, Padding, Paragraph, Widget, Wrap};

use crate::clipboard::CopyState;

const MAX_MODAL_WIDTH: u16 = 72;
const FIXED_CONTENT_ROWS: u16 = 4;
const FRAME_ROWS: u16 = 2;

#[derive(Clone, Copy)]
pub struct LinkModalView<'a> {
    pub link: &'a str,
    pub copy: CopyState,
}

impl Widget for LinkModalView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let modal = modal_area(area, self.link);
        Clear.render(modal, buf);
        let status = match self.copy {
            CopyState::Copying => "Copying",
            CopyState::Copied => "Copied",
            CopyState::Failed(_) => "Failed",
        };
        let block = Block::bordered()
            .title(" Link ")
            .padding(Padding::horizontal(1));
        Paragraph::new(format!("{}\n\n{status}\n\n[Esc] close", self.link))
            .block(block)
            .wrap(Wrap { trim: false })
            .render(modal, buf);
    }
}

fn modal_area(area: Rect, link: &str) -> Rect {
    let width = area.width.min(MAX_MODAL_WIDTH);
    let content_width = usize::from(width.saturating_sub(4).max(1));
    let link_rows = link.chars().count().div_ceil(content_width);
    let link_rows = u16::try_from(link_rows).unwrap_or(u16::MAX);
    let height = link_rows
        .saturating_add(FIXED_CONTENT_ROWS)
        .saturating_add(FRAME_ROWS)
        .min(area.height);
    Rect::new(
        area.x.saturating_add((area.width - width) / 2),
        area.y.saturating_add((area.height - height) / 2),
        width,
        height,
    )
}

#[cfg(test)]
mod tests {
    use super::{LinkModalView, modal_area};
    use crate::clipboard::{CopyFailure, CopyState};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;

    const LINK: &str =
        "resonance://join/AQJ_AAABG1nAqAEC__8AAQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHw";
    const MAX_LINK: &str = "resonance://join/ARAKAAAB__8KAAAC__8KAAAD__8KAAAE__8KAAAF__8KAAAG__8KAAAH__8KAAAI__8KAAAJ__8KAAAK__8KAAAL__8KAAAM__8KAAAN__8KAAAO__8KAAAP__8KAAAQ__8CAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAg";

    fn draw(link: &str, width: u16, height: u16, copy: CopyState) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| frame.render_widget(LinkModalView { link, copy }, frame.area()))
            .unwrap();
        terminal
    }

    fn rendered_link(terminal: &Terminal<TestBackend>, link: &str) -> String {
        let area = terminal.backend().buffer().area;
        let modal = modal_area(area, link);
        let width = usize::from(modal.width.saturating_sub(4).max(1));
        let rows = link.len().div_ceil(width) as u16;
        (modal.y + 1..modal.y + 1 + rows)
            .flat_map(|y| {
                (modal.x + 2..modal.right().saturating_sub(2))
                    .map(move |x| terminal.backend().buffer()[(x, y)].symbol())
            })
            .collect::<String>()
            .replace(' ', "")
    }

    #[test]
    fn full_link_and_copying_state_render() {
        let terminal = draw(LINK, 72, 10, CopyState::Copying);
        let rendered = format!("{}", terminal.backend());

        assert!(rendered.contains("Copying"));
        assert_eq!(rendered_link(&terminal, LINK), LINK);
        insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn maximum_capability_and_status_render_in_wide_and_narrow_modals() {
        assert_eq!(MAX_LINK.len(), 191);
        for (width, height) in [(72, 10), (30, 14)] {
            let terminal = draw(MAX_LINK, width, height, CopyState::Copied);
            let rendered = format!("{}", terminal.backend());

            assert!(
                rendered.contains("Copied"),
                "status missing at {width}x{height}"
            );
            assert_eq!(rendered_link(&terminal, MAX_LINK), MAX_LINK);
        }
    }

    #[test]
    fn copied_state_snapshot() {
        insta::assert_snapshot!(draw(LINK, 72, 10, CopyState::Copied).backend());
    }

    #[test]
    fn failed_state_snapshot() {
        insta::assert_snapshot!(draw(LINK, 72, 10, CopyState::Failed(CopyFailure::Exit)).backend());
    }

    #[test]
    fn narrow_modal_wraps_the_complete_link() {
        let terminal = draw(LINK, 30, 12, CopyState::Copied);
        assert_eq!(rendered_link(&terminal, LINK), LINK);
        insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn tiny_modal_snapshot() {
        insta::assert_snapshot!(draw(LINK, 5, 3, CopyState::Copying).backend());
    }

    #[test]
    fn zero_and_one_cell_areas_do_not_panic() {
        draw(LINK, 0, 0, CopyState::Copying);
        draw(LINK, 1, 1, CopyState::Copied);
        let mut buffer = ratatui::buffer::Buffer::empty(Rect::ZERO);
        ratatui::widgets::Widget::render(
            LinkModalView {
                link: LINK,
                copy: CopyState::Failed(CopyFailure::Write),
            },
            Rect::ZERO,
            &mut buffer,
        );
    }
}
