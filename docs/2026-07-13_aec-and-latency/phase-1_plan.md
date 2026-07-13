# Plan: Opt-in AEC and latency readout — Phase 1: Latency readout

## Source

- Spec: `docs/2026-07-13_aec-and-latency/spec.md`, Phase 1.

## Acceptance criteria

- Mic-only run (`cargo run`) shows two dimmed lines under `◉ you`: `in N ms` and `out —`, where N is a whole-millisecond figure updating live.
- Run with `--input-file` shows both figures: `in N ms` and `out M ms`.
- Both lines render complete (no truncation) in the standard wide (100×30) and stacked (81×54) layouts.
- A runtime mic failure renders `in —` from the frame that latches the error; a runtime output failure renders `out —` likewise. Start-up failures keep the existing exit-before-TUI behaviour.
- `in` is attached to the samples actually consumed: device/OS input latency plus ring sit time, reported for the oldest batch drained that frame, so backlog growth is visible in the number (asserted in tests, not by eye).
- After a metadata discontinuity, `in` renders `—` until a frame completes with fully paired sample/metadata consumption.
- The audio callbacks gain no locks, allocation, or logging.

## Overall validation

- `cargo test` — full suite green, including regenerated layout snapshots.
- Manual: `cargo run` (expect `out —`) and `cargo run -- --input-file <wav>` (expect both numbers, plausible values, live updates); resize between wide/stacked layouts and confirm the line renders in both.

## Planning context

- `ui::render` signature and its single call site: `src/ui/layout.rs:100-125`, `src/app.rs:235-244`. `PlaybackView` (`src/ui/layout.rs:16-22`) is the existing pattern for passing view data; a `LatencyView` with two `Option<u64>` millisecond fields follows it.
- The participants panel spans the full column height in both layouts (`src/ui/layout.rs:58,80`), so extra text lines need no layout maths changes. But it is narrow: at the standard 100-column wide layout it gets 20 columns, leaving 16 content cells inside borders and padding (`src/ui/participants.rs:9-12`), and `Paragraph` without wrap truncates. `in 341 ms` (worst case, 9 cells) fits; a combined one-liner does not - hence the spec's two-line format.
- No dim colour exists in the palette (`src/ui/theme.rs`); use `Modifier::DIM` on the latency line rather than growing the palette.
- The capture callback core to extend: `src/audio/capture.rs:120-146`; the `Capture` struct returned to the app: `src/audio/capture.rs:50-56`, destructured at `src/app.rs:203-209`. `App::new` and its in-module tests construct from bare rings (`src/app.rs:57-77`, e.g. `src/app.rs:300-306`) — the added metadata consumer ripples through those helpers.
- The output callback receives and ignores `OutputCallbackInfo` (`src/audio/playback.rs:368`); `Shared` already carries cross-thread atomics (`src/audio/playback.rs:90-102`); the hardware-free test harness is `test_playback` (`src/audio/playback.rs:390`).
- cpal's timestamp types have public constructors, so latency helpers are unit-testable without hardware: `InputCallbackInfo::new`, `OutputCallbackInfo::new`, `StreamInstant::new` (`cpal-0.18.1/src/timestamp.rs`). `StreamInstant` subtraction saturates to zero (`cpal-0.18.1/src/timestamp.rs:234-242`).
- 18 insta snapshots under `src/ui/snapshots/` all include the participants panel and will churn. cargo-insta is not installed; regenerate with `INSTA_UPDATE=always cargo test`, then review the diff by hand.
- Convention: UI reads per-frame state snapshots, never live atomics (`docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md:8`). `out` therefore renders from the per-frame playback state snapshot (`Output::state`), and `in` from the per-frame latched `frozen` flag, matching the existing freeze semantics.
- Semantics decided at plan level (within the spec's contract):
  - Callback cadence (~93 Hz for 512-sample batches at 48 kHz) is below the 120 FPS frame rate, so some frames drain nothing; zero-drain frames hold the previous `in` value - an ~8 ms-old measurement is not stale in the spec's sense.
  - Phase 1 drains whole covered batches only (the drain never stops mid-batch), so the offset within a batch is always zero; the spec's offset-adjusted timestamps activate in phase 2 where 10 ms framing splits batches.
  - The callback pushes samples first, then the metadata entry (admitted count is only known after the sample push). The consumer never pops samples beyond metadata coverage for *pairing*; in the worst case one callback's samples wait one frame (~8 ms) for their metadata, which is imperceptible in the visualiser.
  - Pairing is self-healing via cumulative counters: the callback keeps a local running total of admitted samples, and each `BatchMeta` records the total at its batch's start. The consumer keeps its own running total of popped samples, so after a lost or rejected metadata entry (`ringbuf`'s `try_push` returns the element on a full ring while `push_iter` has already committed the samples, `ringbuf-0.5.0/src/traits/producer.rs:60-94`) it deterministically identifies orphan samples - popped counts below the next entry's start - drains them to the visualiser unpaired, and realigns at that entry's boundary. No capacity invariant between the two rings is needed.
  - Rounding is to the nearest millisecond.

## Tasks

### Task 1: Output stream publishes its device latency

**Changes** — The output callback computes `playback − callback` from `OutputCallbackInfo` each callback and publishes it through `Shared` (an `AtomicU64` of nanoseconds, `u64::MAX` sentinel for "never published"). `PlaybackHandle::output_latency() -> Option<Duration>` returns `None` until the first callback publishes. A pure helper derives the duration from `OutputStreamTimestamp` (saturating, per cpal's semantics). `test_playback` gains access to the shared slot so tests can simulate publication.

**Tests** (`src/audio/playback.rs`, unit) — red first: `output_latency()` is `None` on a fresh handle and `Some(d)` after a callback-side publish. Helper: normal timestamps yield the positive difference; `playback` earlier than `callback` saturates to zero.

**Files** — Modify: `src/audio/playback.rs`.

**Verification** — `cargo test` — green.

### Task 2: Capture batch metadata and the per-frame `in` figure

**Changes** — Two halves of one measurement, meeting at `App::frame`:

- `src/audio/capture.rs`: a `BatchMeta` value (app-monotonic `Instant`, device-latency `Duration` from `callback − capture`, admitted sample count, cumulative admitted total at batch start, discontinuity flag) pushed into a metadata side ring after each callback's sample push. A partial or rejected sample push, or a failed metadata push, sets a pending-discontinuity flag carried by the callback into its next successful entry. The callback core is extracted into a function testable with bare rings; `Capture` returns the metadata consumer alongside the sample consumer.
- `src/app.rs`: `App` owns the metadata consumer and pairing state, including its running total of popped samples. `frame()` pops metadata entries and drains exactly the covered number of samples per entry (whole batches, never beyond coverage for pairing). Cumulative counters realign after gaps: samples below the next entry's start are orphans, drained to the visualiser but unpaired. Per frame, `in` = the oldest *paired* batch's device latency + (`Instant::now()` − that batch's instant), held as `Option<Duration>`: previous value on zero-drain frames, `None` while the mic error is latched, `None` on any frame containing a discontinuity flag, coverage mismatch, or orphan drain, until a frame completes fully paired.

**Tests** — red first at the capture layer, then the app layer:

- `src/audio/capture.rs` (unit): full push records admitted == offered with no discontinuity; a full sample ring records admitted < offered and marks the discontinuity; a full metadata ring carries pending discontinuity into the next entry; the device-latency helper computes `callback − capture` from a constructed `InputCallbackInfo` and saturates when capture is later.
- `src/app.rs` (unit): `in` is bracketed deterministically - with a fabricated batch instant `t` and device latency `d`, taking `before = Instant::now()` ahead of `frame()` and `after` behind it, assert `d + (before − t) ≤ in ≤ d + (after − t)` - proving the reported age belongs to the oldest paired batch (a newest-batch regression falls outside the bracket); a backlog of old batches reports the oldest batch's age, not the newest; zero-drain frames hold the previous value; a discontinuity yields `None` and a subsequent clean frame recovers a value; the resync sequence end to end: samples admitted → their metadata entry lost → older pairs drain normally → next successful entry arrives disc-flagged → orphans drain to the visualiser unpaired → `in` is `None` that frame → the following fully-paired frame recovers, with no orphan assigned the later entry's timestamp; a latched mic error yields `None`; samples beyond metadata coverage are not popped until their entry arrives; visualiser behaviour (existing drain tests) is preserved.

**Files** — Modify: `src/audio/capture.rs`, `src/app.rs`.

**Verification** — `cargo test` — green, including all pre-existing drain/freeze tests.

### Task 3: Latency line under `◉ you`

**Changes** — `LatencyView { input: Option<u64>, output: Option<u64> }` (whole milliseconds) added beside `PlaybackView` in `src/ui/layout.rs`. `Participants` takes it and renders `◉ you` plus two `Modifier::DIM` lines, `in 8 ms` and `out 12 ms`, with `—` for `None` values (`out —`). `ui::render` threads it through. `App::frame` snapshots `PlaybackHandle::output_latency()` into `Output` alongside the existing per-frame `state` snapshot - the view never reads the live atomic - and the view builds from the snapshots: `input` from task 2's figure rounded to nearest ms, `output` from the snapshot rounded, forced to `None` when the frame's state snapshot is `Error` or there is no playback. All 18 layout snapshots regenerate.

**Tests** — red first at the widget:

- `src/ui/participants.rs` (unit, buffer render): both values present renders `in 8 ms` and `out 12 ms` on separate lines; `None` output renders `out —`; both `None` renders `in —` / `out —`; the latency lines carry `Modifier::DIM` and the name line does not; a 3-digit value (`in 341 ms`) renders complete in a 16-cell-wide content area.
- `src/ui/layout.rs` (unit): at 100×30 wide and 81×54 stacked, both latency lines appear complete in the participants panel - guards against re-blessing truncated output through snapshot regeneration.
- `src/app.rs` (unit): the view's `output` is `None` when the per-frame playback state is `Error` even though the handle still returns `Some`; a publication into the atomic after `frame()` does not alter the already-prepared view; `None` without playback; rounding to nearest ms.
- Snapshots (`src/ui/layout.rs`): regenerate via `INSTA_UPDATE=always cargo test`; review the diff shows only the added participants lines.

**Files** — Modify: `src/ui/participants.rs`, `src/ui/layout.rs`, `src/app.rs`, `src/ui/snapshots/*` (regenerated).

**Verification** — `cargo test` — green. Manual: `cargo run` shows dimmed `in N ms` / `out —` under `◉ you`; `cargo run -- --input-file <wav>` shows both numbers live.
