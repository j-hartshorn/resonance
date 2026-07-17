mod controls;
mod layout;
mod participants;
mod settings;
mod theme;
mod visual;

pub use layout::{LatencyView, NetworkView, PlaybackView, panels, render, visual_content};

pub(crate) fn single_line(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { '\u{FFFD}' } else { c })
        .collect()
}
