mod controls;
mod layout;
mod link_modal;
mod participants;
mod settings;
mod theme;
mod visual;

pub use layout::{
    DirectState, DirectView, LatencyView, OutputView, panels, render, visual_content,
};
pub use link_modal::LinkModalView;

pub(crate) fn single_line(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { '\u{FFFD}' } else { c })
        .collect()
}
