use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::{Block, Widget};

pub struct Room;

impl Widget for Room {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered().title(" Room ");
        let inner = block.inner(area);
        block.render(area, buf);
        for (cx, cy, label) in seats(inner) {
            let width = label.chars().count() as u16;
            buf.set_string(cx.saturating_sub(width / 2), cy, label, Style::default());
        }
    }
}

fn seats(inner: Rect) -> [(u16, u16, &'static str); 6] {
    let cx = inner.x + inner.width / 2;
    let cy = inner.y + inner.height / 2;
    let rx = (u32::from(inner.width) * 2 / 5) as u16;
    let ry = (u32::from(inner.height) * 2 / 5) as u16;
    [
        (cx, cy.saturating_sub(ry), "○"),
        (cx.saturating_sub(rx), cy.saturating_sub(ry / 2), "○"),
        (cx.saturating_add(rx), cy.saturating_sub(ry / 2), "○"),
        (cx.saturating_sub(rx), cy.saturating_add(ry / 2), "○"),
        (cx.saturating_add(rx), cy.saturating_add(ry / 2), "○"),
        (cx, cy.saturating_add(ry), "◉ you"),
    ]
}

#[cfg(test)]
mod tests {
    use super::seats;
    use ratatui::layout::Rect;

    #[test]
    fn seats_handle_maximum_rect() {
        let inner = Rect {
            x: 0,
            y: 0,
            width: u16::MAX,
            height: u16::MAX,
        };
        let right = u32::from(inner.x) + u32::from(inner.width);
        let bottom = u32::from(inner.y) + u32::from(inner.height);
        for (x, y, _) in seats(inner) {
            assert!(u32::from(x) < right && u32::from(y) < bottom);
        }
    }
}
