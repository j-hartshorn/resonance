# Plan: Loopback peer audio — Phase 2: Headless seams and CI E2E

## Source

- Spec: `docs/2026-07-15_loopback-peer-audio/spec.md`, Phase 2 (§Headless lifecycle, §State to the UI, §Phase outline 2)
- Builds on the merged Phase 1 (`phase-1_plan.md`): network handle (task 5), live render core (task 4), app/CLI wiring (tasks 6, 8). Phase 1 is planned but not yet implemented — references to its seams cite plan tasks, not tree lines; if those seams shift during Phase 1 implementation, revisit them here before starting.

## Acceptance criteria

- `resonance --port A --peer 127.0.0.1:B --headless --source f.wav [--sink out.wav] [--events e.jsonl]` runs with no TUI and touches no audio hardware; after a completed exchange it exits 0.
- Flag rules exit 2 with reason + usage: `--headless` outside network mode or without `--source`; `--source`/`--sink`/`--events` without `--headless`; missing values; duplicates. A bad or missing source WAV (non-mono, unsupported format, amplitude beyond the shared bound, unreadable) exits 1 with an explanatory message, still device-free.
- Source pacing starts when the peer first becomes *connected*; on source EOF the instance stops sending entirely — audio and pings — while continuing to receive; it exits once the peer is marked gone after having been connected, with sink and event log flushed (spec: Headless lifecycle).
- The event log matches spec §State to the UI: one JSON object per line, every event carrying `event` and `t` (integer ms since process start, monotonic); `peer_connected`/`peer_lost` exactly once per transition; `peer_muted` only on observed change; `stats` every second with the five cumulative counters.
- The sink is a 48 kHz stereo f32 WAV of exactly what the output device would have received, including the prebuffer's leading silence; without `--sink` the playout path is still consumed so counters stay meaningful.
- The two-binary CI E2E passes on a machine with no audio devices: distinct pure-tone fixtures, both processes exit 0, each sink shows the peer's tone above a fixture-derived floor and ≥10× its own tone (own near-absent) in ≥90% of 100 ms windows across the expected overlap, and the transition events fire exactly once per log (spec: Phase outline 2).
- TUI network mode and all Phase 1 behaviour are unchanged.
- `docs/testing.md`'s first-E2E contract describes the shipped reality, not the stale host/join sketch.

## Overall validation

- `cargo test` — all tests pass, including the new two-binary E2E (~10 s wall, no devices needed).
- `cargo clippy --all-targets` and `cargo fmt --check` — clean.
- Manual: `cargo build`, generate or reuse two mono WAVs, run the two headless invocations above in two terminals; both exit 0 within a few seconds of the shorter file ending plus the liveness timeout; each sink WAV plays the other file's audio; each events file is valid JSONL with one `peer_connected`, one `peer_lost`, and periodic `stats`.

## Planning context

Current-tree facts, verified:

- `src/audio/playback.rs:215-236` `render_to_file` — the offline sink precedent: fixed `RENDER_RATE: u32 = 48_000` (`:216`), `hound::WavSpec` 2 channels / 32-bit float (`:223-228`), `write_sample` loop + `finalize`, `PlaybackError::WriteOutput` (`:31`) with `message()` (`:35`).
- `src/audio/clip.rs:49-93` `PreparedClip::from_path`/`from_reader` — WAV decode rules to reuse: ≤2 channels (`:60-65`), int 8/16/24/32-bit or float 32-bit (`:66-75`), zero-rate rejected, amplitude reject at the shared bound (`:89-93`). `sample_rate()` and the field behind it are `#[cfg(test)]` (`:103-104`, `:121-124`); normal builds expose `into_samples()` (`:113`) and `channels()` (`:117`). Passing the file's own rate as `target_rate` makes decode a no-resample load — so the source reads the header rate first, then decodes at it.
- `tests/cli.rs:12-18,75` uses `hound` directly — integration tests can use the package's regular `[dependencies]`; `Command::new(env!("CARGO_BIN_EXE_resonance"))` (`:61`) is the process-spawn precedent.
- The package has no lib target (`src/main.rs` binary only) — integration tests cannot import crate code; the E2E is a pure process test, and the headless runner's IO glue is only externally verifiable.
- No serde anywhere (`Cargo.toml`) — the JSONL schema has fixed keys, integers, and booleans only (no user strings, no escaping), so lines are hand-formatted; no dependency added.
- tokio `rt`/`macros`/`time` available for the runner loop; tunables go in `src/tuning.rs` with one-line doc comments.
- `docs/testing.md:17-30` — the stale first-E2E sketch (host/join CLI, stdout link, latency/fidelity assertions) this phase rewrites.

Phase 1 seams this plan consumes (cited from `phase-1_plan.md`):

- Network handle (task 5): outbound SPSC ring, shared mute flag, shared counters, transition-event ring, bound-address exposure, stop-and-join shutdown. Producer-side `outbound_overflows` counting convention (task 6).
- Live render core (task 4, amended for this phase): the hardware-free constructor is compiled in normal builds (`pub(crate)`, not `#[cfg(test)]`), returning handle + playout producer + reset handle; the headless sink drives frame rendering through it. Prebuffer gating included; visual/AEC taps use `try_push`-and-drop semantics, so leaving them undrained in headless mode is safe by construction.
- `Launch::Network` and the network arm in `main` (task 8).

Seams this plan introduces:

- **Lifecycle core.** A pure decision struct with injected time and network events: when pacing starts (first connected), when to stop sending (source EOF), when stats are due (each elapsed second), which transition events to write, and when to exit (peer gone after having been connected). The runner is thin IO glue around it, verified by the E2E.
- **Pacer.** Pure budget maths: elapsed time × native rate with rounding carry → next due chunk, then EOF.
- **Sink driver.** Renders due frames through the live render core at 48 kHz and appends to the WAV or discards — the playout path is consumed whether or not `--sink` is given.
- AEC is deliberately inert in headless mode (spec's recorded exception): no session is ever constructed — headless has no keyboard to enable it.

Tasks are bottom-up within this one PR — `AGENTS.md` (Tracer bullets): "Tasks need not each be end-to-end, but must leave the branch coherent"; the tracer completes at task 6 and is proven by task 7. Tasks 1-5 land modules unreferenced until task 6; keep commits warning-clean with module-level `#[allow(dead_code)]` removed at task 6.

## Tasks

### Task 1: JSONL event writer

**Changes** — New `src/headless/events.rs` (module declared in `src/main.rs`): a writer over any `io::Write` emitting the spec §State to the UI schema — `peer_connected`, `peer_lost`, `peer_muted` (with `muted`), `stats` (with the five cumulative counters) — with `t` as integer milliseconds from a start `Instant` supplied at construction (the process-start instant — ownership defined in task 6); explicit flush. Hand-formatted lines (fixed schema, no serde).
**Tests** (`src/headless/events.rs`, unit, red first) — byte-exact output line for each event type; `t` computed from injected instants; every line newline-terminated and independently parseable as a JSON object; flush writes through to the underlying writer.
**Files** — Create: `src/headless/events.rs`, `src/headless/mod.rs`; Modify: `src/main.rs` (module decl).
**Verification** — `cargo test headless::events` — all pass; `cargo clippy --all-targets` clean.

### Task 2: Headless file source — decode and pacer

**Changes** — New `src/headless/source.rs`: loads a mono WAV fully at startup at its native rate — reads the header's sample rate (`hound::WavReader::open` + `spec()`), then decodes via `PreparedClip::from_path` with that rate as target (a no-resample load reusing all of `clip.rs`'s validation, `src/audio/clip.rs:49-93`), takes `into_samples()`, and adds a mono-only rule plus a rate rule: the native rate must sit inside the protocol's declared-rate bounds (reuse phase-1 task 1's constants so source admission and packet validation cannot diverge); failures carry `message()` for main's exit-1 path. The loaded native rate is part of the source's contract — it is what main hands the network thread as the capture rate. A pacer holding the samples: given the elapsed time since pacing began, yields the next due chunk (elapsed × native rate, with rounding carry so no sample is dropped or doubled) and reports EOF once all samples are yielded.
**Tests** (`src/headless/source.rs`, unit, red first) — a stereo file is rejected with a mono-only message; unsupported bit depths and over-amplitude samples rejected via the reused rules; a 44.1 kHz file loads with native rate 44 100 and its exact sample count (the rate the network thread will declare); files below and above the protocol rate bounds are rejected with a rate message; pacing across uneven tick intervals at 44.1 kHz and 48 kHz yields cumulative samples equal to elapsed × rate with no drift; EOF exactly after the final sample and never before; nothing yielded before pacing begins.
**Files** — Create: `src/headless/source.rs`; Modify: `src/headless/mod.rs`, `src/audio/mod.rs` (expose the clip decode entry to the headless module).
**Verification** — `cargo test headless::source` — all pass.

### Task 3: Headless sink driver

**Changes** — New `src/headless/sink.rs`: drives the Phase 1 live render core (hardware-free constructor, `phase-1_plan.md` task 4) at a fixed 48 kHz. Its time origin is the process-start `Instant` (the same origin as event `t`): the first render covers everything elapsed since process start as leading silence, so sink sample index and event milliseconds share one clock (sample ≈ `t` × 48) — the anchor task 7's oracle relies on. Given elapsed time, it renders the due number of stereo frames through the callback core and either appends them to a hound WAV (48 kHz / stereo / 32-bit float, `render_to_file` precedent `src/audio/playback.rs:223-236`) or discards them when no `--sink` was given; `finalize` on close. The playout ring is consumed identically in both modes.
**Tests** (`src/headless/sink.rs`, unit, red first) — the written WAV has exactly the precedent spec (channels, rate, format); a tone pushed into the playout ring appears in the file after the prebuffer's leading silence; a sink constructed a known delay after its origin instant emits exactly that delay of leading silence first, so a timestamp maps to frame index `t` × 48; frame budgeting across uneven ticks renders exactly elapsed × 48 000 frames; discard mode leaves the playout ring as empty as write mode does; a closed sink is a readable, finalised WAV.
**Files** — Create: `src/headless/sink.rs`; Modify: `src/headless/mod.rs`.
**Verification** — `cargo test headless::sink` — all pass.

### Task 4: Network thread — EOF send stop

**Changes** — The network handle gains a stop-sending signal, distinct from mute (spec: Headless lifecycle): the thread observes it within one loop tick, after which no further datagrams of either type are ever sent this process (at most one send already in flight completes — immaterial to the gone timing, which keys off the last packet); the receive side stays fully live (state, playout, counters). Set by the runner on source EOF. (Landed limitation, recorded in TODO.md: the send path emits only full ~10 ms frames, so the source's trailing sub-frame remainder is never sent, and the terminal stop can cut off a queued backlog under scheduler stalls; a final-review flush-then-stop redesign was declined — no acceptance criterion requires tail delivery, and framing is redone at the codec rung.)
**Tests** (`src/net/thread.rs`, socket, red first) — after setting the signal and draining the peer socket for a settle window of one loop tick plus one ping cadence, zero datagrams of either type arrive across several further ping cadences, even with fresh outbound samples queued; inbound packets still update state (a fresh flagged ping still refreshes liveness and mute); stop-sending wins over an unmuted flag.
**Files** — Modify: `src/net/thread.rs`.
**Verification** — `cargo test net::` — all pass.

### Task 5: Headless lifecycle core and runner

**Changes** — In `src/headless/mod.rs`: the pure lifecycle core (Planning context seam) plus the runner. (Landed detail: exactly-once edges are derived through one known-state edge machine fed first by the drained transition-event ring (exactly-once, change-only from the session, applied in order) and then by the polled state atomics as a fallback for any event the best-effort ring dropped. The network thread stores each state atomic *before* pushing its event, so a drained gone event can never be followed by a stale-connected poll that fabricates a reconnect; a sticky `ever_gone` bit makes exit-on-gone deterministic even in the theoretical case where a full ring drops the gone event and the polled level has already recovered. A momentary gone that instantly recovers still exits — deterministic CI semantics.) The runner loop: tick; observe connection and peer-mute state; let the core decide — start pacing on first connected, feed due source samples into the outbound ring (producer-side overflow counting, Phase 1 convention), signal stop-sending on EOF (task 4), drive the sink (task 3), write due transition and stats events (task 1); on the exit decision, flush sink and events and return. No TUI, no keyboard, no cpal, no AEC session.
**Tests** (`src/headless/mod.rs`, lifecycle core with injected time and event sequences, red first) — no pacing before the first connected; EOF triggers exactly one stop-sending signal; exit fires only on gone-after-connected, never from initial waiting; `peer_connected` and `peer_lost` decisions exactly once each across a connect → gone sequence; `peer_muted` decided only on change; stats due once per elapsed second. The runner's IO glue is deliberately left to the task 7 E2E — there is no lib target to drive it in-process.
**Files** — Modify: `src/headless/mod.rs`.
**Verification** — `cargo test headless::` — all pass.

### Task 6: CLI headless flags and main wiring

**Changes** — `--headless`, `--source FILE`, `--sink FILE`, `--events FILE` extend the network launch (spec: CLI and modes): `--headless` requires network mode and `--source`; `--source`/`--sink`/`--events` require `--headless`; missing values and duplicates rejected; `USAGE` updated. `src/main.rs`: captures the process-start `Instant` as its first act (the `t` origin for every event, spec: State to the UI); the headless network arm loads the source (its errors surface before any socket or device is opened), starts the network thread with the file's native rate as the capture rate, builds the 48 kHz live render core with the sink driver (both clocked from the process-start instant), and runs the headless runner — never touching cpal or ratatui; startup failures exit 1 with `message()`; a clean runner return exits 0. Removes the transitional `#[allow(dead_code)]` markers.
**Tests** (`src/cli.rs` unit; `tests/cli.rs` binary, both red first) — unit, each rule isolated with every other prerequisite valid: full and minimal (no sink, no events) headless parses; `--headless --source f.wav` without network flags; `--port`/`--peer`/`--headless` without `--source`; each of `--source`/`--sink`/`--events` alongside valid `--port`/`--peer` but without `--headless`; missing values; duplicates; existing launches unaffected. Binary (device-free): `--headless` without `--source` exits 2 with reason + usage; `--port`/`--peer`/`--headless` with a nonexistent source file exits 1 with a message naming the file.
**Files** — Modify: `src/cli.rs`, `src/main.rs`, `tests/cli.rs`.
**Verification** — `cargo test` — all pass; `cargo clippy --all-targets` clean.

### Task 7: Two-binary CI E2E

**Changes** — New `tests/headless_e2e.rs`: writes two fixtures (440 Hz × 3.0 s and 1 kHz × 4.0 s, 48 kHz mono f32, amplitude 0.5); allocates two free UDP ports by binding `127.0.0.1:0` and dropping; up to three attempts — a bind-failure exit kills and waits for the companion process, then retries with fresh ports and fresh output paths; the whole test runs under a 30 s deadline (on expiry, kill both, fail, and print each child's captured stderr). Oracle (spec: Phase outline 2): both exit 0; every event line parses as a JSON object with `event` and integer `t`, and `t` values are non-decreasing within each log; `peer_connected` and `peer_lost` exactly once per log. Tone analysis on each sink's left channel (both channels are the same duplicated mono by construction): anchor at that instance's own `peer_connected.t` mapped to sink samples (`t` × 48 per ms) plus the 500 ms guard; take consecutive non-overlapping 100 ms windows across min(fixture durations) minus 1 s of guards — 20 windows for the 3 s/4 s fixtures; per window, Goertzel band energy at 440 Hz and 1 kHz; the floor is 1% of the peer fixture's own per-window band energy, computed from the fixture file itself. A window passes when peer-tone energy ≥ the floor, ≥ 10× the own-tone energy, and the own-tone energy is below the floor; require ≥ ceil(0.9 × 20) = 18 passing windows per sink. Each log must also contain `stats` lines carrying all five counters, at least one per full elapsed second of the run minus one for cadence slack, with every counter non-decreasing across the log.

A second scenario in the same file verifies the runner's event bridge the two-binary case cannot (mute needs a keyboard): spawn one headless instance with a short (~1 s) fixture; the test itself poses as the peer on the configured port, hand-crafting datagrams to spec §Protocol's normative byte layout (no lib target to import — an independent check of the wire contract): valid pings with a fixed epoch and advancing sequences, flag muted after connection, then unmuted, then stop sending. Assert the instance's log shows `peer_connected` once, `peer_muted` true then false in order, `peer_lost` once after the liveness timeout, and the process exits 0.
**Tests** — this task is the test (layer-2 of `docs/testing.md`); red first against any gap tasks 1-6 left.
**Files** — Create: `tests/headless_e2e.rs`.
**Verification** — `cargo test --test headless_e2e` — passes in ~10 s with no audio devices.

### Task 8: Rewrite `docs/testing.md`'s first-E2E contract

**Changes** — Replace the stale sketch (`docs/testing.md:17-30`) with the shipped contract: symmetric `--port`/`--peer` CLI (no host/join, no stdout link), EOF-driven deterministic exit, raw PCM (no encode/encrypt stages yet), the actual event sequence and tone-based oracle from task 7, and latency/dropout/fidelity assertions explicitly deferred to later rungs. Update the seam status: headless mode, file source/sink, and the event log landed at this rung.
**Tests** — none: documentation only.
**Verification** — the rewritten section matches spec §Phase outline 2 and `tests/headless_e2e.rs`; `cargo test` unaffected.
