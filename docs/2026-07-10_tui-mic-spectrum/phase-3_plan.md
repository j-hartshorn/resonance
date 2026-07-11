# Plan: TUI shell with live mic spectrum — Phase 3: Live mic

## Source
- Spec: `docs/2026-07-10_tui-mic-spectrum/spec.md`
- Phase: 3 — Live mic

## Overall validation
- `cargo test` green; `cargo clippy -- -D warnings`, `cargo fmt --check` clean.
- `cargo run` — bars visibly react to speech into the default mic; `q` exits cleanly.
- The spec's phase 3 manual acceptance checklist passes, with its conditional outcomes, and the observed TCC-denial behaviour documented in the PR.

## Planning context
- New dependencies this phase: `cpal`, `ringbuf`. `RING_CAPACITY` (16384) joins `src/tuning.rs`.
- The synthetic generator, its tests, and its constants (`SAMPLE_RATE`, `SWEEP_S`) are deleted once the mic path lands — git history keeps them.
- **The device's actual sample rate is authoritative**: the analyser is constructed (and rebuilt on resize) from the rate reported by the selected stream config, per the spec's bucket-edge rule. The phase-2 `samples_per_tick` pacing model disappears with the synthetic source.
- Silent-zero TCC denial (if that is how it manifests) is an accepted platform limitation this rung: flat bars, no silence-detection heuristic.
- Ring overflow: drop-on-full retains the ring's oldest contents, so the first post-stall frame is up to ~340 ms stale — accepted per spec (decision during review).
- Stream selection: the device's default input config is used unchanged (decision during review; spec updated).

## Tasks

### Task 1: Live capture wired to the analyser

**Files**
- Create: `src/audio/capture.rs`
- Delete: `src/audio/synthetic.rs`
- Modify: `Cargo.toml`, `src/audio/mod.rs`, `src/tuning.rs`, `src/app.rs`, `src/main.rs`, `src/ui/settings.rs`

**Changes**
- `Capture::start()` implements the capture lifecycle exactly as specified in the spec's `audio/capture.rs` and ring buffer sections (default config, format handling, first-channel mono, retained started `Stream`, push-only data callback, error slot).
- `Capture` returns typed setup errors covering the setup stages: no default device, default-config query failure (a fifth stage - cpal 0.18's `default_input_config()` is fallible), unsupported sample format, stream build failure, `play` failure. It never exits the process.
- `main` starts capture before terminal setup and owns message + exit-code policy: each setup error type maps to a user-facing stderr message and exit 1, before alternate-screen entry.
- Frame tick drains the entire ring backlog into the analyser each frame; the analyser keeps only the latest window. Draining continues on below-minimum terminals (only the tick idles), so the ring cannot sit full during a long resize.
- The analyser factory takes the capture's reported sample rate; the settings panel render takes the device name (layout snapshot updated with a fixed test name).
- Synthetic path removed from the app and deleted.

**Tests**
- `src/audio/capture.rs` (unit, pure parts): interleaved-frame → first-channel mono extraction for 1/2/n channels; i16/u16 → f32 conversion bounds.
- `src/app.rs` (unit, hardware-free): with a small ring pre-loaded with recognisable sample windows, one frame tick consumes the whole backlog and the analyser's window holds the latest samples — no replay across frames.
- `src/dsp/spectrum.rs` (existing, extended): analyser constructed at 44 100 via the factory produces different bucket edges than at 48 000 for the same width — proving the runtime rate reaches construction.
- Ring overflow (unit, pure): fill a small ring, push more — incoming samples are dropped and draining yields the retained FIFO contents.
- Setup-error message mapping (unit, wherever the mapping lives): each of the five error stages → expected message and non-zero exit path.
- Hardware-bound behaviour is manual per the spec.

**Verification**
- `cargo test` green.
- `cargo run` with speech → bars react, a whistled sweep moves across the panel; device name visible in Settings.

### Task 2: Mid-session failure path

**Files**
- Modify: `src/app.rs`, `src/ui/input_panel.rs`

**Changes**
- The app checks the error slot each tick; once set, it stops draining and ticking the analyser and re-renders the last levels (hard freeze, per spec), and the Input panel title becomes `Input (mic error)`. `q` still exits cleanly through the normal path. Recovery is out of scope.

**Tests**
- Input panel with error state set → title snapshot (`src/ui/` tests).
- App tick with error slot set after non-zero audio → title changes and levels are bit-identical on every subsequent tick (`src/app.rs` unit).

**Verification**
- `cargo test` green.
- Manual acceptance per the spec's phase 3 checklist (bundle-id pre-step, conditional deny outcomes, grant → live bars).
- Non-gating observation: unplug the default device mid-session; record the observed behaviour in the PR.
