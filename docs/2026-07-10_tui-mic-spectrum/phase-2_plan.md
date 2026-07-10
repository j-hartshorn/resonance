# Plan: TUI shell with live mic spectrum — Phase 2: Spectrum on synthetic signal

## Source
- Spec: `docs/2026-07-10_tui-mic-spectrum/spec.md`
- Phase: 2 — Spectrum on synthetic signal

## Overall validation
- `cargo test` — DSP unit tests and widget snapshots green.
- `cargo run` — the Input panel shows animated bars: a peak sweeping across the buckets with a visible decay trail behind it, ~30 fps, no flicker.
- `cargo clippy -- -D warnings`, `cargo fmt --check` — clean.

## Planning context
- New dependency this phase: `rustfft` only. No `ringbuf` — the synthetic generator is called synchronously from the frame tick (`samples_per_tick = SAMPLE_RATE / FPS`), so no cross-thread transport exists until phase 3.
- Tuning constants get their promised home in task 2: `src/tuning.rs` (`SAMPLE_RATE` = 48 000, `WINDOW`, `F_LOW`, `F_HIGH`, `GAIN`, `GAMMA`, `EQ_EXP`, `DECAY_S`, `FPS`, `SWEEP_S`; ring capacity joins in phase 3).
- Oversized-width policy (spec amendment during planning): bucket count = Input panel inner width, capped at the maximum distinct buckets the min-bandwidth rule allows; surplus columns blank. Below-minimum terminals show phase 1's fallback screen, so the analyser simply idles.

## Tasks

### Task 1: SpectrumWidget rendering static levels in the Input panel

One vertical slice: visible bars in the running app, from a fixed level vector.

**Files**
- Create: `src/ui/spectrum.rs`
- Modify: `src/ui/input_panel.rs`, `src/ui/mod.rs`, `src/app.rs`, `src/main.rs` (module declaration if needed)

**Changes**
- `SpectrumWidget` takes a slice of levels in 0..1 and writes eighth-block bars directly into the `Buffer`: one bar per inner column, bottom-up, full blocks with a fractional eighth-block cap, monochrome.
- App state carries a levels vector, initially a hard-coded test pattern, drawn in the Input panel.

**Tests** (`src/ui/spectrum.rs` unit tests, TestBackend + insta)
- All-zero levels → empty panel.
- All-one levels → full columns.
- Fractional levels → exact expected cap characters.
- More levels than columns → truncated safely.
- 1-cell-high area does not panic.

**Verification**
- `cargo test` green; `cargo run` shows the static pattern in the Input panel.

### Task 2: Analyser + sweeping sine, bars animate

**Files**
- Create: `src/dsp/mod.rs`, `src/dsp/spectrum.rs`, `src/audio/mod.rs`, `src/audio/synthetic.rs`, `src/tuning.rs`
- Modify: `Cargo.toml` (add `rustfft`), `src/main.rs` (declare `dsp`, `audio`, `tuning` modules), `src/app.rs`

**Changes**
- `src/tuning.rs` created with the constants listed in planning context.
- `SpectrumAnalyser` per the spec's frame model: sliding 1024-sample window, Hann coefficients, one FFT per tick, energy buckets with EQ tilt, `clamp(GAIN × raw^γ)` display mapping, α-per-tick release derived from `DECAY_S`.
- Bucket count: a pure helper maps Input-panel inner width → effective bucket count (capped per the min-bandwidth rule); the analyser is rebuilt only when the effective count changes.
- `src/audio/synthetic.rs`: continuous-phase sine whose instantaneous frequency progresses logarithmically `F_LOW→F_HIGH` over `SWEEP_S` seconds, then wraps; emits exactly `samples_per_tick` (`SAMPLE_RATE / FPS`) samples per call.
- Frame tick becomes: generate → `push_samples` → `tick()` → draw.

**Tests** (`src/dsp/spectrum.rs` and `src/audio/synthetic.rs` unit tests)
- Bin-centred sine near 1 kHz → the bucket containing it peaks, level within tolerance of the computed energy expectation.
- Release: fill a full window with a bin-centred sine and record `level_0`; push ≥ `WINDOW` zeros; each subsequent silent tick equals `α^n × level_0`, falling below 10% within 13 ticks.
- Silence → all zeros.
- Bucket edges monotonic, spanning F_LOW–F_HIGH, min-bandwidth respected at 44.1 and 48 kHz; F_HIGH clamped to Nyquist at a low rate (e.g. 8 kHz config).
- Width→bucket-count helper: widths below, at, and above the cap at 44.1 and 48 kHz; rebuild triggered only on effective-count change.
- Synthetic source: exact sample count over multiple ticks; frequency starts at `F_LOW`, reaches `F_HIGH` at `SWEEP_S`, wraps.

**Verification**
- `cargo test` green.
- `cargo run` shows the sweep marching across the panel with a decay trail; resize changes bar count without panic (manual).
- `cargo clippy -- -D warnings`, `cargo fmt --check` clean.
