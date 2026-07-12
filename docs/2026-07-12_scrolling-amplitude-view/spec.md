# Spec: Scrolling amplitude view

## Context

The visual panel renders a live FFT spectrum: `App::frame()` drains the mic ring into `SpectrumAnalyser` and runs an at-least-4,096-point FFT every tick, 120 times a second (src/app.rs:83-103). That's the dominant analysis cost of the app, and it runs whether or not anyone needs spectral detail.

This slice adds a cheaper alternate visualisation: total amplitude per tick, scrolling right to left, with the newest value at the right edge. Computing an RMS is O(samples drained) — a few hundred multiply-adds per tick in 48 kHz steady state — versus a full FFT, so the amplitude mode gives a usable live meter at a fraction of the analysis cost.

The mode is switchable from the Settings view, with the spectrum remaining the default. There is currently no interactive settings mechanism (src/ui/settings.rs shows a read-only device label), and no seam between the app loop and the analyser — `App` hard-codes `SpectrumAnalyser` and its width-resize rule. Introducing both is the structural work of this slice: a `Visualiser` trait with two adapters, and a first interactive setting.

## Goals

- An amplitude mode that renders per-tick RMS as bottom-anchored bar columns, newest at the right edge, scrolling left — roughly one second visible at typical panel widths. A smooth display floor leaves the quietest input blank.
- Pressing `v` while the Settings view is open toggles between spectrum and amplitude live; Settings displays the current value. Spectrum is the default on every launch.
- Amplitude mode performs no FFT or spectral work at all: its per-tick analysis cost is O(samples drained). This is the guaranteed outcome; the end-to-end CPU saving is sanity-checked manually, not gated.
- A `Visualiser` seam in `src/dsp/`: `App` depends only on the trait; both adapters are testable through the same push → tick interface.
- The mic-error freeze behaves identically in both modes: levels freeze, the ring stops draining, the title gains the ` (mic error)` suffix.
- Deterministic tests cover both adapters through the trait, the toggle key handling, and snapshots of both modes.

## Non-goals

- No persistence of the chosen mode across runs — there is no config subsystem, and building one is not this slice.
- No dedicated scroll-rate constant yet: the scroll advances one column per tick, so `FPS` sets the rate. Decoupling it is deferred until tuning demands it.
- No FPS reduction in amplitude mode; the scroll needs the tick rate.
- No general settings framework (item navigation, selection highlighting). One labelled toggle key.
- No changes to capture, ring sizing, sample formats, spectrum DSP behaviour, layout geometry, or mic-error semantics.
- No stereo or per-channel metering.

## Key discoveries

- `App::frame()` hard-codes the analyser and leaks its width-resize rule: it calls `resize_to(bucket_width)` before draining and ticking (src/app.rs:83-103, src/dsp/spectrum.rs:111-118). That ordering is load-bearing today because `resize_to` replaces the whole analyser, zero-filling its sample window (docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md). Folding width into a trait-level `tick(width)` — called after pushing — therefore requires the rebuild to preserve the sample window, whose length depends only on sample rate, not bucket count (src/dsp/spectrum.rs:26-27).
- At zero width the app currently drains the ring but neither resizes nor ticks the analyser; the regression test calls this "analyser idles without a tick" (src/app.rs:303-310). The trait contract must preserve this idling.
- Once the mic-error latch fires, `App::frame()` returns before draining or ticking, freezing `levels` permanently (src/app.rs:83-86). A mode toggle after the latch would swap the adapter but leave the old adapter's frozen levels on screen under the new mode's title — so the toggle must be inert once frozen.
- The bar-column widget is already mode-agnostic: `SpectrumWidget` renders one level per column with block glyphs and leaves absent trailing columns blank (src/ui/spectrum.rs:44-66). Amplitude columns can reuse it unchanged.
- `spectrum_content()` is the single geometry source for both analysis width and rendering, capped at `SPECTRUM_CONTENT_CAP` = 846 columns (src/ui/layout.rs:80-88, src/tuning.rs:4). Content width therefore never exceeds 846, which bounds the amplitude history.
- `SpectrumAnalyser::tick()` returns `effective_buckets(width)` levels, which can be fewer than the requested width at low sample rates (src/dsp/spectrum.rs:121-127). The trait contract must allow "at most width levels", not "exactly width".
- The key handler already filters to `KeyEventKind::Press` and dispatches on the private `View` enum (src/app.rs:62-81); a Settings-only `v` binding slots into the existing match.
- Settings is a bordered read-only paragraph showing `device: <name>` (src/ui/settings.rs:16-24); adding a second line is the whole UI change there.
- `ui::render()` receives levels plus display flags (src/ui/layout.rs:90-115); it needs the visual mode to derive the panel title and the Settings value line.

## Proposed approach

### The seam

A `Visualiser` trait in `src/dsp/mod.rs`:

```rust
pub trait Visualiser {
    fn push_samples(&mut self, samples: &[f32]);
    fn tick(&mut self, width: usize) -> &[f32];
}
```

Contract: `tick` is called once per frame at `FPS`; it consumes the samples pushed since the last tick, advances any time-based state, and returns at most `width` levels in `0..=1`, one per content column, rendered left to right with absent trailing columns blank. `tick(0)` performs no analysis and returns an empty slice; samples pushed since the last non-zero tick are retained according to each adapter's semantics and are never lost.

A `VisualMode` enum (`Spectrum` default, `Amplitude`) lives alongside the trait. The mode is the setting; the boxed adapter is constructed from it.

### Spectrum adapter

`SpectrumAnalyser` implements the trait: `tick(width)` performs the existing `resize_to` internally when the effective bucket count changes, then runs the existing FFT tick; `tick(0)` skips both, leaving the analyser idle exactly as today. Because `tick` now runs after the frame's samples are pushed, the internal rebuild copies the sample window across — its length depends only on sample rate, so this is a straight copy. This removes the momentary bar-reset blip on width changes; a regression test pushes samples, changes the effective width, ticks, and asserts the levels match a fresh analyser holding the same window. Tuning and DSP are otherwise unchanged.

### Amplitude adapter

A new `AmplitudeMeter` in `src/dsp/amplitude.rs`:

- `push_samples` accumulates a running sum of squares and a sample count — O(1) memory, no buffering.
- `tick(width)` computes `rms = sqrt(sum_sq / n)`, resets the accumulator, maps it to a display level, and appends it to a history capped at `VISUAL_CONTENT_CAP` entries (oldest evicted). When no new samples arrived, it repeats the previous level instead of inserting false silence between audio callbacks; pushed zero-valued samples still map to zero normally. `tick(0)` leaves the accumulator and history untouched; the next non-zero tick's slice simply spans the gap.
- The raw mapping mirrors the spectrum's shape: `(AMPLITUDE_GAIN * rms.powf(AMPLITUDE_GAMMA)).clamp(0.0, 1.0)`. A smooth mapped-level floor then applies `((raw - AMPLITUDE_FLOOR) / (1.0 - AMPLITUDE_FLOOR)).clamp(0.0, 1.0)`, leaving quiet input blank without a discontinuous jump. All three constants live in `src/tuning.rs` and are tuned manually against real speech during implementation.
- `tick` returns exactly `width` levels: the most recent history entries, zero-padded at the oldest end. Zero means "silence before launch", which is honest, and it puts the newest value at the right edge with no scroll logic in the widget. Widening the panel reveals retained older history up to the cap.

One history entry per tick means the visible window is `width / FPS` seconds — roughly 0.5–1.2 s at typical terminal widths.

### App changes

- `App` holds `mode: VisualMode`, `visualiser: Box<dyn Visualiser>`, and retains `sample_rate` for adapter construction.
- `frame()` collapses to: drain ring → `push_samples` → `levels = tick(width)`. No mode branching; the frozen path is untouched and stops both draining and ticking, exactly as today.
- `on_key`: `v` pressed while the view is Settings toggles `mode` and replaces the boxed adapter with a fresh instance. `v` elsewhere falls through to the existing catch-all. Repeat/Release filtering is already in place.
- Once the mic-error latch has frozen the app, `v` is inert: mode, adapter, levels, and title all stay exactly as they were when the latch fired. One guard in the `v` branch.
- Switching starts the new adapter cold: the spectrum re-attacks from silence, the amplitude history starts empty. One brief blip, same class as the accepted resize blip.

### UI changes

- The panel title derives from the mode: ` Spectrum ` / ` Amplitude `, with the existing ` (mic error)` suffix behaviour.
- Settings gains a second line: `[v] visual: spectrum` or `[v] visual: amplitude`, below the device line.
- `ui::render()` takes the mode (or the derived strings) to drive both.
- Rename the now mode-agnostic panel names: `SPECTRUM_CONTENT_CAP` → `VISUAL_CONTENT_CAP`, `panels().spectrum` → `panels().visual`, `spectrum_content()` → `visual_content()`, and generalise `src/ui/spectrum.rs` to a visual-panel widget parameterised by title. `SpectrumAnalyser` and spectrum-specific DSP names keep their names.

### Tests

- **AmplitudeMeter through the trait**: RMS of a known constant signal maps to the computed level; pushed silence and values at or below the smooth floor give zero; a tick with no new samples repeats the previous level; a value above the floor is continuously rescaled; chunked pushes match a single push; per-tick slicing (two ticks see two different slices); zero-padding and exact-width return below and at the cap; history retention across width growth; eviction at the cap; `tick(0)` returns empty, preserves the accumulator, and does not advance history.
- **SpectrumAnalyser through the trait**: `tick(width)` matches the current `resize_to`-then-`tick` reference path; the window-preserving rebuild regression described above; `tick(0)` leaves the analyser idle. Existing DSP tests are reshaped only where the interface moved, not rewritten.
- **App**: a fresh `App` starts in `VisualMode::Spectrum`; `v` in Settings toggles mode and swaps the adapter; `v` in Controls is inert; toggle is Press-only; `v` after the error latch is inert (error → open Settings → `v` leaves mode, adapter, and frozen levels untouched); frozen app neither drains nor ticks in amplitude mode; frame drains the whole backlog in amplitude mode.
- **UI**: snapshots for the amplitude-mode panel (wide layout), the amplitude-mode mic-error title, and the updated Settings panel in both mode states; existing spectrum snapshots updated only where the Settings line changed.
- **Manual acceptance**: run the binary, open Settings with `,`, press `v`, and confirm the amplitude bars scroll right-to-left with speech, roughly a second visible; toggle back and confirm the spectrum resumes. Compare CPU usage between modes (Activity Monitor is sufficient) as a sanity check — the acceptance criterion is that amplitude mode does no FFT work, not a specific percentage saving.

## Key decisions & tradeoffs

- **A `Visualiser` trait now** — two real adapters exist on day one, so the seam is real, not speculative; it removes mode branching from the hot path. Rejected: a mode branch in `App` (duplicates drain/tick wiring, couples App to both DSPs).
- **RMS per slice** — standard loudness measure, smooth. A frame with no newly drained samples repeats the prior level because callback cadence is missing data, not silence; real silence still arrives as zero-valued samples. Rejected: peak per slice (jumpier); RMS with the decay envelope (release lag hides slice detail the scroll already provides).
- **One column per tick** — simplest possible pacing; `FPS` sets the scroll rate. Rejected for this slice: a dedicated columns-per-second constant (needs an accumulator). Manual acceptance found the 120-column/s scroll visibly too fast and stuttery, confirming this as follow-up work rather than expanding the slice.
- **Toggle key `v`, Settings-only** — minimal machinery for a first interactive setting. Rejected: a global key (Settings should own settings); a selectable list (framework without a second setting to justify it).
- **Fresh adapter on switch** — boring, and the cold-start blip is brief and accepted. Rejected: keeping both adapters warm (double push work for a rarely-used transition).
- **The spectrum rebuild preserves its sample window** — required once resize moves inside `tick(width)`, which runs after the frame's pushes; as a side effect the resize blip disappears. Rejected: keeping resize-before-push in `App` (leaks the rule the seam exists to hide).
- **Mode toggle is inert once the error latch fires** — the frozen display stays labelled with the mode that produced it. Rejected: swapping anyway (frozen bars under the wrong title) or clearing the display (destroys the frozen diagnostic).
- **Zero-pad the oldest end to exactly `width`** — newest-at-right falls out free and the widget stays dumb. Rejected: scroll-offset logic in the widget.
- **A smooth mapped-level floor** — user acceptance found the quietest columns visibly too high. `AMPLITUDE_FLOOR = 0.10` subtracts and rescales the mapped level so quiet input is blank without the jump caused by a hard gate.
- **`Box<dyn Visualiser>` over enum dispatch** — open to future adapters without touching a dispatch site; the virtual-call cost at 120 Hz is noise.
- **Rename panel-level `spectrum` names to `visual`** — the panel is no longer inherently a spectrum; keeping the names would mislead. Scoped to panel/layout/tuning names only.
- **No persistence** — the mode resets to spectrum each launch; a config subsystem is its own slice.

## Risks / unknowns

- The end-to-end CPU saving is not yet measured. The FFT is presumed the dominant analysis cost, but terminal rendering at 120 fps also costs and doesn't change, so the overall saving may be smaller than the DSP saving. The guaranteed outcome is only that amplitude mode does no FFT work; the manual comparison is a sanity check that may challenge the premise.
- Live-speech acceptance kept `AMPLITUDE_GAIN = 3.5` and `AMPLITUDE_GAMMA = 0.5`, then added the approved smooth `AMPLITUDE_FLOOR = 0.10` for the quietest input.
- At 120 columns/second the scroll reads as too fast and stuttery in manual acceptance. The deferred scroll-rate constant is the next tuning knob.
- `v` is claimed from the Settings-view key namespace; future settings will need their own keys or the deferred list UI.

## Dependencies

- Prior specs: `docs/2026-07-10_tui-mic-spectrum/spec.md`, `docs/2026-07-11_tui-layout-revision/spec.md`
- Research inputs: `docs/research/ratatui.md`, `docs/research/terminal-audio-visualisation.md`
- Existing systems: Ratatui TestBackend/insta snapshots, the ringbuf capture queue, the Tokio/Crossterm event loop
- **No new crates or external services**
