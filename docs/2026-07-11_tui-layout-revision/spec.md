# Spec: Responsive spectrum-focused TUI layout

## Context

The first tracer bullet’s 100×30 layout gives the static room 67% of the top row, while the live microphone spectrum is confined to the bottom-right third. Device information is permanently visible and `q` is the sole interaction.

This follow-on slice simplifies that shell around the one live behaviour it already proves: the spectrum becomes the primary view; a `Participants` panel shows only `◉ you`; and the right-hand panel shows controls unless device information is explicitly opened. The layout adapts automatically to terminal dimensions measured in cells, keeping the spectrum useful in both wide and stacked forms.

Making “full-width spectrum” honest also exposes the analyser’s current resolution cap. Its fixed 4096-sample FFT provides 846 distinct buckets at 48 kHz but only 211 at 192 kHz. This slice therefore scales FFT length with the device sample rate, caps the display at 846 real buckets, and reallocates space once the spectrum reaches that visual maximum.

This is a new spec, preserving `docs/2026-07-10_tui-mic-spectrum/spec.md` as the delivered first-tracer record.

## Goals

- On non-zero terminals wider than 1.5:1, render `Spectrum`, `Participants`, and `Controls` or `Settings` side by side. Use 60/20/20 while the Spectrum panel is below its maximum width; once Spectrum reaches 846 inner columns, keep it fixed and split the remaining width equally between the other panels.
- On non-zero terminals at or below 1.5:1, render `Spectrum` across the top 70% of height, with `Participants` and `Controls` or `Settings` splitting the lower row equally.
- Render the responsive panels at every non-zero terminal size without a minimum-size fallback; constrained borders, titles, labels, and controls clip naturally. A zero-size frame is a no-op.
- Render one live spectrum bucket per content column up to a hard maximum of 846 columns. In an exceptionally wide stacked layout, keep the Spectrum panel full width and centre the capped 846-column bar area within it.
- Preserve frequency resolution across device rates by using the smallest power-of-two FFT length, no smaller than 4096, whose bin width is no greater than 48,000 / 4096 Hz. Keep the current 16,384-sample ring capacity as a minimum and grow it to at least one resolved FFT window.
- Title the panel `Spectrum` normally and `Spectrum (mic error)` after the existing mic-error latch fires, preserving the frozen-level behaviour.
- Show `◉ you` as the only participant in this tracer.
- Show `[,] settings` and `[q] quit` in `Controls`. A comma press opens Settings from Controls and returns to Controls from Settings; an `Esc` press selects Controls; a `q` press requests a clean exit from either view.
- Cover both responsive layouts, both right-panel states, the spectrum-width cap, FFT/ring scaling, and the complete key-state transitions with deterministic tests.

## Non-goals

- No participant/session model, remote-person placeholders, seat geometry, or networking.
- No device selection or editable settings; Settings displays the current default-device label only.
- No user-selectable responsive-layout mode, resize preference, or configurable spectrum-width cap.
- No changes to sample formats, channel handling, device selection, capture callback work, frequency endpoints, logarithmic bucket mapping, envelope tuning, gain mapping, frame rate, or mic-error freeze semantics. Minimum bucket bandwidth and the effective cap intentionally follow the resolved FFT length. Capture allocation changes only by sizing the ring from that length before the stream starts.
- No keyboard-protocol negotiation solely to obtain repeat/release events.

## Key discoveries

- `ui::panels()` owns every panel rectangle; `input_inner()` removes the input border. The app queries that exact inner width before resizing the analyser, so the revised spectrum content rectangle must remain the sole geometry source for both analysis and rendering. (`src/ui/layout.rs:10-40`, `src/app.rs:81-89`, `docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md:9`)
- The analyser currently applies the fixed `WINDOW = 4096` to its sample history, Hann window, FFT plan, bin width, and minimum bucket bandwidth. Its separate effective-bucket cap is sample-rate-dependent: 846 at 48 kHz, 423 at 96 kHz, and 211 at 192 kHz. (`src/tuning.rs:1-6`, `src/dsp/spectrum.rs:23-60`, `src/dsp/spectrum.rs:117-140`)
- Capture already knows the device sample rate before allocating its fixed 16,384-sample ring, so it can resolve the FFT length and allocate at least one window without adding callback work. (`src/audio/capture.rs:68-87`, `src/tuning.rs:17-18`)
- The current input widget applies the mic-error title independently of layout. Moving and renaming it must not alter the latched freeze path in `App::frame()`. (`src/ui/input_panel.rs:18-29`, `src/app.rs:43-62`)
- The app’s event loop currently recognises key codes without checking `KeyEventKind`; a stateful comma toggle must ignore events reported by Crossterm as Repeat or Release. (`src/app.rs:79-97`)
- The existing room and call widgets are entirely static, as is the settings device label. Replacing them does not require a session or device API. Settings currently clips rather than wraps long labels. (`src/ui/room.rs:6-37`, `src/ui/menu.rs:5-16`, `src/ui/settings.rs:5-23`)
- The layout already uses `TestBackend`/insta snapshots. Small wide and stacked snapshots can prove natural clipping without retaining a special minimum-size path, while exact geometry and capped content rectangles can be asserted directly without enormous snapshots. (`src/ui/layout.rs:60-103`, `docs/research/ratatui.md:357-415`)

## Proposed approach

Replace the current `Room`, `Call`, permanent `Settings`, and bottom-right `Input` arrangement with three panels. These diagrams define labels and structure; the numeric rules below define exact geometry.

```text
wide: width / height > 1.5

┌ Spectrum ─────────────────────────┐┌ Participants ───┐┌ Controls ──────┐
│                                    ││ ◉ you           ││ [,] settings    │
│ live bars                          ││                 ││ [q] quit        │
│                                    ││                 ││                 │
└────────────────────────────────────┘└─────────────────┘└─────────────────┘

stacked: width / height ≤ 1.5

┌ Spectrum ────────────────────────────────────────────────────────────────┐
│                                                                            │
│ live bars                                                                  │
│                                                                            │
└────────────────────────────────────────────────────────────────────────────┘
┌ Participants ───────────────────────┐┌ Controls ──────────────────────────┐
│ ◉ you                                ││ [,] settings                       │
│                                      ││ [q] quit                           │
└──────────────────────────────────────┘└────────────────────────────────────┘
```

### Geometry and widgets

- `ui::panels()` remains the geometry boundary at every terminal size. It casts width and height to a wider integer type before comparing `2 × width > 3 × height`; exactly 1.5:1 is stacked. Rendering returns early only for a zero-width or zero-height frame.
- Below the spectrum-width cap, the wide layout uses Ratatui’s 60/20/20 percentage split. Once that split would make the bordered Spectrum panel 848 columns or wider, Spectrum is fixed at 848 columns and Participants and the active right panel split the remainder as evenly as integer cells allow. Participants receives the extra cell when the remainder is odd.
- The stacked layout uses a 70/30 height split, then divides the lower row 50/50. Its bordered Spectrum panel always spans the full top row; Participants receives the extra cell when an odd width cannot split evenly.
- A single spectrum-content helper removes the border and returns the actual bar rectangle used by both `app.rs` and the spectrum widget. It returns the full inner rectangle up to 846 columns. Above that width it returns a centred 846-column rectangle; an odd surplus leaves the extra cell on the right.
- Replace `Room` with a static `Participants` widget containing `◉ you` on its first content line. Replace `Call` with `Controls`, containing `[,] settings` and `[q] quit` on consecutive lines. Participants, Controls, and Settings retain the existing bordered-title and one-cell horizontal content-padding style. Keep Settings as the existing single `device: <name>` label with clipping and no wrapping.
- The right rectangle renders either Controls or Settings. The spectrum title is `Spectrum` or `Spectrum (mic error)` according to the existing latched app state.

### FFT and capture capacity

- Treat 48 kHz with a 4096-sample FFT as the baseline: 11.71875 Hz per bin and 846 distinct minimum-bandwidth buckets over the current 75 Hz–10 kHz range.
- Resolve the FFT length from sample rate only, never from terminal size: choose the smallest power of two at least 4096 whose `sample_rate / fft_length` is no greater than 11.71875 Hz. This yields 4096 at 44.1/48 kHz, 8192 at 88.2/96 kHz, 16,384 at 176.4/192 kHz, and 32,768 at 352.8/384 kHz.
- Use the resolved length consistently for the sliding sample history, periodic Hann window, FFT plan and buffers, power compensation, bin-frequency conversion, and minimum bucket bandwidth. Display bucket count remains driven by the spectrum content width and log-spaced bucket mapping; FFT length does not change when the terminal is resized.
- Apply the hard 846 display-bucket cap independently of the existing Nyquist/minimum-bandwidth cap. This matters at 44.1 kHz, where the spectral cap is currently 921.
- Allocate the capture ring at `max(16,384, resolved FFT length)` samples before building the stream. Keep its overflow policy and push-only callback unchanged.

### Input state

Add a private app view state whose default is Controls. Handle only key events whose `KeyEventKind` is Press; events reported as Repeat or Release are ignored. Do not enable keyboard enhancement flags for this slice, so legacy terminal auto-repeat that arrives as Press remains accepted current-platform behaviour.

| Current view | Key press | Next view | Loop outcome |
| --- | --- | --- | --- |
| Controls | `,` | Settings | continue |
| Settings | `,` | Controls | continue |
| Controls or Settings | `Esc` | Controls | continue |
| Controls or Settings | `q` | unchanged | quit |
| Controls or Settings | any other key | unchanged | continue |

View state affects rendering only; capture, analysis, envelope ticking, and the mic-error latch do not depend on it.

### Tests and manual acceptance

- Snapshot 100×30 wide and 81×54 exact-boundary stacked layouts in both Controls and Settings states. Snapshot 100×30 Controls with the exact `Spectrum (mic error)` title. Snapshot naturally clipped Controls layouts at 40×12 wide and 20×14 stacked, and retain zero-size no-op coverage.
- Generate enough deterministic spectrum levels to cover each snapshot’s full spectrum content width; do not reuse the current fixed 24-level fixture where it would leave an accidental blank right edge.
- Add direct geometry assertions for 81×54 stacked versus 82×54 wide; widened arithmetic on a large `Rect`; the last pre-cap and first capped wide widths; a very wide layout whose Spectrum panel is 848 columns and whose remaining panels split the remainder with any odd cell assigned to Participants; and an 849×566 exact-boundary stacked layout whose 847-column inner area returns a left-aligned 846-column content rectangle with the single surplus cell on the right.
- Add analyser tests for exact resolved FFT lengths at 44.1, 48, 96, 192, and 384 kHz; bin width at or below the baseline; the existing sine/bucket behaviour at a scaled high rate; the hard 846 display cap at 44.1 kHz; and unchanged below-cap bucket counts.
- Add capture-capacity tests proving the ring remains 16,384 samples through a 16,384-sample FFT and grows to one full window above it. Retain the existing oldest-samples/drop-incoming overflow behaviour.
- Add focused key tests for every row of the transition table, including `q` from both views and inert Repeat/Release events.
- Manual acceptance: with a working microphone, run the binary and resize from roughly 100×30 wide to 81×54, or another non-zero size satisfying `2 × width ≤ 3 × height`. Confirm the layout switches to stacked and the spectrum resumes at the new width without a sustained blank or stale region; one analyser-reset blip on a width change remains accepted. Verify `,`, `Esc`, and `q` from both right-panel states. The high-rate and exceptionally-wide contracts remain deterministic automated checks because ordinary hardware and terminals may not expose them conveniently.

## Key decisions & tradeoffs

- **Spectrum gets the primary rectangle** — the existing live behaviour is more useful than static room furniture; this removes the hexagonal seat display for now.
- **Responsive switch at a 1.5:1 cell ratio, inclusive on the stacked side** — widened integer arithmetic makes resizing deterministic. Rejected: a manual layout toggle, which adds a preference without a demonstrated need.
- **No minimum terminal size** — every non-zero area renders the same responsive panels and relies on clipping when space is scarce. Rejected: retaining a separate fallback screen that hides the live interface.
- **60/20/20 wide; 70/30 stacked** — the normal wide form gives Spectrum three-fifths of the terminal, while the stacked form gives bars enough vertical resolution. Rejected: equal thirds/equal rows, which weakens the spectrum’s priority.
- **846 inner spectrum columns is the visual maximum** — this is the current 48 kHz/4096-sample distinct-bucket capacity. Beyond it, wide secondary panels grow; an exceptionally wide stacked spectrum centres its real bars rather than inventing detail.
- **FFT resolution scales with sample rate, not panel width** — the smallest qualifying power of two preserves baseline frequency/time resolution without making audio analysis change during terminal resizing. Rejected: arbitrary-length minimal FFTs (less predictable performance), a single larger fixed FFT (smearier at ordinary rates), and visual interpolation (invented detail).
- **The ring holds at least one resolved FFT window** — startup allocation grows at high rates so stall/rebuild recovery can retain a complete analysis window; callback work remains unchanged. Rejected: rejecting rates above 192 kHz or accepting partial retained history.
- **FFT/ring scaling ships in this slice** — it is required for the chosen full-width spectrum contract across high-rate devices. Rejected: a separate DSP tracer, by explicit scope decision.
- **Participants shows only `◉ you`** — accurate local state beats invented remote placeholders. Rejected: carrying forward six empty seats or a misleading session count.
- **Controls and Settings share one rectangle** — comma toggles Settings, while `Esc` restores Controls. Rejected: a popup overlay, which obscures the spectrum.
- **Settings remains read-only** — moving the existing device label is deliberately not device selection or a settings subsystem.
- **Only reported Press events act** — prevents explicit Release/Repeat events from toggling twice without adding keyboard-protocol setup and teardown.
- **App owns right-panel state; UI owns geometry** — keeps keyboard behaviour testable and preserves one geometry source for analyser width and rendering. Rejected: one mutable right-panel widget that combines input handling and rendering.
- **The error title follows the renamed panel** — `Spectrum (mic error)` reports failure without changing panel identity; the existing latched freeze remains untouched.

## Risks / unknowns

- Higher-rate devices run larger FFTs at the existing 120 fps: 16,384 samples at 192 kHz and 32,768 at 384 kHz. The additional CPU and memory cost is expected to be modest but is not yet measured.
- Crossing the aspect-ratio boundary may change the spectrum content width. When the effective bucket count changes, that rebuilds the analyser and momentarily resets bar levels; this is the existing resize behaviour, and one brief blip remains accepted.
- At small sizes, secondary panels may have only a few content columns, so titles, controls, and long device names clip aggressively. This is preferable to replacing the live interface with a minimum-size fallback.
- TestBackend proves cell geometry, high-rate sizing, and state rendering, but not the perceived behaviour of a real terminal during live resizing. The manual run remains necessary.
- Crossterm cannot distinguish legacy auto-repeat from an initial press unless terminal keyboard enhancements are enabled. This slice filters explicit Repeat/Release kinds only.
- No remaining product decisions are open. Future real participant data and device controls need their own slices before these static widgets evolve.

## Dependencies

- Prior tracer-bullet spec: `docs/2026-07-10_tui-mic-spectrum/spec.md`
- Implementation constraints: `docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md`
- Research inputs: `docs/research/ratatui.md`, `docs/research/terminal-audio-visualisation.md`
- Existing systems: Ratatui layout/TestBackend, RustFFT, the ringbuf capture queue, and the current Tokio/Crossterm event loop
- **No new crates or external services**
