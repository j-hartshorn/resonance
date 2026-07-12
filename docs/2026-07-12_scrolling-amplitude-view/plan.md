# Plan: Scrolling amplitude view

## Source
- Spec: `docs/2026-07-12_scrolling-amplitude-view/spec.md`

## Overall validation
- `cargo test --all-targets` — adapter, app key/frame, widget, geometry, and snapshot tests pass.
- `cargo clippy --all-targets -- -D warnings` — warning-free.
- `cargo fmt --all -- --check` — formatted.
- `cargo run` with a working default microphone — `,` opens Settings showing `[v] visual: spectrum`; `v` switches the panel to ` Amplitude ` with bottom-anchored bars scrolling right to left, roughly a second visible at the panel width; `v` toggles back and the spectrum resumes. Activity Monitor comparison between modes as a CPU sanity check (not gated). `q` exits cleanly.

## Planning context
- Verification conventions come from the prior plan: full-target test/clippy/fmt commands and insta blessing via `INSTA_UPDATE=always` (`docs/2026-07-11_tui-layout-revision/plan.md`, `docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md`).
- `App` constructs a one-bucket analyser at startup (`src/app.rs:45`). Once resize moves inside `tick(width)` — after the frame's pushes — first-frame correctness depends on the spec's window-preserving rebuild, so the seam and the preservation are one atomic task, tested through the trait rather than the outgoing `resize_to` interface.
- The app's key-matrix tests (`src/app.rs:230-268`) enumerate recognised keys generically; `v` needs mode-aware expectations per view rather than joining the generic inert list.
- The frozen state is `App`'s latch, observed once per `frame()` (`src/app.rs:83-87`) — the frozen-toggle test must set the error slot, run a frame to latch, then press `v`.
- `Box<dyn Visualiser>` exposes no adapter identity; adapter swaps are asserted behaviourally (amplitude returns exactly `width` levels, spectrum returns `effective_buckets(width)`; a fresh adapter starts cold), not by downcasting.
- The Settings widget test asserts the second content row is blank (`src/ui/settings.rs:38-43`); the new `[v] visual:` line changes that assertion.
- `ui::render()`'s TestBackend `draw()` fixture and the `Settings::new` call site change with the mode parameter (`src/ui/layout.rs:119-130`, `src/ui/layout.rs:105`).
- Snapshot filenames derive from the `ui::layout::tests` module path of the `insta::assert_snapshot!` calls (`src/ui/layout.rs:191-212`, `src/ui/snapshots/`), so the widget-file rename does not churn existing snapshot files.
- Real speech previously measured raw bucket powers around 1e-4 to 1e-3; full-scale test sines are nothing like reality, and the Python PTY harness pattern is available for calibrating the amplitude mapping (`docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md`).

## Tasks

Every task follows strict red-green TDD:

1. **Red** — write the task's tests first, from the behaviours listed under **Tests**. Run them and watch each fail, and confirm it fails *for the right reason* (the missing behaviour, not a typo or compile error in the test itself).
2. **Green** — write the minimum implementation that makes the failing tests pass. Do not implement ahead of the tests; if code seems needed that no test forces, add the missing test first or leave the code out.
3. **Refactor** — with the suite green, tidy names, remove duplication, and shrink visibility. Run the suite again; it must stay green.
4. Only then run the task's **Verification** commands and commit. One task, one commit.

Where a task has no new behavioural test (3, the rename; 8, calibration), the discipline applies in its verification form: run the named checks before and after, and treat any unexpected diff as a failure to investigate. Snapshot blessing (task 6) happens only after the widget-level tests have gone red then green, and every blessed diff is inspected line by line — never bless to make a failure go away.

### Task 1: `Visualiser` trait with `SpectrumAnalyser` as its first adapter

**Files**
- Modify: `src/dsp/mod.rs`
- Modify: `src/dsp/spectrum.rs`

**Changes**
- Add the `Visualiser` trait and `VisualMode` enum (`Spectrum` default, `Amplitude`) to `src/dsp/mod.rs`, with the contract from the spec's seam section.
- `SpectrumAnalyser` implements the trait: `tick(width)` rebuilds internally when the effective bucket count changes and copies the sample window across the rebuild (lengths always match — the window depends only on sample rate, `src/dsp/spectrum.rs:27`); `tick(0)` neither resizes nor runs the FFT and returns an empty slice.
- The analyser's existing public interface is untouched; `App` still uses it. Existing dsp tests that exercise `resize_to` directly are reshaped to go through the trait.

**Tests** (`src/dsp/spectrum.rs`, unit, through the trait)
- After pushing a known signal, `tick` at a changed width produces the same levels as a fresh analyser at that width holding the same window — the window survives, the envelope reset stays accepted.
- `tick` at an unchanged width does not rebuild (existing decay/chunked-push behaviour preserved where the interface moved).
- `tick(0)` performs no analysis and returns empty; a following non-zero `tick` sees samples pushed before the zero tick (zero-width recovery).

**Verification**
- `cargo test --all-targets` — dsp suite passes; app behaviour unchanged.

### Task 2: Put `App` on the seam

**Files**
- Modify: `src/app.rs`
- Modify: `src/dsp/spectrum.rs`

**Changes**
- `App` gains `mode` (default `Spectrum`), `visualiser: Box<dyn Visualiser>`, and retained `sample_rate`; `frame()` collapses to frozen check → drain/push → `levels = tick(width)`, removing the pre-drain resize call (`src/app.rs:88-90`). Zero width still drains and pushes.
- `resize_to` leaves the analyser's public interface now that nothing outside `tick(width)` needs it.

**Tests** (`src/app.rs`, unit)
- A fresh `App` starts in `VisualMode::Spectrum`.
- The existing whole-backlog, zero-width drain, and latched-freeze contracts pass reshaped to the collapsed `frame()`.

**Verification**
- `cargo test --all-targets` — app and dsp suites pass; no behaviour change.

### Task 3: Rename the visual panel surface

**Files**
- Rename: `src/ui/spectrum.rs` to `src/ui/visual.rs`
- Modify: `src/tuning.rs`
- Modify: `src/dsp/spectrum.rs`
- Modify: `src/ui/layout.rs`
- Modify: `src/ui/mod.rs`
- Modify: `src/app.rs`

**Changes**
- Pure rename, no behaviour change: `SPECTRUM_CONTENT_CAP` → `VISUAL_CONTENT_CAP` (`src/tuning.rs:4`), `panels().spectrum` → `panels().visual`, `spectrum_content()` → `visual_content()`, the widget file and widget names generalised, re-exports (`src/ui/mod.rs:7`) and all use sites updated. Spectrum-specific DSP names stay.

**Tests**
- Existing tests updated for names only; no new tests.

**Verification**
- `cargo test --all-targets` — passes with no pending `.snap.new` files.
- `git diff --exit-code -- src/ui/snapshots` — no checked-in snapshot was modified, proving the rename changed no rendered output.

### Task 4: Derive the panel title from the mode

**Files**
- Modify: `src/ui/visual.rs`
- Modify: `src/ui/layout.rs`
- Modify: `src/app.rs`

**Changes**
- The visual panel widget takes the mode; its title derives from it (` Spectrum ` / ` Amplitude `) with the existing ` (mic error)` suffix behaviour. `ui::render()` takes the mode and passes it through; `App` supplies its mode. Rendered output unchanged while the mode is always `Spectrum`.

**Tests** (`src/ui/visual.rs`, widget unit)
- Title strings for all four mode × mic-error combinations.

**Verification**
- `cargo test --all-targets` — passes.
- `git diff --exit-code -- src/ui/snapshots` — existing snapshots unchanged.

### Task 5: `AmplitudeMeter` behind the seam

**Files**
- Create: `src/dsp/amplitude.rs`
- Modify: `src/dsp/mod.rs`
- Modify: `src/tuning.rs`

**Changes**
- `AmplitudeMeter` implementing `Visualiser` per the spec's amplitude adapter section: O(1) state with O(samples) sum-of-squares work on push; per-tick RMS mapped by `(AMPLITUDE_GAIN * rms.powf(AMPLITUDE_GAMMA)).clamp(0.0, 1.0)`; a tick with no newly pushed samples repeats the previous level rather than inserting false silence between capture callbacks; history capped at `VISUAL_CONTENT_CAP` with oldest evicted; `tick(width)` returns exactly `width` levels zero-padded at the oldest end; `tick(0)` leaves accumulator and history untouched.
- `AMPLITUDE_GAIN` / `AMPLITUDE_GAMMA` in `src/tuning.rs`, documented in the existing knob style. Provisional values; calibrated in Task 8. The user-approved Task 8 acceptance adjustment adds `AMPLITUDE_FLOOR` and smooth subtract/rescale mapping after the raw gain/gamma mapping.
- Not yet reachable from the UI — acceptable within the single PR; it compiles and is fully tested through the trait.

**Tests** (`src/dsp/amplitude.rs`, unit, through the trait)
- A constant known signal maps to the derivable level; pushed silence gives zero; a tick with no new samples repeats the previous level; chunked pushes match a single push.
- Two ticks over different slices produce two history entries in order, newest at the last index; shrinking the width returns the newest suffix; widening reveals retained older entries behind the zero-padding; exact-width zero-padded return below and at the cap; eviction beyond the cap.
- `tick(0)` returns empty, preserves the accumulator (the next non-zero tick's RMS spans the gap), and does not advance history.

**Verification**
- `cargo test --all-targets` — amplitude suite passes.

### Task 6: Mode-aware Settings line and amplitude snapshots

**Files**
- Modify: `src/ui/settings.rs`
- Modify: `src/ui/layout.rs`
- Modify: `src/ui/snapshots/resonance__ui__layout__tests__wide_settings_layout.snap`
- Modify: `src/ui/snapshots/resonance__ui__layout__tests__stacked_settings_layout.snap`
- Create: `src/ui/snapshots/resonance__ui__layout__tests__wide_amplitude_settings_layout.snap`
- Create: `src/ui/snapshots/resonance__ui__layout__tests__wide_amplitude_mic_error_layout.snap`

**Changes**
- Settings gains the second line `[v] visual: spectrum` / `[v] visual: amplitude` below the device line, driven by the mode `ui::render()` already receives. The key does nothing yet — accepted intermediate state within the single PR; Task 7 wires it.

**Tests** (`src/ui/settings.rs`, widget; `src/ui/layout.rs`, snapshots)
- Settings widget shows the visual line and still clips long device labels on one line (replacing the blank-second-row assertion, `src/ui/settings.rs:38-43`).
- Snapshots: both settings snapshots re-blessed with the new line; wide amplitude + Settings snapshot shows the ` Amplitude ` title and `visual: amplitude` value; wide amplitude mic-error snapshot shows ` Amplitude (mic error) `.

**Verification**
- `INSTA_UPDATE=always cargo test --all-targets ui::layout::tests` — bless the two revised and two new snapshots for inspection.
- `cargo test --all-targets` — full suite passes without pending snapshot updates.

### Task 7: The `v` toggle

**Files**
- Modify: `src/app.rs`

**Changes**
- `on_key`: `v` pressed in the Settings view while not frozen toggles `mode` and replaces the boxed adapter with a fresh instance built from the mode and `sample_rate`; `v` in Controls falls through to the existing catch-all; `v` after the latch is inert per the spec.

**Tests** (`src/app.rs`, unit)
- `v` in Settings toggles both directions; the swap is observed behaviourally — a frame in amplitude mode yields exactly `width` levels where spectrum mode yields `effective_buckets(width)`, and toggling back re-attacks from silence (cold adapter).
- `v` in Controls is inert; `v` Repeat/Release events are inert; the existing key matrix keeps its expectations.
- Error set → frame latches → Settings → `v`: mode, adapter, and frozen levels all unchanged; a frozen app in amplitude mode neither drains nor ticks; an amplitude-mode frame drains the whole backlog.

**Verification**
- `cargo test --all-targets` — app suite passes.

### Task 8: Calibrate the amplitude mapping and accept manually

**Files**
- Modify: `src/tuning.rs`
- Modify: `src/dsp/amplitude.rs`
- Modify: `src/app.rs` (rustfmt-only)
- Modify: `docs/2026-07-12_scrolling-amplitude-view/spec.md`
- Modify: `docs/2026-07-12_scrolling-amplitude-view/plan.md`

**Changes**
- Calibrate `AMPLITUDE_GAIN` / `AMPLITUDE_GAMMA` against real speech and land the chosen values. Calibrated means: normal speech at a typical mic distance produces visibly varying columns in the mid range — neither blank nor pinned at full height. Visual inspection during the manual run decides; the PTY/block-glyph measurement harness (`docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md:24-26`) is the fallback if inspection is inconclusive.
- Live acceptance kept `AMPLITUDE_GAIN = 3.5` and `AMPLITUDE_GAMMA = 0.5`. At the user's request, add the approved smooth mapped-level floor at `AMPLITUDE_FLOOR = 0.10`: levels at or below the floor become zero; higher levels subtract the floor and rescale continuously to `0..1`.
- Record that the 120-column/s scroll was accepted for this slice but observed as too fast and stuttery; a decoupled scroll-rate accumulator remains follow-up work.
- Apply rustfmt's pending assertion-only formatting from Tasks 5 and 7 so the required formatting gate passes.

**Tests**
- Meter expectations continue to derive from tuning constants (`docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md`, "tests derive from tuning.rs"), so retuning must not break them.
- Through `Visualiser`, values below and at the floor map to zero, while a value above it follows the smooth subtract/rescale formula rather than a hard gate.

**Verification**
- `cargo test --all-targets`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --all -- --check` — clean.
- Manual acceptance per the spec's manual step: toggle both ways with live speech, confirm scroll direction, the roughly one-second window, and the calibration criterion above; sanity-check CPU between modes.
