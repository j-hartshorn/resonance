# Research: Ratatui for Real-Time Audio TUI

## Scope
This document evaluates the [Ratatui](https://ratatui.rs/) library (specifically v0.30+) as a terminal interface framework for "Resonance" - a real-time spatial voice chat application. It covers rendering loop architecture, high-frequency render patterns (~30fps), layout strategies, built-in and custom widgets, sub-cell character resolution techniques, testing strategies, and performance optimisation.

## Summary
- **Immediate-Mode Core:** Ratatui uses immediate-mode rendering where the TUI is conceptually redrawn every frame. It keeps screen I/O incredibly efficient by comparing the current frame buffer with the previous one (buffer diffing) and sending the minimum necessary ANSI escape sequences.
- **Tick-Based Async Loops:** For real-time updates (~30fps), keyboard event loops must coexist with frame ticks. This is cleanly achieved via `tokio::select!` combining an interval timer (tick rate) with an asynchronous event stream (like `crossterm::EventStream`).
- **Flexible Layouts:** The nested constraint-based layout system is supplemented by manual coordinate construction. Absolute coordinate positioning within panel zones is trivially achieved by defining manual bounding rects or manipulating the raw buffer directly.
- **Custom Widget Potential:** Standard widgets like `BarChart` and `Sparkline` are too rigid for custom grouped spectrum visualisers. Direct rendering into the cell `Buffer` inside a custom `Widget` implementation provides maximum control and is highly performant.
- **Sub-Cell Pixel Resolution:** Smooth spectrum graphs and level bars are achievable using sub-cell characters. While Braille patterns (2x4 dots, U+2800-28FF) are excellent and natively supported, retro semigraphics such as **Sextants** (2x3 solid blocks, U+1FB00-1FB3B) and **Octants** (2x4 solid blocks, U+1CD00-1CDE5) provide true solid block resolution. Ghostty, Kitty, and WezTerm render these programmatically with zero cell-spacing gaps.
- **Testability:** Highly robust unit and integration testing is enabled by the virtual `TestBackend`. Screen layouts can be verified exactly using `assert_buffer_lines` or snapshot-tested via `insta`.

---

## 1. Core Architecture

Ratatui is built on an immediate-mode rendering architecture. Every draw cycle, the application defines the entire layout and widget tree from scratch, rather than retaining a stateful tree of components. 

### The Draw Loop
The entry point for drawing is `Terminal::draw()`, which takes a closure containing the rendering logic.

```rust
terminal.draw(|frame| {
    let area = frame.area();
    let paragraph = Paragraph::new("Hello Resonance!");
    frame.render_widget(paragraph, area);
})?;
```

The rendering pipeline involves three primary abstractions:
1. **`Backend`:** A trait abstraction over terminal manipulation libraries. Common backends are `CrosstermBackend` (highly recommended and standard), `TermionBackend`, `TermwizBackend`, and `TestBackend` (for testing).
2. **`Buffer`:** A flat 1D grid representation of the screen's terminal cells (`Cell`). Every cell records its character symbol, foreground/background colour, and styling modifiers.
3. **`Frame`:** An ephemeral handle passed to the render closure, providing layout metadata (screen area) and methods to render widgets into the active buffer.

During `terminal.draw()`, Ratatui clears the current buffer, invokes the user closure to populate it, compares the new buffer with the previous frame's buffer (buffer diffing), and writes the minimum required ANSI sequence changes to stdout via the active `Backend`.

### High-Frequency Coexistence Loop (~30fps)
Resonance requires real-time frequency-spectrum spectrum visualisations running at roughly 30fps. In standard CLI apps, event reading is blocking. To prevent keyboard events from starving or stalling the 30fps rendering ticks, a polling pattern or async event-loop must be used.

#### Synchronous Event Polling (Crossterm)
```rust
use std::time::{Duration, Instant};
use crossterm::event::{self, Event, KeyCode};
use ratatui::DefaultTerminal;

fn run_sync_loop(mut terminal: DefaultTerminal) -> Result<(), Box<dyn std::error::Error>> {
    let tick_rate = Duration::from_millis(33); // ~30fps
    let mut last_tick = Instant::now();

    loop {
        // Redraw at ~30fps
        terminal.draw(|f| {
            render_app(f);
        })?;

        // Wait for input until the next frame boundary
        let timeout = tick_rate
            .checked_sub(last_tick.elapsed())
            .unwrap_or(Duration::from_secs(0));

        if event::poll(timeout)? {
            if let Event::Key(key) = event::read()? {
                if key.code == KeyCode::Char('q') {
                    break;
                }
                handle_key_input(key);
            }
        }

        if last_tick.elapsed() >= tick_rate {
            update_audio_decay_and_state();
            last_tick = Instant::now();
        }
    }
    Ok(())
}
```

#### Asynchronous Event Loop (Tokio Select)
Combining frame rendering and user interactions asynchronously prevents main thread blocking.

```rust
use std::time::Duration;
use crossterm::event::{Event, EventStream, KeyCode};
use futures::StreamExt;
use ratatui::DefaultTerminal;
use tokio::time::interval;

async fn run_async_loop(mut terminal: DefaultTerminal) -> Result<(), Box<dyn std::error::Error>> {
    let mut interval = interval(Duration::from_secs_f32(1.0 / 30.0));
    let mut events = EventStream::new();

    loop {
        tokio::select! {
            _ = interval.tick() => {
                // Ticker frame: Update audio state decays, then draw TUI
                update_audio_decay_and_state();
                terminal.draw(|f| render_app(f))?;
            }
            Some(Ok(event)) = events.next() => {
                if let Event::Key(key) = event {
                    if key.code == KeyCode::Char('q') {
                        break;
                    }
                    handle_key_input(key);
                }
            }
        }
    }
    Ok(())
}
```

---

## 2. Layout System

Ratatui's layout system relies on dividing space geometrically using a grid of boxes. 

### Constraints and Nested Layouts
The primary tool is `Layout`, which takes an `Area` (`Rect`) and partitions it into smaller slices based on an array of `Constraint` options:
- `Constraint::Percentage(n)`: Slices a fixed percentage of the parent area.
- `Constraint::Length(n)`: Allocates a precise number of cells.
- `Constraint::Min(n)` and `Constraint::Max(n)`: Dynamic bounds.
- `Constraint::Fill(n)`: Equally distributes remaining unallocated space.

To create complex dashboard arrangements, layouts can be recursively nested:

```rust
use ratatui::layout::{Constraint, Direction, Layout, Rect};

fn render_layout(frame: &mut Frame) {
    // 1. Divide screen into vertical segments: top room panel, bottom stats/menu
    let outer_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(70), Constraint::Percentage(30)])
        .split(frame.area());

    // 2. Subdivide top panel horizontally into standard menu and spatial room
    let room_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(25), Constraint::Percentage(75)])
        .split(outer_chunks[0]);
        
    // Render room panel inside room_chunks[1]
}
```

### Absolute and Floating Positioning
Resonance requires a "room" panel showing 6 seats arranged in a hexagon with small elements rendered around them. The standard `Layout` splitter is too coarse for positioning elements at arbitrary coordinates. 

To solve this, coordinate geometries can be constructed manually, or rendered using the raw `Buffer` directly.

#### Manual Rect Assembly
An arbitrary floating rectangle can be instantiated directly and passed to `frame.render_widget`:

```rust
let floating_area = Rect {
    x: parent_area.x + 10,
    y: parent_area.y + 5,
    width: 12,
    height: 4,
};
frame.render_widget(Paragraph::new("Seat 1").block(Block::bordered()), floating_area);
```

#### Overlapping and Floating Overlays
If a panel (like a floating settings dropdown or contextual menu) needs to sit *on top* of existing drawings, standard widgets will collide or leave artifacts. Ratatui solves this using the `Clear` widget, which paints a layer of blank spaces directly into the buffer, wiping out anything below it.

```rust
// Render background room elements
frame.render_widget(RoomView::new(), parent_area);

// Overlap floating settings box in the centre
let popup_area = Rect::new(parent_area.width / 4, parent_area.height / 4, 30, 10);
frame.render_widget(Clear, popup_area); // Wipes background cells clean
frame.render_widget(SettingsMenu::new(), popup_area); // Paints on top
```

---

## 3. Relevant Built-In Widgets

Ratatui contains several built-in visualizers. We assess their viability for the Resonance spatial spectrum displays:

| Widget | Strengths | Weaknesses / Limitations | Suitability for Resonance |
| :--- | :--- | :--- | :--- |
| **`BarChart`** | Natively renders values side-by-side using eighth blocks. Easy configuration. | Rigid layout. Only displays vertical bars spanning the bottom of the bounding area. No grouping, no custom placement. | **Low.** Cannot be grouped into seat panels easily without making each bar its own widget. |
| **`Sparkline`** | Highly compact, horizontal trend tracker. Ideal for compact history lines. | Renders data left-to-right (history-over-time). Cannot display multi-band real-time frequency snapshots. | **Low.** Excellent for general audio throughput graphs, but useless for multi-band frequency levels. |
| **`Chart`** | Draws lines, points, and coordinate elements on a floating 2D axis. | Intended for scatter plots. Heavy float-to-coordinate calculations. Difficult to draw filled, grouped column spectrums. | **Medium.** Good for simple oscilloscope line rendering, but inefficient for bar columns. |
| **`Canvas`** | Infinite 2D grid allowing precise rendering of lines, circles, and custom shapes. | High rendering and projection overhead. Coordinates must be translated to the pixel grid manually. | **High.** Provides excellent flexibility for drawing a circular spatial soundstage with custom pixel shapes. |

### Canvas Marker Options
The `Canvas` widget uses a `Marker` enum to determine its rasterisation resolution inside each cell:
- `Marker::Braille`: Maps each character cell to a 2x4 dot grid. High resolution, but renders as disjoint dots ("dotty") rather than a solid block.
- `Marker::HalfBlock`: Maps each cell to a 1x2 solid pixel grid (upper half `▀`, lower half `▄`). Smooth and solid but low vertical resolution.
- `Marker::Dot`: Maps pixels to a single solid point per cell. High pixel spacing.
- `Marker::Bar` (New in v0.30.0, replaces previous `Marker::Block` behavior): Renders cells using half blocks. Solid and uniform.

---

## 4. Writing Custom Widgets

Custom widgets in Ratatui provide maximum performance and flexibility. Creating a custom widget requires implementing the `Widget` or `StatefulWidget` trait and rendering directly into the buffer cells.

### The `Widget` Trait
The `Widget` trait is stateless:

```rust
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::Widget;

pub struct SpectrumBar {
    pub levels: Vec<u8>, // Scaled 0 to 8
}

impl Widget for SpectrumBar {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.height == 0 || area.width == 0 {
            return;
        }

        // Directly modify cells in our designated box area
        for (i, level) in self.levels.iter().take(area.width as usize).enumerate() {
            let x = area.x + i as u16;
            let bar_height = (*level as u16).min(area.height);

            for offset in 0..bar_height {
                let y = area.y + area.height - 1 - offset;
                let cell = buf.get_mut(x, y);
                cell.set_symbol("█"); // Fill with full solid block
            }
        }
    }
}
```

### The `StatefulWidget` Trait
Use `StatefulWidget` if the widget needs to track state across frames (e.g., decaying peaks, peak hold markers, scroll positions):

```rust
use ratatui::widgets::StatefulWidget;

pub struct DecayingSpectrum {
    pub levels: Vec<u8>,
}

pub struct DecayingSpectrumState {
    pub active_peaks: Vec<u8>,
    pub decay_timers: Vec<u8>,
}

impl StatefulWidget for DecayingSpectrum {
    type State = DecayingSpectrumState;

    fn render(self, area: Rect, buf: &mut Buffer, state: &mut Self::State) {
        // Render visual bar, while mutating and applying decay to state.active_peaks
    }
}
```

---

## 5. Sub-Cell Character Inventory

Standard terminal characters have a 1:1 cell ratio. By utilizing sub-cell character blocks, we can achieve significantly higher visual resolution for spectrum level meters.

The following table indexes all Unicode semigraphics blocks useful for smooth level bars:

| Semigraphic Type | Unicode Range | Cell Resolution | Visual Style | Ratatui Exposure | Font/Terminal Support |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Vertical Eighth Blocks** | `U+2581..U+2588` | 1 x 8 | Solid column | `symbols::block::NINE_LEVELS` | **Universal** (iTerm2, Terminal.app, Ghostty, Kitty, WezTerm) |
| **Horizontal Eighth Blocks** | `U+258F..U+2589` | 8 x 1 | Solid row | `symbols::block::left::NINE_LEVELS` | **Universal** |
| **Half Blocks** | `U+2584`, `U+2580` | 1 x 2 | Solid top/bottom | Natively mapped | **Universal** |
| **Shade Blocks** | `U+2591..U+2593` | N/A (Texture) | Dither texture | `symbols::block::LIGHT_SHADE` etc. | **Universal** (25%, 50%, 75% densities) |
| **Braille Patterns** | `U+2800..U+28FF` | 2 x 4 | Dot grid (256 variations) | `symbols::braille` module | **Excellent** (Natively drawn by Ghostty, Kitty, WezTerm; supported by standard fonts) |
| **Sextants** | `U+1FB00..U+1FB3B` | 2 x 3 | Solid pixel grid | None (Must map manually) | **Excellent in Modern Terminals** (Ghostty, Kitty, WezTerm native; fails in Terminal.app) |
| **Octants** | `U+1CD00..U+1CEAF` | 2 x 4 | Solid pixel grid | None (Must map manually) | **Modern Only** (Ghostty, WezTerm native; requires Unicode 16.0 fonts) |

### 1. Eighth Block Levels
Using `U+2581` (` `) through `U+2588` (`█`) allows rendering 8 discrete fractional heights within a single character cell. This is the standard, safest mechanism for smooth audio bars, supported by every font on macOS.

### 2. Braille Patterns (U+2800-28FF)
Allows drawing 2x4 pixel graphs in a single cell, enabling high-resolution curves.
**Limitation:** Braille is visually "dotty". It does not look like a solid bar, but represents an excellent fallback for waveform charts.

### 3. Sextants (U+1FB00-1FB3B)
Sextants divide a single cell into a 2x3 solid pixel grid (6 sub-regions), providing true solid-pixel horizontal and vertical resolution.

#### Manual Sextant Mapping Algorithm
Because 4 of the 64 possible combinations already existed in earlier Unicode blocks, the "Symbols for Legacy Computing" block only defines the remaining 60 states. To construct an arbitrary 2x3 grid:
1. Label the 6 pixel regions as bits:
   - `Bit 0 (weight 1)`: Top-Left
   - `Bit 1 (weight 2)`: Top-Right
   - `Bit 2 (weight 4)`: Mid-Left
   - `Bit 3 (weight 8)`: Mid-Right
   - `Bit 4 (weight 16)`: Bottom-Left
   - `Bit 5 (weight 32)`: Bottom-Right
2. Sum the weights to construct a 6-bit integer $V$ (from $0$ to $63$).
3. Identify pre-existing characters:
   - $V = 0 \implies$ Space (` `) $\implies$ `U+0020`
   - $V = 21 \implies$ Left Half Block (`▌`, bits 0, 2, 4 active) $\implies$ `U+258C`
   - $V = 42 \implies$ Right Half Block (`▐`, bits 1, 3, 5 active) $\implies$ `U+2590`
   - $V = 63 \implies$ Full Block (`█`, all active) $\implies$ `U+2588`
4. For all other values, offset the index based on how many skipped values lie below $V$:

```rust
fn get_sextant_char(val: u8) -> &'static str {
    // val must be 0..=63
    match val {
        0 => " ",
        21 => "▌",
        42 => "▐",
        63 => "█",
        v => {
            let skip_count = if v > 42 {
                3
            } else if v > 21 {
                2
            } else {
                1
            };
            // Map directly to Unicode Symbols for Legacy Computing starting at U+1FB00
            let codepoint = 0x1FB00 + (v - skip_count) as u32;
            // Return pre-allocated static str or convert to char
            // For simplicity, we can yield static matches or build them dynamically:
            // std::char::from_u32(codepoint).unwrap_or(' ')
            "𜰀" // Placeholder - in practice, convert codepoint directly
        }
    }
}
```

### 4. Octants (U+1CD00-1CEAF)
Octants represent a 2x4 solid pixel grid (8 sub-regions) providing maximum vertical detail. These were introduced in Unicode 16.0 (September 2024).

### Real-World Terminal and Font Support
Because these characters are historically rare, support varies across macOS terminal emulators and fonts:

- **Ghostty:** Renders 100% of the important Sextants and 99% of Octants natively. It draws the vector paths directly onto the GPU buffer, bypassing font fallback.
- **Kitty:** Renders 84% of Sextants and 63% of Octants natively. Excellent programmatic support.
- **WezTerm:** Programmatically rasterises Sextants and Octants by default when `config.custom_block_glyphs = true`. No gaps or misalignment.
- **iTerm2:** Does NOT render Sextants or Octants programmatically. It relies strictly on standard text/font rendering.
- **Terminal.app (macOS):** No programmatic support. Characters show up as empty glyph boxes unless a supported fallback font is configured.

#### Supported Fonts
If a terminal relies on font fallback (such as iTerm2 or Terminal.app), the user *must* configure one of the following fonts containing the SLC blocks:
1. **JuliaMono:** Outstanding, actively maintained monospace font. Supports both Sextants (U+1FB00) and Unicode 16.0 Octant Supplement characters.
2. **Cascadia Code:** (v2404.03 or later) Includes complete coverage of legacy computing and supplement blocks.
3. **Iosevka:** Highly customisable font with support for legacy computing.
4. **GNU Unifont:** Fallback bitmap font. Renders everything but lacks vector styling.

---

## 6. Testing

Ratatui's architectural decoupling makes testing TUI layouts and custom widgets incredibly robust.

### `TestBackend` Layout Assertions
The `TestBackend` renders characters directly to an in-memory buffer. This allows asserting on the exact characters drawn at specific coordinates.

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use ratatui::widgets::Paragraph;

    #[test]
    fn test_spectrum_widget() {
        let backend = TestBackend::new(10, 3);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal.draw(|f| {
            let custom_bar = SpectrumBar { levels: vec![1, 2, 3] };
            f.render_widget(custom_bar, f.area());
        }).unwrap();

        // Assert cell state by coordinates (x, y)
        let buffer = terminal.backend().buffer();
        
        // Let's assume height 3, bar levels 1, 2, 3
        // Column 0 height 1 -> bottom row filled
        assert_eq!(buffer[(0, 2)].symbol(), "█");
        assert_eq!(buffer[(0, 1)].symbol(), " ");
        
        // Assert complete block lines
        terminal.backend().assert_buffer_lines([
            "  █       ",
            " ██       ",
            "███       ",
        ]);
    }
}
```

### Snapshot Testing with `insta`
Rather than writing fragile manual cell coordinate assertions, we can use [insta](https://insta.rs/) to capture complete buffer layout snapshots.

```rust
#[test]
fn test_complex_layout_snapshot() {
    let backend = TestBackend::new(40, 10);
    let mut terminal = Terminal::new(backend).unwrap();

    terminal.draw(|f| {
        render_room_view(f);
    }).unwrap();

    // Export terminal buffer as a formatted string representation
    let mut render_string = String::new();
    let buffer = terminal.backend().buffer();
    
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            let cell = &buffer[(x, y)];
            render_string.push_str(cell.symbol());
        }
        render_string.push('\n');
    }

    // Save and compare against an expected local snapshot file (.snap)
    insta::assert_snapshot!(render_string);
}
```

---

## 7. Performance Optimisation

Real-time audio TUIs are vulnerable to high CPU usage, particularly when rendering animations at 30fps. High CPU overhead in the terminal can steal critical execution slices from the real-time audio threads, causing audio buffer underruns and pops.

### 1. Buffer Diffing Exploitation
Ratatui only redraws terminal cells that change between frames. 
- **Avoid clearing the terminal:** Never call `Terminal::clear()` in your draw loop. This forces a complete screen rewrite. Ratatui's standard `Terminal::draw()` logic is built for optimal incremental painting.
- **Static background elements:** Minimise changes to surrounding borders and static text panels. If only the audio meter bar updates, the terminal will render at negligible cost.

### 2. High-Frequency Tick Decoupling
An audio processing callback can fire hundreds of times per second (e.g., 128 samples per buffer at 48kHz = 375 updates/sec). **Do not trigger a TUI redraw on every audio update.**
- **Thread Separation:** Keep audio threads and TUI threads strictly isolated.
- **Lock-Free Sharing:** Share frequency data using lock-free atomics or ring buffers. The audio thread writes to these variables; the TUI thread polls them on its own steady 30fps timer.
- **Peak Decay Offloading:** Run decaying peak logic inside the TUI tick function, not the audio thread.

### 3. Layout Caching
Constructing and parsing constraints (`Layout::split()`) can incur overhead. Ratatui includes layout caching by default. Keep layout layouts identical when the frame dimensions do not change to prevent wasteful layout re-evaluations.

---

## Key References
- [Ratatui Official FAQ](https://ratatui.rs/faq/): Documents special character fallback issues and fonts.
- [Are We Legacy Computing Yet?](https://arewelegacycomputingyet.com/): Up-to-date terminal coverage analysis of U+1FB00 blocks and supplement octants.
- [WezTerm Custom Block Glyphs Configuration](https://wezterm.org/config/lua/config/custom_block_glyphs.html): Details WezTerm's direct vector-rasterisation settings.
- [Unicode symbols/braille breaking changes](https://github.com/ratatui/ratatui/blob/main/BREAKING-CHANGES.md): Detail on `v0.30.0` breaking changes.
