use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Clear, Padding, Paragraph, Widget, Wrap};

use crate::clipboard::CopyState;

const MAX_MODAL_WIDTH: u16 = 72;
const FRAME_ROWS: u16 = 2;

#[derive(Clone, Copy)]
pub enum LinkModalView<'a> {
    ReadOnly {
        link: &'a str,
        copy: CopyState,
    },
    PreparingLink,
    Reply {
        code: &'a str,
        copy: CopyState,
        minutes_left: u64,
        strict_router: bool,
    },
    CodeEditor {
        title: &'a str,
        action: &'a str,
        input: &'a str,
        cursor: usize,
        error: Option<&'a str>,
    },
}

impl Widget for LinkModalView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        match self {
            Self::ReadOnly { link, copy } => render_text(
                area,
                buf,
                " Link ",
                &[link, copy_status(copy), "[Esc] close"],
            ),
            Self::PreparingLink => {
                render_text(area, buf, " Link ", &["Preparing your link", "[Esc] close"])
            }
            Self::Reply {
                code,
                copy,
                minutes_left,
                strict_router,
            } => {
                let expiry = format!("{}. Expires in {minutes_left} min.", copy_status(copy));
                let mut paragraphs = vec![
                    "Send this reply code to the person who invited you:",
                    code,
                    &expiry,
                ];
                if strict_router {
                    paragraphs.push("Your network may block direct calls.");
                }
                paragraphs.push("[c] copy again  [Esc] cancel joining");
                render_text(area, buf, " Reply code ", &paragraphs);
            }
            Self::CodeEditor {
                title,
                action,
                input,
                cursor,
                error,
            } => render_editor(
                area,
                buf,
                &format!(" {title} "),
                &format!("[Enter] {action}  [Esc] cancel"),
                input,
                cursor,
                error,
            ),
        }
    }
}

fn copy_status(copy: CopyState) -> &'static str {
    match copy {
        CopyState::Copying => "Copying",
        CopyState::Copied => "Copied",
        CopyState::Failed(_) => "Copy failed",
    }
}

fn render_text(area: Rect, buf: &mut Buffer, title: &str, paragraphs: &[&str]) {
    let modal = modal_area(area, paragraphs);
    Clear.render(modal, buf);
    let block = Block::bordered()
        .title(title.to_owned())
        .padding(Padding::horizontal(1));
    Paragraph::new(paragraphs.join("\n\n"))
        .block(block)
        .wrap(Wrap { trim: false })
        .render(modal, buf);
}

fn render_editor(
    area: Rect,
    buf: &mut Buffer,
    title: &str,
    help: &str,
    input: &str,
    cursor: usize,
    error: Option<&str>,
) {
    let error = error.unwrap_or("");
    let modal = editor_modal_area(area, input, cursor, error, help);
    Clear.render(modal, buf);
    let block = Block::bordered()
        .title(title.to_owned())
        .padding(Padding::horizontal(1));
    let content = block.inner(modal);
    block.render(modal, buf);

    let width = usize::from(content.width.max(1));
    let error_rows = wrapped_rows(error, width);
    let help_rows = wrapped_rows(help, width);
    let (input_area, error_area, help_area) = editor_content_areas(content, error_rows, help_rows);
    if input_area.width > 0 && input_area.height > 0 {
        let (lines, cursor_row) = wrapped_input_lines(input, cursor, width);
        let height = usize::from(input_area.height);
        let start = cursor_row.saturating_add(1).saturating_sub(height);
        let visible = lines
            .into_iter()
            .skip(start)
            .take(height)
            .collect::<Vec<_>>();
        Paragraph::new(Text::from(visible)).render(input_area, buf);
    }
    Paragraph::new(error)
        .wrap(Wrap { trim: false })
        .render(error_area, buf);
    Paragraph::new(help)
        .wrap(Wrap { trim: false })
        .render(help_area, buf);
}

fn wrapped_input_lines(input: &str, cursor: usize, width: usize) -> (Vec<Line<'static>>, usize) {
    let cursor = char_boundary_at_or_before(input, cursor);
    let mut lines = Vec::new();
    let mut spans = Vec::new();
    let mut line_width = 0;
    let mut cursor_row = None;
    for (index, character) in input.char_indices() {
        let displayed = display_character(character).to_string();
        let displayed_width = Span::raw(displayed.clone()).width();
        if index == cursor && displayed_width == 0 {
            cursor_row = Some(push_input_span(
                &mut lines,
                &mut spans,
                &mut line_width,
                Span::styled(" ", Style::default().add_modifier(Modifier::REVERSED)),
                1,
                width,
            ));
            push_input_span(
                &mut lines,
                &mut spans,
                &mut line_width,
                Span::raw(displayed),
                0,
                width,
            );
        } else {
            let span = if index == cursor {
                Span::styled(displayed, Style::default().add_modifier(Modifier::REVERSED))
            } else {
                Span::raw(displayed)
            };
            let row = push_input_span(
                &mut lines,
                &mut spans,
                &mut line_width,
                span,
                displayed_width,
                width,
            );
            if index == cursor {
                cursor_row = Some(row);
            }
        }
    }
    if cursor == input.len() {
        cursor_row = Some(push_input_span(
            &mut lines,
            &mut spans,
            &mut line_width,
            Span::styled(" ", Style::default().add_modifier(Modifier::REVERSED)),
            1,
            width,
        ));
    }
    if !spans.is_empty() || lines.is_empty() {
        lines.push(Line::from(spans));
    }
    (lines, cursor_row.unwrap_or(0))
}

fn push_input_span(
    lines: &mut Vec<Line<'static>>,
    spans: &mut Vec<Span<'static>>,
    line_width: &mut usize,
    span: Span<'static>,
    span_width: usize,
    width: usize,
) -> usize {
    if span_width > 0 && *line_width > 0 && line_width.saturating_add(span_width) > width {
        lines.push(Line::from(std::mem::take(spans)));
        *line_width = 0;
    }
    let row = lines.len();
    spans.push(span);
    *line_width = line_width.saturating_add(span_width);
    row
}

fn editor_content_areas(content: Rect, error_rows: u16, help_rows: u16) -> (Rect, Rect, Rect) {
    let input_rows = content.height.min(1);
    let mut remaining = content.height.saturating_sub(input_rows);
    let error_rows = take_rows(&mut remaining, error_rows);
    let help_rows = take_rows(&mut remaining, help_rows);
    let input_error_separator = take_rows(&mut remaining, 1);
    let error_help_separator = take_rows(&mut remaining, 1);

    let mut bottom = content.bottom();
    let help = take_bottom(content, &mut bottom, help_rows);
    take_bottom(content, &mut bottom, error_help_separator);
    let error = take_bottom(content, &mut bottom, error_rows);
    take_bottom(content, &mut bottom, input_error_separator);
    let input = Rect::new(
        content.x,
        content.y,
        content.width,
        bottom.saturating_sub(content.y),
    );
    (input, error, help)
}

fn take_rows(remaining: &mut u16, wanted: u16) -> u16 {
    let height = wanted.min(*remaining);
    *remaining = remaining.saturating_sub(height);
    height
}

fn take_bottom(content: Rect, bottom: &mut u16, wanted: u16) -> Rect {
    let height = wanted.min(bottom.saturating_sub(content.y));
    *bottom = bottom.saturating_sub(height);
    Rect::new(content.x, *bottom, content.width, height)
}

fn display_text(value: &str) -> String {
    value.chars().map(display_character).collect()
}

fn display_character(character: char) -> char {
    if character.is_control() {
        '\u{FFFD}'
    } else {
        character
    }
}

fn char_boundary_at_or_before(value: &str, cursor: usize) -> usize {
    let mut cursor = cursor.min(value.len());
    while !value.is_char_boundary(cursor) {
        cursor -= 1;
    }
    cursor
}

fn modal_area(area: Rect, paragraphs: &[&str]) -> Rect {
    let width = area.width.min(MAX_MODAL_WIDTH);
    let content_width = usize::from(width.saturating_sub(4).max(1));
    let gaps = u16::try_from(paragraphs.len().saturating_sub(1)).unwrap_or(u16::MAX);
    let content_rows = paragraphs
        .iter()
        .map(|paragraph| wrapped_rows(paragraph, content_width))
        .fold(gaps, u16::saturating_add);
    centred_modal(area, width, content_rows)
}

fn editor_modal_area(area: Rect, input: &str, cursor: usize, error: &str, help: &str) -> Rect {
    let width = area.width.min(MAX_MODAL_WIDTH);
    let content_width = usize::from(width.saturating_sub(4).max(1));
    let input_rows = u16::try_from(wrapped_input_lines(input, cursor, content_width).0.len())
        .unwrap_or(u16::MAX);
    let content_rows = input_rows
        .saturating_add(wrapped_rows(error, content_width))
        .saturating_add(wrapped_rows(help, content_width))
        .saturating_add(2);
    centred_modal(area, width, content_rows)
}

fn wrapped_rows(value: &str, width: usize) -> u16 {
    let display_width = Line::raw(display_text(value)).width().max(1);
    u16::try_from(display_width.div_ceil(width)).unwrap_or(u16::MAX)
}

fn centred_modal(area: Rect, width: u16, content_rows: u16) -> Rect {
    let height = content_rows.saturating_add(FRAME_ROWS).min(area.height);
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
    use ratatui::style::Modifier;

    const LINK: &str =
        "resonance://join/AQJ_AAABG1nAqAEC__8AAQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHw";
    const MAX_LINK: &str = "resonance://join/ARAKAAAB__8KAAAC__8KAAAD__8KAAAE__8KAAAF__8KAAAG__8KAAAH__8KAAAI__8KAAAJ__8KAAAK__8KAAAL__8KAAAM__8KAAAN__8KAAAO__8KAAAP__8KAAAQ__8CAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAg";

    fn draw_read_only(
        link: &str,
        width: u16,
        height: u16,
        copy: CopyState,
    ) -> Terminal<TestBackend> {
        draw(LinkModalView::ReadOnly { link, copy }, width, height)
    }

    fn draw(view: LinkModalView<'_>, width: u16, height: u16) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| frame.render_widget(view, frame.area()))
            .unwrap();
        terminal
    }

    fn rendered_link(terminal: &Terminal<TestBackend>, link: &str) -> String {
        let area = terminal.backend().buffer().area;
        let modal = modal_area(area, &[link, "Copied", "[Esc] close"]);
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
        let terminal = draw_read_only(LINK, 72, 10, CopyState::Copying);
        let rendered = format!("{}", terminal.backend());

        assert!(rendered.contains("Copying"));
        assert_eq!(rendered_link(&terminal, LINK), LINK);
        insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn maximum_capability_and_status_render_in_wide_and_narrow_modals() {
        assert_eq!(MAX_LINK.len(), 191);
        for (width, height) in [(72, 10), (30, 14)] {
            let terminal = draw_read_only(MAX_LINK, width, height, CopyState::Copied);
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
        insta::assert_snapshot!(draw_read_only(LINK, 72, 10, CopyState::Copied).backend());
    }

    #[test]
    fn failed_state_snapshot() {
        insta::assert_snapshot!(
            draw_read_only(LINK, 72, 10, CopyState::Failed(CopyFailure::Exit)).backend()
        );
    }

    #[test]
    fn narrow_modal_wraps_the_complete_link() {
        let terminal = draw_read_only(LINK, 30, 12, CopyState::Copied);
        assert_eq!(rendered_link(&terminal, LINK), LINK);
        insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn tiny_modal_snapshot() {
        insta::assert_snapshot!(draw_read_only(LINK, 5, 3, CopyState::Copying).backend());
    }

    #[test]
    fn empty_join_editor_has_a_visible_end_cursor_and_help() {
        let terminal = draw(
            LinkModalView::CodeEditor {
                title: "Join",
                action: "join",
                input: "",
                cursor: 0,
                error: None,
            },
            72,
            9,
        );
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.symbol() == " " && cell.modifier.contains(Modifier::REVERSED))
        );
        insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn utf8_cursor_styles_the_character_at_the_byte_boundary() {
        let terminal = draw(
            LinkModalView::CodeEditor {
                title: "Join",
                action: "join",
                input: "aé日z",
                cursor: 1,
                error: Some("Enter a valid direct link."),
            },
            40,
            9,
        );
        let cursor = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .find(|cell| cell.symbol() == "é")
            .unwrap();
        assert!(cursor.modifier.contains(Modifier::REVERSED));
        insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn too_long_error_is_visible() {
        let terminal = draw(
            LinkModalView::CodeEditor {
                title: "Join",
                action: "join",
                input: "resonance://join/",
                cursor: 17,
                error: Some("Link is too long (maximum 512 bytes)."),
            },
            55,
            9,
        );
        assert!(format!("{}", terminal.backend()).contains("maximum 512 bytes"));
        insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn maximum_input_keeps_end_cursor_and_limit_error_visible_in_constrained_modal() {
        let input = "a".repeat(512);
        let terminal = draw(
            LinkModalView::CodeEditor {
                title: "Join",
                action: "join",
                input: &input,
                cursor: input.len(),
                error: Some("Link is too long (maximum 512 bytes)."),
            },
            72,
            9,
        );
        let buffer = terminal.backend().buffer();

        assert!(format!("{}", terminal.backend()).contains("maximum 512 bytes"));
        assert!(
            buffer
                .content()
                .iter()
                .any(|cell| cell.modifier.contains(Modifier::REVERSED)),
            "the end cursor must remain in the input viewport"
        );
    }

    #[test]
    fn narrow_join_editor_keeps_cursor_and_production_error_visible() {
        let input = format!("{}Z{}", "a".repeat(80), "b".repeat(80));
        let terminal = draw(
            LinkModalView::CodeEditor {
                title: "Join",
                action: "join",
                input: &input,
                cursor: 80,
                error: Some("Link is too long (maximum 512 bytes)."),
            },
            20,
            9,
        );
        let rendered = format!("{}", terminal.backend());
        let cursor = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .find(|cell| cell.symbol() == "Z")
            .expect("cursor character must be inside the viewport");

        assert!(cursor.modifier.contains(Modifier::REVERSED));
        assert!(rendered.contains("Link is too long"));
        assert!(rendered.contains("maximum 512"));
        assert!(rendered.contains("es)."));
        assert!(rendered.contains("[Enter] join"));
    }

    #[test]
    fn zero_width_utf8_character_still_has_a_visible_cursor() {
        let terminal = draw(
            LinkModalView::CodeEditor {
                title: "Join",
                action: "join",
                input: "\u{0301}a",
                cursor: 0,
                error: None,
            },
            20,
            9,
        );
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.modifier.contains(Modifier::REVERSED))
        );
    }

    #[test]
    fn wide_utf8_input_wraps_completely_without_hiding_help() {
        let input = "日".repeat(60);
        let terminal = draw(
            LinkModalView::CodeEditor {
                title: "Join",
                action: "join",
                input: &input,
                cursor: input.len(),
                error: None,
            },
            20,
            20,
        );
        let buffer = terminal.backend().buffer();
        assert_eq!(
            buffer
                .content()
                .iter()
                .filter(|cell| cell.symbol() == "日")
                .count(),
            60
        );
        assert!(format!("{}", terminal.backend()).contains("[Enter] join"));
    }

    #[test]
    fn zero_one_and_tiny_join_areas_do_not_panic() {
        for (width, height) in [(0, 0), (1, 1), (5, 3)] {
            draw(
                LinkModalView::CodeEditor {
                    title: "Join",
                    action: "join",
                    input: "é\n日",
                    cursor: 2,
                    error: Some("Enter a valid direct link."),
                },
                width,
                height,
            );
        }
    }

    #[test]
    fn zero_and_one_cell_read_only_areas_do_not_panic() {
        draw_read_only(LINK, 0, 0, CopyState::Copying);
        draw_read_only(LINK, 1, 1, CopyState::Copied);
        let mut buffer = ratatui::buffer::Buffer::empty(Rect::ZERO);
        ratatui::widgets::Widget::render(
            LinkModalView::ReadOnly {
                link: LINK,
                copy: CopyState::Failed(CopyFailure::Write),
            },
            Rect::ZERO,
            &mut buffer,
        );
    }

    const REPLY: &str = "resonance://reply/AQMDAwMDAwMDAwMDAwMDAwNhYmNYWVoBAcCoAQcTiMsAcQcXcAcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHabcdefghijklmnopqrstuv";

    fn reply_view(strict_router: bool) -> LinkModalView<'static> {
        LinkModalView::Reply {
            code: REPLY,
            copy: CopyState::Copied,
            minutes_left: 10,
            strict_router,
        }
    }

    #[test]
    fn reply_window_snapshot() {
        insta::assert_snapshot!(draw(reply_view(false), 80, 16).backend());
    }

    #[test]
    fn strict_router_reply_window_snapshot() {
        insta::assert_snapshot!(draw(reply_view(true), 80, 18).backend());
    }

    #[test]
    fn preparing_link_window_snapshot() {
        insta::assert_snapshot!(draw(LinkModalView::PreparingLink, 80, 9).backend());
    }

    #[test]
    fn reply_editor_window_snapshot() {
        let view = LinkModalView::CodeEditor {
            title: "Paste reply code",
            action: "connect",
            input: REPLY,
            cursor: REPLY.len(),
            error: Some("That code is not for this link."),
        };
        insta::assert_snapshot!(draw(view, 80, 12).backend());
    }
}
