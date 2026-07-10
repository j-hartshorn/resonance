# Spec: TUI shell with live mic spectrum

## Context

Greenfield repository - no code yet, only `docs/` (vision, decisions, testing approach, research). Per AGENTS.md, work proceeds in vertical tracer-bullet slices. This spec covers the first tracer, deliberately merging the first two rungs of the ladder: a runnable TUI binary and reaction to the machine's audio. It produces the first artefact you can run, establishes the project's visual shape (canonical wireframe below), and proves the two riskiest local mechanics early: a smooth terminal render loop and the mic → FFT → bars pipeline on macOS/CoreAudio.

## Goals

- `cargo run` launches a full-screen TUI with the four-panel skeleton: room (six seats, including the local user), call menu, settings, input spectrum. `q` quits cleanly and restores the terminal.
- The input panel renders a live frequency spectrum of the default microphone: log-spaced buckets over the voice range, fast attack, slow release (decays to 10% in ~400 ms), eighth-block bars, monochrome, ~30 fps.
- The DSP chain (samples → windowed FFT → buckets → envelope → levels) is pure and unit-tested: a bin-centred sine lands in the containing bucket at the expected amplitude; an impulse decays at exactly α per tick.
- The spectrum widget and the four-panel layout have TestBackend + insta snapshot tests against the canonical wireframe.
- Missing input device or synchronously reported permission denial fails cleanly with an explanatory message, non-zero exit, terminal restored. Asynchronous or silent denial follows the runtime error path (accepted limitation, verified in phase 3); mid-session stream errors are surfaced in the input panel title.

## Non-goals

- No networking, sessions, or seat logic - the room panel is static furniture.
- No audio output of any kind.
- No device selection (system default only) and no interactive settings - the settings panel just displays the device name.
- No `AudioSource` trait, headless mode, or event log - each arrives with the rung that needs it (consistent with `docs/testing.md`: seams are adopted by the first rung that touches them).
- No mic processing (NS/compression/AEC) - visualisation only.
- No colour theming; monochrome per the TUI direction.
- No runtime tunability of visual/DSP parameters - tuning happens by editing code (see Key decisions).

## Canonical layout wireframe

The reference for structure, titles, static labels, and rough proportions. The layout snapshot test (100×30) is reviewed against this wireframe when first blessed; thereafter the snapshot is the exact contract.

```
┌ Room ─────────────────────────────────────┐┌ Call ─────────────┐
│                                           ││ 0/6 in session    │
│                  ○                        ││                   │
│                                           ││ [q] quit          │
│      ○                     ○              ││                   │
│                                           ││                   │
│                                           ││                   │
│      ○                     ○              ││                   │
│                                           ││                   │
│                  ◉ you                    ││                   │
└───────────────────────────────────────────┘└───────────────────┘
┌ Settings ─────────────────────────────────┐┌ Input ────────────┐
│ device: <default input device name>       ││ ▂▃▅▇█▅▃▂▃▄▂▁▂▃▁▁  │
│                                           ││                   │
└───────────────────────────────────────────┘└───────────────────┘
```

- Top row ~70% of height: Room (left, ~2/3 width), Call (right). Bottom row: Settings (left, ~2/3), Input (right).
- Room: six seat positions on a hexagon, hollow `○` when empty; the local user is `◉ you` at bottom-centre. All static this tracer.
- **Minimum terminal size 80×24.** Below it, render a centred "terminal too small (min 80×24)" message instead of the layout; covered by a small-size TestBackend case.

## Key discoveries

All from the research docs (greenfield - no code to cite):

- **CoreAudio may ignore `BufferSize::Fixed`** depending on hardware configuration, delivering variable-size callbacks; locking or heavy work in the callback stalls system audio. Consequence: the callback does nothing but push samples to a lock-free ring buffer; windowing happens consumer-side. (`docs/research/terminal-audio-visualisation.md` §3)
- **Recommended DSP parameters** from prior art: 1024-sample Hann window, ~30 fps render, log-spaced buckets with a minimum-bandwidth constraint, `f^0.85` EQ tilt so treble doesn't vanish. cava's full envelope recipe (IIR, gravity fall-off, monstercat spreading) is documented there; this tracer adopts only the IIR release (see Key decisions). (`docs/research/terminal-audio-visualisation.md` §2, §4)
- **Custom widget beats built-ins**: `BarChart`/`Sparkline`/`Canvas` are wrong-shaped or heavy for grouped spectrum bars; rendering eighth-blocks directly into the `Buffer` is the fast, flexible path. Eighth-blocks give 8 vertical steps per cell with universal font support. (`docs/research/ratatui.md` §3-5)
- **Async loop pattern**: `tokio::select!` over a frame-interval and a `crossterm::EventStream` is the established way to run ~30 fps alongside input. Ratatui's buffer diffing minimises terminal writes for unchanged cells (widgets still execute their render each frame). (`docs/research/ratatui.md` §1, §7)
- **`TestBackend` + insta** give exact-cell and snapshot assertions for widgets and layout. (`docs/research/ratatui.md` §6)
- **macOS TCC**: microphone permission is granted per hosting terminal app. How denial manifests through cpal (build error, play error, async error, or silent zero samples) is not covered by the research docs and must be verified on the target machine during phase 3.

## Proposed approach

Single crate `resonance`, one binary. Dependencies: `ratatui`, `crossterm` (event-stream feature), `tokio` (rt, macros, time), `futures`, `cpal`, `rustfft`, `ringbuf`, `anyhow`; dev: `insta`.

**Startup order**: start audio capture first - build/play failures (no device, unsupported format, permission denied at build time) print a friendly message and exit 1 before the terminal enters the alternate screen. Then raw mode + alternate screen, with a panic hook that restores the terminal.

### Modules

**`audio/capture.rs`** - `Capture::start() -> anyhow::Result<Capture>`:

- Uses the default input device's **default input config unchanged**; supports `f32`/`i16`/`u16` sample formats (integer formats converted to `f32`); errors on anything else.
- Mono policy: take the **first channel** of each interleaved frame (no averaging), advancing by the reported channel count.
- Builds the input stream, calls `stream.play()`, and **retains the `Stream`** for the life of the `Capture` (dropping it stops capture).
- The data callback only pushes samples into the ring producer. The error callback stores the first error message into a shared slot (e.g. `Arc<OnceLock<String>>`); no other work.
- Exposes: ring consumer, device name, sample rate, error slot.

**Ring buffer**: preallocated capacity of 16384 samples (~340 ms at 48 kHz). Producer uses non-blocking push; if full (only when the UI stalls), incoming samples are dropped. Consumer drains everything available each tick; the analyser keeps only the latest window of the drained data. Because drop-on-full retains the ring's oldest contents, the first frame after a UI stall analyses audio up to ~340 ms stale - accepted (a stalled UI has already dropped visual frames).

**`dsp/spectrum.rs`** - pure, no I/O. The complete frame model:

- Maintains a sliding buffer of the most recent `WINDOW` = 1024 samples (zero-filled at start). `push_samples(&[f32])` appends, keeping the latest 1024.
- `tick() -> &[f32]` runs **one** Hann-windowed 1024-point FFT per call on the current window, then updates the envelope. No hop/overlap bookkeeping: the render tick rate is the visual update rate (rejected the research's 512-sample hop - overlap buys nothing when display updates at 30 fps).
- Bars show **energy**: bin power `|X_k|²` compensated by window gain (`2 / Σ hann`, squared). Bucket raw level = **mean** of constituent bin powers (energy density) × EQ tilt `(f_centre / f_low)^0.85`. Display mapping: `level = clamp(GAIN × raw^γ, 0, 1)` - display exponent `γ` = 1 shows energy (default); 0.5 would show amplitude. `GAIN` and `γ` are tuning constants.
- Bucket edges: log-spaced from `F_LOW` = 100 Hz to `F_HIGH` = 8 kHz (clamped to the Nyquist frequency for low-rate devices), computed from the actual sample rate, adjacent buckets forced apart by the minimum bandwidth (`sample_rate / WINDOW`).
- Envelope per bucket: `display = max(level, α × display_prev)` - instant attack, exponential release. α is derived, not hand-picked: `α = 0.1^(1 / (FPS × DECAY_S))` with `DECAY_S = 0.4`, i.e. **decay to 10% in 400 ms** (α ≈ 0.825 at 30 fps).
- Bucket count is set at construction (one per panel inner column), capped at the maximum number of distinct buckets the min-bandwidth rule allows for the sample rate; surplus columns stay blank. The analyser is rebuilt only when the effective bucket count changes (envelope state resets - accepted blip).

**`ui/`** - four-panel layout per the wireframe (`layout.rs`), the eighth-block `SpectrumWidget` writing cells directly (`spectrum.rs`), static room view (`room.rs`), call menu and settings panels. The input panel title shows `Input` normally, `Input (mic error)` when the capture error slot is set.

**`app.rs`** - `App` state + the `tokio::select!` loop: frame interval (~33 ms) drains the ring into the analyser, ticks the envelope, checks the error slot, draws; `EventStream` handles keys (`q` quits). Once the error slot is set, the app stops draining and ticking the analyser and re-renders the last levels (hard freeze); recovery is out of scope.

**Tuning constants**: all feel-affecting parameters (`WINDOW`, `F_LOW`, `F_HIGH`, `GAIN`, `γ`, EQ exponent, `DECAY_S`, `FPS`, ring capacity) are named constants colocated in one module so a tuning iteration is a one-line edit and recompile.

### Tests

- **DSP unit tests**: bin-centred sine (frequency chosen on an exact bin centre near 1 kHz) → the bucket containing it peaks, level within tolerance of the computed energy expectation; feed burst then silence → level is exactly `α^n × level_0` per tick and falls below 10% within 13 ticks; silence → all zeros; bucket edges monotonic, spanning F_LOW-F_HIGH, min-bandwidth respected at 44.1 and 48 kHz, F_HIGH clamped to Nyquist at low rates.
- **Widget snapshots**: fixed level vectors → exact eighth-block rows (empty, full, fractional caps).
- **Layout snapshots**: 100×30 (blessed against the wireframe) and a below-minimum size showing the "terminal too small" screen.
- **Error mapping unit test**: capture setup error types → user-facing message and non-zero exit path.
- No PTY-level E2E this rung.

### Phase 3 manual acceptance

- Find the hosting terminal's bundle id (e.g. `osascript -e 'id of app "Ghostty"'`, substituting the terminal's name; record the resolved value in the PR), then `tccutil reset Microphone <bundle-id>`, run, **deny** → if denial is synchronous: explanatory stderr message, non-zero exit, terminal restored; if asynchronous: `Input (mic error)` title, clean `q` exit; if silent zeros: flat bars, documented as the accepted limitation.
- Grant → bars visibly react to speech; `q` restores the terminal.
- Document (in the PR) how TCC denial actually manifested (build/play error, async error, or silence), and adjust the error path if it differs from assumptions.

## Key decisions & tradeoffs

- **Merge rungs 1+2 in one spec** (shell + live mic) - first artefact is demoable and proves both risky mechanics; delivery is still phased (see outline). Rejected: static shell as its own spec (proves little alone).
- **Full four-panel skeleton** - sets the product's shape for near-zero cost. Rejected: spectrum-only screen.
- **Default mic only** - device selection is a later rung. Rejected: `--device` flag (no need yet).
- **Tokio from phase 1** - user decision: the product needs it, and adopting now avoids rewriting the event loop. Spec review suggested a blocking loop in phase 1 with tokio in phase 2; rejected as exactly the migration this decision exists to avoid. Tradeoff: phase 1 carries a dependency its behaviour doesn't strictly need.
- **`AudioSource` trait deferred** to the file-playback rung - DSP purity is this rung's test seam; abstraction waits for its second implementation. Rejected: trait-now (single-impl abstraction). `docs/testing.md` updated to match (seams adopted by the first rung that touches them).
- **One FFT per render tick, no overlap** - the tick rate is the visual update rate. Rejected: 512-sample hop from the research (adds bookkeeping, no visible benefit at 30 fps).
- **IIR release only** - cava's gravity fall-off and monstercat spreading are deferred tuning options, not part of this tracer.
- **Custom widget, eighth-blocks, direct Buffer writes** - rejected `BarChart`/`Canvas` (wrong shape / projection overhead, per research).
- **Visual tuning by code iteration** - all DSP/feel constants named and colocated; no runtime configurability. Rejected: settings UI or config file (surface we'd have to maintain before we know good values).
- **Bars show energy, not amplitude** - livelier response matching perceived loudness; implemented as display exponent γ = 1 over bucket power, so amplitude (γ = 0.5) remains one constant away during tuning.
- **Monochrome** - per the TUI direction discussion.
- **Minimum terminal size 80×24** with a fallback message screen - keeps layout snapshots meaningful without designing responsive variants.
- **No PTY-level E2E this rung** - unit + snapshot coverage only; process-level harness arrives with headless mode.

## Risks / unknowns

- **Visual feel is subjective** - the first constants will be wrong; expect several tune-recompile-look loops (by design).
- **TCC denial behaviour is unverified** - it may surface at build, at play, asynchronously, or as silent zeros; phase 3's acceptance step verifies and the error path adapts. We do not promise every denial occurs before alternate-screen entry.
- **Device config variance**: default devices report 44.1/48 kHz and varied channel counts and sample formats; the capture contract (default config, f32/i16/u16 support, first-channel mono) covers the common cases; low-rate devices clamp F_HIGH to Nyquist and look sparser in the top buckets.
- **Resize** rebuilds the analyser - envelope state resets, causing a momentary visual blip. Accepted.
- **CPU at 30 fps** - expected low (diffing minimises terminal writes), but widgets still render each frame; unverified until it runs.

## Dependencies

- Research: `docs/research/ratatui.md`, `docs/research/terminal-audio-visualisation.md`
- Project docs: `docs/vision.md`, `docs/decisions.md`, `docs/testing.md`, `AGENTS.md`
- Crates: ratatui, crossterm, tokio, futures, cpal, rustfft, ringbuf, anyhow; insta (dev)

## Phase outline

1. **Shell** - cargo scaffold, terminal setup/teardown + panic hook, tokio select loop, four-panel skeleton per the wireframe (including min-size fallback), `q` quits, layout snapshot tests.
2. **Spectrum on synthetic signal** - `dsp/spectrum.rs` + unit tests, the eighth-block `SpectrumWidget` + snapshot tests, wired to a generated test signal (sweeping sine) so the bars animate deterministically and constant-tuning can begin. No audio hardware.
3. **Live mic** - cpal capture with the lifecycle above, ring buffer, startup and mid-session error paths, swap the synthetic feed for the real one, manual acceptance checklist.
