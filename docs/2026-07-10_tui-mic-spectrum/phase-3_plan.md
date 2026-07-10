# Plan: TUI shell with live mic spectrum — Phase 3: Live mic

## Source
- Spec: `docs/2026-07-10_tui-mic-spectrum/spec.md`
- Phase: 3 — Live mic

## Overall validation
- `cargo test` green; `cargo clippy -- -D warnings`, `cargo fmt --check` clean.
- `cargo run` — bars visibly react to speech into the default mic; `q` exits cleanly.
- The spec's phase 3 manual acceptance checklist passes, with conditional outcomes as defined in task 2 and the observed TCC-denial behaviour documented in the PR.

## Planning context
- New dependencies this phase: `cpal`, `ringbuf`. `RING_CAPACITY` (16384) joins `src/tuning.rs`.
- The synthetic generator, its tests, and its constants (`SAMPLE_RATE`, `SWEEP_S`) are deleted once the mic path lands — git history keeps them.
- **The device's actual sample rate is authoritative**: the analyser is constructed (and rebuilt on resize) from the rate reported by the selected stream config, per the spec's bucket-edge rule. The phase-2 `samples_per_tick` pacing model disappears with the synthetic source.
- Silent-zero TCC denial (if that is how it manifests) is an accepted platform limitation this rung: flat bars, no silence-detection heuristic.

## Tasks

### Task 1: Live capture wired to the analyser

**Files**
- Create: `src/audio/capture.rs`
- Delete: `src/audio/synthetic.rs`
- Modify: `Cargo.toml`, `src/audio/mod.rs`, `src/tuning.rs`, `src/app.rs`, `src/main.rs`, `src/ui/settings.rs`

**Changes**
- `Capture::start()` implements the capture lifecycle exactly as specified in the spec's `audio/capture.rs` and ring buffer sections (device/format negotiation, first-channel mono, retained started `Stream`, push-only data callback, error slot).
- `main` starts capture before terminal setup; on failure it prints the mapped message and exits 1 (mapping owned by task 2).
- Frame tick drains the entire ring backlog into the analyser each frame; the analyser keeps only the latest window.
- The analyser factory takes the capture's reported sample rate; the settings panel render takes the device name (layout snapshot updated with a fixed test name).
- Synthetic path removed from the app and deleted.

**Tests**
- `src/audio/capture.rs` (unit, pure parts): interleaved-frame → first-channel mono extraction for 1/2/n channels; i16/u16 → f32 conversion bounds.
- `src/app.rs` (unit, hardware-free): with a small ring pre-loaded with recognisable sample windows, one frame tick consumes the whole backlog and the analyser's window holds the latest samples — no replay across frames.
- `src/dsp/spectrum.rs` (existing, extended): analyser constructed at 44 100 via the factory produces different bucket edges than at 48 000 for the same width — proving the runtime rate reaches construction.
- Hardware-bound behaviour is manual per the spec.

**Verification**
- `cargo test` green.
- `cargo run` with speech → bars react, a whistled sweep moves across the panel; device name visible in Settings.

### Task 2: Failure paths

**Files**
- Modify: `src/audio/capture.rs`, `src/main.rs`, `src/app.rs`, `src/ui/input_panel.rs`

**Changes**
- `Capture` returns typed setup errors covering the four stages: no default device, unsupported format/config negotiation, stream build failure, `play` failure. It never exits the process.
- `main` owns message + exit-code policy: each setup error type maps to a user-facing message on stderr and exit 1, before alternate-screen entry.
- Mid-session: the app checks the error slot each tick; when set, the Input panel title becomes `Input (mic error)`. Bars freeze (spec behaviour — the retained window keeps rendering); `q` still exits cleanly through the normal path.

**Tests**
- Setup-error message mapping (unit, wherever the mapping lives): each of the four error stages → expected message and non-zero exit path.
- Input panel with error state set → title snapshot (`src/ui/` tests).
- App tick with error slot set after non-zero audio → title changes, levels unchanged thereafter (`src/app.rs` unit).

**Verification**
- `cargo test` green.
- Manual acceptance per spec, with conditional outcomes: TCC reset (`tccutil reset Microphone <bundle-id of the hosting terminal — record the concrete value in the PR>`) then deny → if denial manifests at build/play: message + exit 1 + terminal intact; if it manifests asynchronously: `Input (mic error)` title and clean `q` exit; if it manifests as silent zeros: flat bars, documented as the accepted limitation. Grant → live bars. Unplug-device behaviour observed and documented in the PR.
