use std::net::SocketAddr;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::widgets::Block;

use super::LinkModalView;
use super::controls::Controls;
use super::participants::Participants;
use super::settings::Settings;
use super::visual::Visual;
use crate::audio::playback::RenderMode;
use crate::dsp::VisualMode;
use crate::tuning::VISUAL_CONTENT_CAP;

const BORDERED_VISUAL_CAP: u16 = VISUAL_CONTENT_CAP as u16 + 2;

#[derive(Clone, Copy)]
pub struct OutputView<'a> {
    pub output_device: &'a str,
    pub levels: &'a [f32],
    pub mode: RenderMode,
    pub error: bool,
}

#[derive(Clone, Copy, Default)]
pub struct LatencyView {
    pub input: Option<u64>,
    pub output: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectState {
    Idle,
    PreparingLink,
    Listening,
    LinkStale,
    Connecting,
    AwaitingPaste,
    SecurelyConnected,
    Reconnecting,
    Relistening,
    Redialling,
    Unreachable,
    Rejected,
    TimedOut,
    RoomFull,
    CallEnded,
}

impl DirectState {
    pub(super) fn has_peer(self) -> bool {
        matches!(self, Self::SecurelyConnected | Self::Reconnecting)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectView {
    pub state: DirectState,
    pub message: Option<&'static str>,
    pub peer_muted: bool,
    pub self_muted: bool,
    pub own_seat: Option<u8>,
    pub peer_seat: Option<u8>,
    pub peer_address: Option<SocketAddr>,
    pub direction: Option<&'static str>,
    pub accepts_reply: bool,
}

pub struct Panels {
    pub visual: Rect,
    pub participants: Rect,
    pub right: Rect,
}

fn is_wide(area: Rect) -> bool {
    2 * u32::from(area.width) > 3 * u32::from(area.height)
}

pub fn panels(area: Rect) -> Panels {
    if is_wide(area) {
        wide_panels(area)
    } else {
        stacked_panels(area)
    }
}

fn wide_panels(area: Rect) -> Panels {
    let [visual, participants, right] = Layout::horizontal([
        Constraint::Percentage(60),
        Constraint::Percentage(20),
        Constraint::Percentage(20),
    ])
    .areas(area);
    if visual.width < BORDERED_VISUAL_CAP {
        return Panels {
            visual,
            participants,
            right,
        };
    }
    let remainder = area.width - BORDERED_VISUAL_CAP;
    let participants_width = remainder.div_ceil(2);
    let visual = Rect::new(area.x, area.y, BORDERED_VISUAL_CAP, area.height);
    let participants = Rect::new(visual.right(), area.y, participants_width, area.height);
    let right = Rect::new(
        participants.right(),
        area.y,
        remainder - participants_width,
        area.height,
    );
    Panels {
        visual,
        participants,
        right,
    }
}

fn stacked_panels(area: Rect) -> Panels {
    let [visual, bottom] =
        Layout::vertical([Constraint::Percentage(70), Constraint::Percentage(30)]).areas(area);
    let participants_width = bottom.width.div_ceil(2);
    let participants = Rect::new(bottom.x, bottom.y, participants_width, bottom.height);
    let right = Rect::new(
        participants.right(),
        bottom.y,
        bottom.width - participants_width,
        bottom.height,
    );
    Panels {
        visual,
        participants,
        right,
    }
}

pub fn visual_content(panel: Rect) -> Rect {
    let inner = Block::bordered().inner(panel);
    let cap = VISUAL_CONTENT_CAP as u16;
    if inner.width <= cap {
        return inner;
    }
    let left = (inner.width - cap) / 2;
    Rect::new(inner.x + left, inner.y, cap, inner.height)
}

#[allow(clippy::too_many_arguments)]
pub fn render(
    frame: &mut Frame,
    levels: &[f32],
    mode: VisualMode,
    device: &str,
    mic_error: bool,
    show_settings: bool,
    output: Option<OutputView>,
    direct: Option<DirectView>,
    latency: LatencyView,
    aec: bool,
    link_modal: Option<LinkModalView<'_>>,
) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let p = panels(area);
    frame.render_widget(
        Visual::new(
            levels,
            output.map(|view| view.levels),
            mode,
            mic_error,
            output.is_some_and(|view| view.error),
        ),
        p.visual,
    );
    frame.render_widget(Participants::new(latency, direct), p.participants);
    if show_settings {
        frame.render_widget(Settings::new(device, mode, output, aec), p.right);
    } else {
        frame.render_widget(Controls::new(direct), p.right);
    }
    if let Some(link_modal) = link_modal {
        frame.render_widget(link_modal, area);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DirectState, DirectView, LatencyView, LinkModalView, OutputView, RenderMode, VisualMode,
        is_wide, panels, render, visual_content,
    };
    use crate::clipboard::CopyState;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::widgets::Block;

    const LINK: &str =
        "resonance://join/AQJ_AAABG1nAqAEC__8AAQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHw";

    fn input_levels() -> Vec<f32> {
        (0..900)
            .map(|i: usize| ((i * 37 + 13) % 100) as f32 / 99.0)
            .collect()
    }

    fn output_levels() -> Vec<f32> {
        (0..900)
            .map(|i: usize| ((i * 53 + 29) % 100) as f32 / 99.0)
            .collect()
    }

    fn draw(
        width: u16,
        height: u16,
        mode: VisualMode,
        mic_error: bool,
        show_settings: bool,
    ) -> Terminal<TestBackend> {
        draw_with(width, height, mode, mic_error, show_settings, None)
    }

    fn draw_with(
        width: u16,
        height: u16,
        mode: VisualMode,
        mic_error: bool,
        show_settings: bool,
        output_error: Option<bool>,
    ) -> Terminal<TestBackend> {
        draw_with_modal(
            width,
            height,
            mode,
            mic_error,
            show_settings,
            output_error,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_with_modal(
        width: u16,
        height: u16,
        mode: VisualMode,
        mic_error: bool,
        show_settings: bool,
        output_error: Option<bool>,
        link_modal: Option<LinkModalView<'_>>,
    ) -> Terminal<TestBackend> {
        let levels = input_levels();
        let output = output_levels();
        let latency = LatencyView {
            input: Some(8),
            output: output_error.map(|_| 12),
        };
        let view = output_error.map(|error| OutputView {
            output_device: "Test Speakers",
            levels: &output,
            mode: RenderMode::Spatial,
            error,
        });
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    &levels,
                    mode,
                    "Test Microphone",
                    mic_error,
                    show_settings,
                    view,
                    None,
                    latency,
                    false,
                    link_modal,
                )
            })
            .unwrap();
        terminal
    }

    fn direct_view(state: DirectState, self_muted: bool, peer_muted: bool) -> DirectView {
        let connected = state == DirectState::SecurelyConnected;
        DirectView {
            accepts_reply: false,
            state,
            message: None,
            peer_muted,
            self_muted,
            own_seat: connected.then_some(0),
            peer_seat: connected.then_some(1),
            peer_address: connected.then(|| "127.0.0.1:7000".parse().unwrap()),
            direction: connected.then_some("0°"),
        }
    }

    fn draw_direct(direct: DirectView, show_settings: bool) -> Terminal<TestBackend> {
        let levels = input_levels();
        let output = output_levels();
        let latency = LatencyView {
            input: Some(8),
            output: Some(12),
        };
        let output = OutputView {
            output_device: "Test Speakers",
            levels: &output,
            mode: RenderMode::Spatial,
            error: false,
        };
        let mut terminal = Terminal::new(TestBackend::new(150, 30)).unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    &levels,
                    VisualMode::Spectrum,
                    "Test Microphone",
                    false,
                    show_settings,
                    Some(output),
                    Some(direct),
                    latency,
                    false,
                    None,
                )
            })
            .unwrap();
        terminal
    }

    #[test]
    fn boundary_ratio_switches_at_three_to_two() {
        assert!(!is_wide(Rect::new(0, 0, 81, 54)));
        assert!(is_wide(Rect::new(0, 0, 82, 54)));
    }

    #[test]
    fn maximum_rect_ratio_does_not_overflow_and_is_stacked() {
        assert!(!is_wide(Rect::MAX));
    }

    #[test]
    fn stacked_lower_row_splits_with_participants_taking_odd_cell() {
        let p = panels(Rect::new(0, 0, 81, 54));
        assert_eq!(p.visual.width, 81);
        assert_eq!(p.participants.width, 41);
        assert_eq!(p.right.width, 40);
    }

    #[test]
    fn wide_uses_percentages_below_cap() {
        let p = panels(Rect::new(0, 0, 1412, 24));
        assert_eq!(p.visual.width, 847);
        assert_eq!(p.participants.width, 283);
        assert_eq!(p.right.width, 282);
    }

    #[test]
    fn wide_caps_visual_and_splits_remainder() {
        let p = panels(Rect::new(0, 0, 1413, 24));
        assert_eq!(p.visual.width, 848);
        assert_eq!(p.participants.width, 283);
        assert_eq!(p.right.width, 282);
    }

    #[test]
    fn capped_odd_remainder_gives_extra_cell_to_participants() {
        let p = panels(Rect::new(0, 0, 1415, 24));
        assert_eq!(p.visual.width, 848);
        assert_eq!(p.participants.width, 284);
        assert_eq!(p.right.width, 283);
        assert_eq!(p.visual.width + p.participants.width + p.right.width, 1415);
    }

    #[test]
    fn very_wide_stacked_visual_centres_capped_content() {
        let p = panels(Rect::new(0, 0, 849, 566));
        assert_eq!(p.visual.width, 849);
        assert_eq!(Block::bordered().inner(p.visual).width, 847);
        assert_eq!(visual_content(p.visual), Rect::new(1, 1, 846, 394));
    }

    #[test]
    fn wide_controls_layout() {
        insta::assert_snapshot!(draw(100, 30, VisualMode::Spectrum, false, false).backend());
    }

    #[test]
    fn stacked_controls_layout() {
        insta::assert_snapshot!(draw(81, 54, VisualMode::Spectrum, false, false).backend());
    }

    #[test]
    fn wide_link_modal_layout() {
        insta::assert_snapshot!(
            draw_with_modal(
                100,
                30,
                VisualMode::Spectrum,
                false,
                false,
                None,
                Some(LinkModalView::ReadOnly {
                    link: LINK,
                    copy: CopyState::Copying,
                }),
            )
            .backend()
        );
    }

    #[test]
    fn wide_join_editor_layout() {
        insta::assert_snapshot!(
            draw_with_modal(
                100,
                30,
                VisualMode::Spectrum,
                false,
                false,
                None,
                Some(LinkModalView::CodeEditor {
                    title: "Join",
                    action: "join",
                    input: "resonance://join/invalid link",
                    cursor: 17,
                    error: Some("Enter a valid direct link."),
                }),
            )
            .backend()
        );
    }

    #[test]
    fn wide_controls_mic_error_layout() {
        insta::assert_snapshot!(draw(100, 30, VisualMode::Spectrum, true, false).backend());
    }

    #[test]
    fn wide_settings_layout() {
        insta::assert_snapshot!(draw(100, 30, VisualMode::Spectrum, false, true).backend());
    }

    #[test]
    fn stacked_settings_layout() {
        insta::assert_snapshot!(draw(81, 54, VisualMode::Spectrum, false, true).backend());
    }

    #[test]
    fn wide_amplitude_settings_layout() {
        insta::assert_snapshot!(draw(125, 30, VisualMode::Amplitude, false, true).backend());
    }

    #[test]
    fn wide_amplitude_mic_error_layout() {
        insta::assert_snapshot!(draw(100, 30, VisualMode::Amplitude, true, true).backend());
    }

    #[test]
    fn wide_output_controls_layout() {
        insta::assert_snapshot!(
            draw_with(100, 30, VisualMode::Spectrum, false, false, Some(false)).backend()
        );
    }

    #[test]
    fn wide_output_settings_layout() {
        insta::assert_snapshot!(
            draw_with(100, 30, VisualMode::Spectrum, false, true, Some(false)).backend()
        );
    }

    #[test]
    fn output_settings_omit_file_presentation() {
        let terminal = draw_with(125, 30, VisualMode::Spectrum, false, true, Some(false));
        let rendered = format!("{}", terminal.backend());
        assert!(!rendered.contains("file:"));
        assert!(!rendered.contains("files:"));
        assert!(rendered.contains("[s] render: spatial"));
    }

    #[test]
    fn wide_output_mic_error_layout() {
        insta::assert_snapshot!(
            draw_with(100, 30, VisualMode::Spectrum, true, false, Some(false)).backend()
        );
    }

    #[test]
    fn wide_output_output_error_layout() {
        insta::assert_snapshot!(
            draw_with(100, 30, VisualMode::Spectrum, false, false, Some(true)).backend()
        );
    }

    #[test]
    fn wide_output_both_errors_layout() {
        insta::assert_snapshot!(
            draw_with(100, 30, VisualMode::Spectrum, true, false, Some(true)).backend()
        );
    }

    #[test]
    fn stacked_output_amplitude_layout() {
        insta::assert_snapshot!(
            draw_with(81, 54, VisualMode::Amplitude, false, false, Some(false)).backend()
        );
    }

    #[test]
    fn stacked_output_amplitude_mic_error_layout() {
        insta::assert_snapshot!(
            draw_with(81, 54, VisualMode::Amplitude, true, false, Some(false)).backend()
        );
    }

    #[test]
    fn stacked_output_amplitude_output_error_layout() {
        insta::assert_snapshot!(
            draw_with(81, 54, VisualMode::Amplitude, false, false, Some(true)).backend()
        );
    }

    #[test]
    fn stacked_output_amplitude_both_errors_layout() {
        insta::assert_snapshot!(
            draw_with(81, 54, VisualMode::Amplitude, true, false, Some(true)).backend()
        );
    }

    #[test]
    fn output_error_drives_the_visual_title_only() {
        let terminal = draw_with(100, 30, VisualMode::Spectrum, false, false, Some(true));
        let rendered = format!("{}", terminal.backend());
        let lines: Vec<&str> = rendered.lines().collect();
        assert!(
            lines[0].contains("(output error)"),
            "title must carry the output-error suffix"
        );
        assert!(
            lines[1..].iter().all(|line| !line.contains("output error")),
            "controls must not expose playback lifecycle state"
        );
    }

    #[test]
    fn latency_lines_render_complete_in_the_wide_layout() {
        let terminal = draw_with(100, 30, VisualMode::Spectrum, false, false, Some(false));
        let rendered = format!("{}", terminal.backend());
        assert!(rendered.contains("in 8 ms"), "in line must not truncate");
        assert!(rendered.contains("out 12 ms"), "out line must not truncate");
    }

    #[test]
    fn latency_lines_render_complete_in_the_stacked_layout() {
        let terminal = draw_with(81, 54, VisualMode::Spectrum, false, false, Some(false));
        let rendered = format!("{}", terminal.backend());
        assert!(rendered.contains("in 8 ms"), "in line must not truncate");
        assert!(rendered.contains("out 12 ms"), "out line must not truncate");
    }

    #[test]
    fn wide_direct_idle_layout() {
        insta::assert_snapshot!(
            draw_direct(direct_view(DirectState::Idle, false, false), false).backend()
        );
    }

    #[test]
    fn wide_direct_listening_layout() {
        insta::assert_snapshot!(
            draw_direct(direct_view(DirectState::Listening, false, false), false,).backend()
        );
    }

    #[test]
    fn wide_direct_relistening_layout() {
        insta::assert_snapshot!(
            draw_direct(direct_view(DirectState::Relistening, false, false), false).backend()
        );
    }

    #[test]
    fn wide_direct_redialling_layout() {
        insta::assert_snapshot!(
            draw_direct(direct_view(DirectState::Redialling, false, false), false).backend()
        );
    }

    #[test]
    fn wide_direct_unreachable_layout() {
        insta::assert_snapshot!(
            draw_direct(direct_view(DirectState::Unreachable, false, false), false).backend()
        );
    }

    #[test]
    fn wide_direct_rejected_layout() {
        insta::assert_snapshot!(
            draw_direct(direct_view(DirectState::Rejected, false, false), false).backend()
        );
    }

    #[test]
    fn wide_direct_timed_out_layout() {
        insta::assert_snapshot!(
            draw_direct(direct_view(DirectState::TimedOut, false, false), false).backend()
        );
    }

    #[test]
    fn wide_direct_room_full_layout() {
        insta::assert_snapshot!(
            draw_direct(direct_view(DirectState::RoomFull, false, false), false).backend()
        );
    }

    #[test]
    fn wide_direct_connected_layout() {
        insta::assert_snapshot!(
            draw_direct(
                direct_view(DirectState::SecurelyConnected, false, false),
                false,
            )
            .backend()
        );
    }

    #[test]
    fn wide_direct_self_muted_layout() {
        insta::assert_snapshot!(
            draw_direct(
                direct_view(DirectState::SecurelyConnected, true, false),
                false,
            )
            .backend()
        );
    }

    #[test]
    fn wide_direct_peer_muted_layout() {
        insta::assert_snapshot!(
            draw_direct(
                direct_view(DirectState::SecurelyConnected, false, true),
                false,
            )
            .backend()
        );
    }

    #[test]
    fn wide_direct_settings_layout() {
        insta::assert_snapshot!(
            draw_direct(
                direct_view(DirectState::SecurelyConnected, false, false),
                true,
            )
            .backend()
        );
    }

    #[test]
    fn small_wide_layout() {
        insta::assert_snapshot!(draw(40, 12, VisualMode::Spectrum, false, false).backend());
    }

    #[test]
    fn small_stacked_layout() {
        insta::assert_snapshot!(draw(20, 14, VisualMode::Spectrum, false, false).backend());
    }

    #[test]
    fn tiny_sizes_do_not_panic() {
        draw(1, 1, VisualMode::Spectrum, false, false);
        draw(0, 0, VisualMode::Spectrum, false, false);
        assert_eq!(visual_content(panels(Rect::ZERO).visual), Rect::ZERO);
    }
}
