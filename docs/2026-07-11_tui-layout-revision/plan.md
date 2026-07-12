# Plan: Responsive spectrum-focused TUI layout

## Source
- Spec: `docs/2026-07-11_tui-layout-revision/spec.md`

## Overall validation
- `cargo test --all-targets` — all analyser, capture-capacity, app key-state, widget, geometry, and snapshot tests pass.
- `cargo clippy --all-targets -- -D warnings` — production and test code are warning-free.
- `cargo fmt --all -- --check` — all Rust code is formatted.
- `cargo run` with a working default microphone — resizing from roughly 100×30 to 81×54 switches from side-by-side to stacked and resumes the spectrum at its new width without a sustained blank or stale region; one analyser-reset blip when the effective bucket count changes remains accepted. Comma toggles Controls/Settings, Escape restores Controls, and `q` exits cleanly from either view with the terminal restored.

## Planning context
- The shared sample-rate-to-FFT-length policy belongs in `src/tuning.rs`: capture and spectrum analysis already depend on that module's window/ring parameters (`src/audio/capture.rs:8`, `src/dsp/spectrum.rs:7`), so this keeps the policy local without adding an `audio` → `dsp` dependency. The ring-capacity derivation stays private to capture at its sole allocation site (`src/audio/capture.rs:68-77`).
- Against the resolved Ratatui 0.30.2 dependency (`Cargo.lock:1416-1435`), its percentage solver with the spec's 60/20/20 constraints gives Spectrum 847 cells at terminal width 1412 and 848 at width 1413. At 1413 it assigns the odd remaining cell to the right panel (282/283), so the capped branch cannot reuse that result when implementing the specified Participants-first split.

## Tasks

### Task 1: Scale the retained analysis window with device rate

**Files**
- Modify: `src/tuning.rs`
- Modify: `src/dsp/spectrum.rs`
- Modify: `src/audio/capture.rs`
- Modify: `src/app.rs`

**Changes**
- Put the shared, pure sample-rate-to-FFT-length policy and shared 846-column visual cap in `src/tuning.rs`. Keep 4096 as the baseline/minimum, resolve from device rate only, and replace fixed-window assumptions in test fixtures with the resolved baseline length.
- Make `SpectrumAnalyser` use the resolved length for every window-dependent part of analysis named by the spec, while preserving its sample-rate-based construction interface to `src/app.rs:30-34`.
- Apply the shared visual cap independently of the existing Nyquist/minimum-bandwidth limit, and preserve rebuild-on-effective-count-change behaviour in `src/dsp/spectrum.rs:107-114`.
- Size the ring before stream construction to retain at least one resolved FFT window, with 16,384 samples as its minimum. Keep the capacity decision as pure private capture logic for hardware-free tests, and keep the callback and drop-incoming overflow path unchanged (`src/audio/capture.rs:77-126`).

**Tests** (`src/dsp/spectrum.rs`, `src/audio/capture.rs`, `src/app.rs`; unit)
- Assert the analyser resolves 4096 samples at 44.1/48 kHz, 8192 at 88.2/96 kHz, 16,384 at 176.4/192 kHz, and 32,768 at 352.8/384 kHz, with bin width never exceeding the baseline.
- Exercise the existing sine-to-bucket behaviour at a scaled high rate; prove 44.1 kHz caps at 846 display buckets, below-cap widths are unchanged, and resizing rebuilds only when the effective bucket count changes. At 192 kHz, directly prove the effective bucket limit and bucket edges use the resolved 16,384-sample bin width and retain the 10 kHz upper edge.
- Prove capture capacity remains 16,384 through a 16,384-sample FFT and grows to a full 32,768-sample window at 384 kHz. Retain the existing oldest-samples/drop-incoming overflow test.
- Keep the app's whole-backlog/latest-window, zero-width drain, and latched mic-error freeze behaviours passing with fixtures derived from the resolved 48 kHz window.

**Verification**
- `cargo test --all-targets dsp::spectrum::tests` — analyser sizing, bucket mapping, cap, envelope, and resize tests pass.
- `cargo test --all-targets audio::capture::tests` — capacity, conversion, channel, overflow, and error tests pass.
- `cargo test --all-targets app::tests` — backlog, zero-width drain, and mic-error freeze contracts pass with resolved windows.

### Task 2: Complete the responsive, selectable spectrum shell

**Files**
- Rename: `src/ui/room.rs` to `src/ui/participants.rs`
- Rename: `src/ui/menu.rs` to `src/ui/controls.rs`
- Delete: `src/ui/input_panel.rs`
- Modify: `src/ui/spectrum.rs`
- Modify: `src/ui/layout.rs`
- Modify: `src/ui/settings.rs`
- Modify: `src/ui/mod.rs`
- Modify: `src/app.rs`
- Delete: `src/ui/snapshots/resonance__ui__layout__tests__full_layout.snap`
- Delete: `src/ui/snapshots/resonance__ui__layout__tests__full_layout_mic_error.snap`
- Delete: `src/ui/snapshots/resonance__ui__layout__tests__minimum_size_layout.snap`
- Create: `src/ui/snapshots/resonance__ui__layout__tests__wide_controls_layout.snap`
- Create: `src/ui/snapshots/resonance__ui__layout__tests__stacked_controls_layout.snap`
- Create: `src/ui/snapshots/resonance__ui__layout__tests__wide_controls_mic_error_layout.snap`
- Create: `src/ui/snapshots/resonance__ui__layout__tests__minimum_controls_layout.snap`
- Create: `src/ui/snapshots/resonance__ui__layout__tests__wide_settings_layout.snap`
- Create: `src/ui/snapshots/resonance__ui__layout__tests__stacked_settings_layout.snap`

**Changes**
- Replace the current four rectangles with the spec's wide/stacked three-panel geometry after the existing 80×24 guard. Use widened aspect-ratio arithmetic, Ratatui's percentages below the cap, explicit capped allocation above it, and the specified odd-cell ownership. Derive the wide cap threshold and fixed bordered-panel width from the shared 846-column content cap plus the block's two horizontal border cells.
- Replace `input_inner()` with the single border-removing spectrum-content helper that reuses the visual cap from `src/tuning.rs` and centres capped content. Route both the analyser width query in `src/app.rs:81-89` and spectrum rendering through it.
- Replace Room and Call with the static Participants and Controls widgets. Fold the Input wrapper's title-switching behaviour from `src/ui/input_panel.rs:18-29` into `src/ui/spectrum.rs`, retitled exactly `Spectrum` / `Spectrum (mic error)`, while retaining the low-level bar renderer and its tests there.
- Add private app-owned right-panel state defaulting to Controls and make its complete key transitions independently testable. Act only on Crossterm Press events; do not enable keyboard enhancement flags; keep view changes independent of capture, analysis, envelope ticking, and the mic-error latch.
- Render either Controls or the existing read-only Settings widget in the shared right rectangle, preserving its single clipped device line. Preserve `App::frame()`'s resize-before-drain order and single latched mic-error observation (`src/app.rs:43-62`).
- Generate deterministic snapshot levels across each spectrum content width so no blank edge comes from a short fixture.

**Tests** (`src/ui/layout.rs`, direct geometry and TestBackend/insta snapshots; `src/app.rs`, unit; `src/ui/settings.rs` and `src/ui/spectrum.rs`, widget unit)
- Directly assert 81×54 stacked with 41/40 lower panels versus 82×54 wide; widened arithmetic on a maximum-size `Rect`; a 1412×24 wide split with a 847-cell Spectrum versus a 1413×24 capped split of 848/283/282; and a still-wider capped split with any odd remainder assigned to Participants.
- At the exact 849×566 stacked boundary, assert the bordered Spectrum spans the 849-cell top row, its inner rectangle is 847 cells wide, and its content is `Rect::new(1, 1, 846, 394)`, leaving the sole surplus inner cell on the right.
- Snapshot 100×30 wide and 81×54 stacked layouts in both Controls and Settings states, 100×30 Controls with `Spectrum (mic error)`, and the 80×24 minimum Controls layout. Retain the 79×24, 80×23, and zero-size fallback cases.
- For every row of the key table, assert both next view and loop outcome: comma from each view, Escape from each view, `q` from each view, and any other Press. Assert Repeat and Release variants of every recognised key are inert and continue.
- Prove a long device label is clipped on one line rather than wrapped in a narrow Settings rectangle. Keep the low-level eighth-block rendering tests unchanged in behaviour.

**Verification**
- `INSTA_UPDATE=always cargo test --all-targets ui::layout::tests` — create the six revised snapshots for inspection with no pending `.snap.new` files.
- `cargo test --all-targets ui::layout::tests` — responsive geometry and all revised snapshots pass without updates.
- `cargo test --all-targets app::tests` — the complete key matrix and existing frame/freeze contracts pass.
- `cargo test --all-targets ui::settings::tests` — Settings clipping passes.
- `cargo test --all-targets ui::spectrum::tests` — the retained bar-rendering contract passes.
- `cargo run` with a working default microphone — resizing from about 100×30 to 81×54 switches side-by-side to stacked and resumes the live spectrum at its new width without a sustained blank/stale region; `,` toggles both ways, `Esc` restores Controls, and `q` exits cleanly from either view.

## Implementation notes

The tasks above preserve the approved implementation plan as a historical reference. These notes record what actually landed and later product changes; where they differ, the current spec and code define behaviour.

### Initial implementation

- Task 1 landed in `ef55819`. The rate policy is the overflow-safe integer `fft_length()` in `src/tuning.rs`; the analyser resolves it from sample rate, and capture privately allocates `max(16,384, fft_length)` before stream construction.
- Task 2 landed in `ae3c9b2`. `ui::panels()` owns structural geometry and `ui::spectrum_content()` is shared by analyser sizing and rendering. The old Room, Call, and Input modules became Participants, Controls, and the bordered Spectrum widget.
- Ratatui 0.30.2 gives the last uncapped 1412-column layout `847/283/282`. At 1413 columns its native allocation is `848/282/283`, so the explicit capped branch deliberately changes this to `848/283/282` to give the odd remainder to Participants.
- The private app state defaults to Controls. Only Crossterm events reported as `Press` act; explicit Repeat and Release events for comma, Escape, and `q` remain inert.
- Two whole-branch reviews returned `SHIP` with no must-fix or should-fix findings. Follow-up review commits `6e9d43d` and `4b0086d` narrowed internal visibility and refreshed retained snapshot metadata.
- Automated validation passed 57 tests, Clippy with warnings denied, formatting, and diff checks. PTY acceptance against the real 48 kHz default input exercised wide Controls, wide Settings, stacked resize recovery, Escape, comma, clean exit from both views, and terminal restoration.
- The 32,768-sample FFT cost at 384 kHz remains unmeasured. The capture ring follows the specified sample-count rule, so retained time falls from about 341 ms at 48 kHz to about 85 ms at 384 kHz.

### Follow-up: remove the terminal minimum

- A post-implementation product decision removed the 80×24 minimum and the `terminal too small` fallback. Every non-zero terminal now renders the responsive panels and relies on Ratatui clipping; a zero-size frame remains a no-op.
- `ui::panels()` now returns `Panels` directly instead of encoding the removed fallback as `Option<Panels>`. The app still derives analyser width from `ui::spectrum_content()` and therefore naturally idles analysis when a tiny Spectrum has no inner columns.
- The 80×24 minimum snapshot and 79×24/80×23 fallback snapshots were replaced by naturally clipped 40×12 wide and 20×14 stacked snapshots. A 1×1 render is covered as a no-panic case.
- Follow-up validation passed 56 tests, Clippy with warnings denied, formatting, snapshot checks, and diff checks. A real-PTY smoke test rendered clipped panels at 40×12, resized to 20×14 with live spectrum blocks, then exited with terminal restoration.
