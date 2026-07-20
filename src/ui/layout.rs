use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::widgets::Block;

use super::controls::Controls;
use super::participants::Participants;
use super::settings::Settings;
use super::visual::Visual;
use crate::audio::playback::{PlaybackState, RenderMode};
use crate::dsp::VisualMode;
use crate::net::session::Connection;
use crate::tuning::VISUAL_CONTENT_CAP;

const BORDERED_VISUAL_CAP: u16 = VISUAL_CONTENT_CAP as u16 + 2;

#[derive(Clone, Copy)]
pub struct PlaybackView<'a> {
    pub state: PlaybackState,
    pub output_device: &'a str,
    pub file_name: &'a str,
    pub output_levels: &'a [f32],
    pub voices: &'a [String],
    pub mode: RenderMode,
    pub seat_labels: &'a [&'static str],
}

#[derive(Clone, Copy, Default)]
pub struct LatencyView {
    pub input: Option<u64>,
    pub output: Option<u64>,
}

#[derive(Clone, Copy)]
pub struct NetworkView<'a> {
    pub peer: &'a str,
    pub announced: bool,
    pub connection: Connection,
    pub peer_muted: bool,
    pub self_muted: bool,
    pub own_seat: Option<u8>,
    pub peer_seat: Option<u8>,
    pub direction: Option<&'static str>,
    pub conflict: bool,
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
    playback: Option<PlaybackView>,
    network: Option<NetworkView>,
    latency: LatencyView,
    aec: bool,
) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let p = panels(area);
    let output = playback.map(|v| v.output_levels);
    let output_error = playback.is_some_and(|v| v.state == PlaybackState::Error);
    frame.render_widget(
        Visual::new(levels, output, mode, mic_error, output_error),
        p.visual,
    );
    let voices = playback.map(|v| v.voices).unwrap_or(&[]);
    let seat_labels = playback.map(|v| v.seat_labels).unwrap_or(&[]);
    frame.render_widget(
        Participants::new(latency, voices, seat_labels, network),
        p.participants,
    );
    if show_settings {
        frame.render_widget(
            Settings::new(device, mode, playback, aec, network.is_some()),
            p.right,
        );
    } else {
        frame.render_widget(
            Controls::new(playback.map(|v| v.state), network.map(|v| v.self_muted)),
            p.right,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LatencyView, NetworkView, PlaybackView, RenderMode, VisualMode, is_wide, panels, render,
        visual_content,
    };
    use crate::audio::playback::PlaybackState;
    use crate::net::session::Connection;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::widgets::Block;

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
        playback: Option<PlaybackState>,
    ) -> Terminal<TestBackend> {
        draw_with_voices(
            width,
            height,
            mode,
            mic_error,
            show_settings,
            playback,
            &[],
            &[],
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_with_voices(
        width: u16,
        height: u16,
        mode: VisualMode,
        mic_error: bool,
        show_settings: bool,
        playback: Option<PlaybackState>,
        voices: &[String],
        seat_labels: &[&'static str],
    ) -> Terminal<TestBackend> {
        let levels = input_levels();
        let output = output_levels();
        let latency = LatencyView {
            input: Some(8),
            output: playback.map(|_| 12),
        };
        let view = playback.map(|state| PlaybackView {
            state,
            output_device: "Test Speakers",
            file_name: "song.wav",
            output_levels: &output,
            voices,
            mode: RenderMode::Spatial,
            seat_labels,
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
                )
            })
            .unwrap();
        terminal
    }

    fn draw_with_network(
        width: u16,
        height: u16,
        announced: bool,
        connection: Connection,
        peer_muted: bool,
        self_muted: bool,
    ) -> Terminal<TestBackend> {
        draw_network_view(
            width, height, announced, connection, peer_muted, self_muted, false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_network_view(
        width: u16,
        height: u16,
        announced: bool,
        connection: Connection,
        peer_muted: bool,
        self_muted: bool,
        show_settings: bool,
    ) -> Terminal<TestBackend> {
        let levels = input_levels();
        let output = output_levels();
        let latency = LatencyView {
            input: Some(8),
            output: Some(12),
        };
        let view = PlaybackView {
            state: PlaybackState::Ready,
            output_device: "Test Speakers",
            file_name: "",
            output_levels: &output,
            voices: &[],
            mode: RenderMode::Spatial,
            seat_labels: &[],
        };
        let network = NetworkView {
            peer: "127.0.0.1:7002",
            announced,
            connection,
            peer_muted,
            self_muted,
            own_seat: None,
            peer_seat: None,
            direction: None,
            conflict: false,
        };
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    &levels,
                    VisualMode::Spectrum,
                    "Test Microphone",
                    false,
                    show_settings,
                    Some(view),
                    Some(network),
                    latency,
                    false,
                )
            })
            .unwrap();
        terminal
    }

    fn draw_network_seats(
        own_seat: Option<u8>,
        peer_seat: Option<u8>,
        direction: Option<&'static str>,
    ) -> Terminal<TestBackend> {
        let levels = input_levels();
        let output = output_levels();
        let latency = LatencyView {
            input: Some(8),
            output: Some(12),
        };
        let view = PlaybackView {
            state: PlaybackState::Ready,
            output_device: "Test Speakers",
            file_name: "",
            output_levels: &output,
            voices: &[],
            mode: RenderMode::Spatial,
            seat_labels: &[],
        };
        let network = NetworkView {
            peer: "127.0.0.1:7002",
            announced: true,
            connection: Connection::Connected,
            peer_muted: false,
            self_muted: false,
            own_seat,
            peer_seat,
            direction,
            conflict: false,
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
                    false,
                    Some(view),
                    Some(network),
                    latency,
                    false,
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
    fn wide_playback_controls_layout() {
        insta::assert_snapshot!(
            draw_with(
                100,
                30,
                VisualMode::Spectrum,
                false,
                false,
                Some(PlaybackState::Ready)
            )
            .backend()
        );
    }

    #[test]
    fn wide_playback_settings_layout() {
        let voices = ["alice".to_string(), "bob".to_string()];
        insta::assert_snapshot!(
            draw_with_voices(
                100,
                30,
                VisualMode::Spectrum,
                false,
                true,
                Some(PlaybackState::Ready),
                &voices,
                &["R30\u{b0}", "L30\u{b0}"]
            )
            .backend()
        );
    }

    #[test]
    fn render_lists_voices_and_files_count_across_panels() {
        let voices = ["alice".to_string(), "bob".to_string()];
        let terminal = draw_with_voices(
            100,
            30,
            VisualMode::Spectrum,
            false,
            true,
            Some(PlaybackState::Ready),
            &voices,
            &["R30\u{b0}", "L30\u{b0}"],
        );
        let rendered = format!("{}", terminal.backend());
        let lines: Vec<&str> = rendered.lines().collect();
        let alice = lines
            .iter()
            .position(|l| l.contains("\u{25cb} alice"))
            .expect("alice stem in the participants panel");
        let bob = lines
            .iter()
            .position(|l| l.contains("\u{25cb} bob"))
            .expect("bob stem in the participants panel");
        assert!(alice < bob, "voices appear in CLI order");
        assert!(
            rendered.contains("files: 2"),
            "settings shows the voice count"
        );
        assert!(
            !rendered.contains("file: "),
            "no singular file: line with multiple voices"
        );
    }

    #[test]
    fn wide_voiceful_settings_shows_labels_and_full_render_line() {
        let voices = ["alice".to_string(), "bob".to_string()];
        let terminal = draw_with_voices(
            125,
            30,
            VisualMode::Spectrum,
            false,
            true,
            Some(PlaybackState::Ready),
            &voices,
            &["R30\u{b0}", "L30\u{b0}"],
        );
        let rendered = format!("{}", terminal.backend());
        assert!(
            rendered.contains("\u{25cb} alice R30\u{b0}"),
            "alice carries her seat label"
        );
        assert!(
            rendered.contains("\u{25cb} bob L30\u{b0}"),
            "bob carries his seat label"
        );
        assert!(
            rendered.contains("[s] render: spatial"),
            "the full render line fits at 125 columns"
        );
    }

    #[test]
    fn wide_playback_mic_error_layout() {
        insta::assert_snapshot!(
            draw_with(
                100,
                30,
                VisualMode::Spectrum,
                true,
                false,
                Some(PlaybackState::Ready)
            )
            .backend()
        );
    }

    #[test]
    fn wide_playback_output_error_layout() {
        insta::assert_snapshot!(
            draw_with(
                100,
                30,
                VisualMode::Spectrum,
                false,
                false,
                Some(PlaybackState::Error)
            )
            .backend()
        );
    }

    #[test]
    fn wide_playback_both_errors_layout() {
        insta::assert_snapshot!(
            draw_with(
                100,
                30,
                VisualMode::Spectrum,
                true,
                false,
                Some(PlaybackState::Error)
            )
            .backend()
        );
    }

    #[test]
    fn stacked_playback_amplitude_layout() {
        insta::assert_snapshot!(
            draw_with(
                81,
                54,
                VisualMode::Amplitude,
                false,
                false,
                Some(PlaybackState::Ready)
            )
            .backend()
        );
    }

    #[test]
    fn stacked_playback_amplitude_mic_error_layout() {
        insta::assert_snapshot!(
            draw_with(
                81,
                54,
                VisualMode::Amplitude,
                true,
                false,
                Some(PlaybackState::Ready)
            )
            .backend()
        );
    }

    #[test]
    fn stacked_playback_amplitude_output_error_layout() {
        insta::assert_snapshot!(
            draw_with(
                81,
                54,
                VisualMode::Amplitude,
                false,
                false,
                Some(PlaybackState::Error)
            )
            .backend()
        );
    }

    #[test]
    fn stacked_playback_amplitude_both_errors_layout() {
        insta::assert_snapshot!(
            draw_with(
                81,
                54,
                VisualMode::Amplitude,
                true,
                false,
                Some(PlaybackState::Error)
            )
            .backend()
        );
    }

    #[test]
    fn error_state_drives_both_title_and_controls() {
        let terminal = draw_with(
            100,
            30,
            VisualMode::Spectrum,
            false,
            false,
            Some(PlaybackState::Error),
        );
        let rendered = format!("{}", terminal.backend());
        let lines: Vec<&str> = rendered.lines().collect();
        assert!(
            lines[0].contains("(output error)"),
            "title must carry the output-error suffix"
        );
        assert!(
            lines[1..].iter().any(|l| l.contains("output error")),
            "controls must read `output error` from the same state, not `[p] play`"
        );
    }

    #[test]
    fn latency_lines_render_complete_in_the_wide_layout() {
        let terminal = draw_with(
            100,
            30,
            VisualMode::Spectrum,
            false,
            false,
            Some(PlaybackState::Ready),
        );
        let rendered = format!("{}", terminal.backend());
        assert!(rendered.contains("in 8 ms"), "in line must not truncate");
        assert!(rendered.contains("out 12 ms"), "out line must not truncate");
    }

    #[test]
    fn latency_lines_render_complete_in_the_stacked_layout() {
        let terminal = draw_with(
            81,
            54,
            VisualMode::Spectrum,
            false,
            false,
            Some(PlaybackState::Ready),
        );
        let rendered = format!("{}", terminal.backend());
        assert!(rendered.contains("in 8 ms"), "in line must not truncate");
        assert!(rendered.contains("out 12 ms"), "out line must not truncate");
    }

    #[test]
    fn wide_network_waiting_layout() {
        insta::assert_snapshot!(
            draw_with_network(150, 30, false, Connection::Waiting, false, false).backend()
        );
    }

    #[test]
    fn wide_network_announced_layout() {
        insta::assert_snapshot!(
            draw_with_network(150, 30, true, Connection::Connected, false, false).backend()
        );
    }

    #[test]
    fn wide_network_self_muted_layout() {
        insta::assert_snapshot!(
            draw_with_network(150, 30, true, Connection::Connected, false, true).backend()
        );
    }

    #[test]
    fn wide_network_peer_muted_layout() {
        insta::assert_snapshot!(
            draw_with_network(150, 30, true, Connection::Connected, true, false).backend()
        );
    }

    #[test]
    fn wide_network_settings_layout() {
        insta::assert_snapshot!(
            draw_network_view(150, 30, true, Connection::Connected, false, false, true).backend()
        );
    }

    #[test]
    fn wide_network_gone_layout() {
        insta::assert_snapshot!(
            draw_with_network(150, 30, true, Connection::Gone, false, false).backend()
        );
    }

    #[test]
    fn wide_network_seats_layout() {
        insta::assert_snapshot!(draw_network_seats(Some(0), Some(2), Some("L60\u{b0}")).backend());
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
