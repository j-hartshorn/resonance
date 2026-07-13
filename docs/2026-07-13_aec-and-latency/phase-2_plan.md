# Plan: Opt-in AEC and latency readout — Phase 2: Opt-in AEC

## Source

- Spec: `docs/2026-07-13_aec-and-latency/spec.md`, Phase 2.
- Builds on phase 1 (`phase-1_plan.md`) landing as planned: `BatchMeta` and the pairing/orphan logic (phase 1 task 2), the output-latency atomic (phase 1 task 1). Phase 1 is not yet merged, so references to those surfaces cite the phase-1 plan, not file:line; existing-code references are file:line as usual.

## Acceptance criteria

- Settings view shows `[e] aec: off` by default; `e` toggles it on/off. `e` is inert in the Controls view, under any observable error (matching `v`), and on key repeat/release.
- Mic-only run: enabling AEC keeps the mic visualiser live (silence reference); disabling restores the direct path.
- With `--input-file` over speakers (manual, comparative per the spec): with nobody speaking and playback at conversational volume, toggling AEC on produces a clearly visible drop in playback-correlated mic energy versus off, repeatable across toggles of the same passage.
- A runtime output failure while AEC is on leaves the app running and the mic view live; AEC continues against synthetic silence.
- With AEC off, the mic path is byte-identical to today: no processing, no held-back samples.
- The audio callbacks gain no locks, allocation, or logging (the reference tap included).
- Deterministic tests prove, without hardware: convergence (mono and anti-phase stereo), no high-pass (a 60 Hz tone survives), no 32 kHz band-limit (an 18 kHz tone survives), 10 ms framing across push and batch boundaries with offset-adjusted delay terms, the shortfall/backlog safety valves, and the lifecycle resets.

## Overall validation

- `cargo test` — full suite green, including regenerated settings snapshots.
- Manual: `cargo run -- --input-file <wav>` on speakers → `,` → `e` → `p`; switch to amplitude view and toggle `e` across the same passage — visible drop when on, echo returns when off. `cargo run` (mic-only) → `e` toggles without error.

## Planning context

- Sonora API (verified in `sonora-0.1.0` source): builder `AudioProcessing::builder().config(..).capture_config(..).render_config(..).build()` (`src/audio_processing.rs:334-365,439-444`); f32 process calls take *deinterleaved* channel slices of exactly 10 ms (`rate / 100` frames) and both require a `dest` (render's is discarded) (`src/audio_processing.rs:611-667`, `src/stream_config.rs:35-37`); `set_stream_delay_ms(i32)` clamps to [0, 500] and returns `Err(StreamParameterClamped)` on clamp - ignored per spec (`src/audio_processing.rs:564-599`).
- Config traps, both spec-recorded: `EchoCanceller::default()` enforces a high-pass filter - override to `false` (`src/config.rs:169-191`); `Pipeline::default()` band-limits internal processing to 32 kHz - set `MaxProcessingRate::Rate48kHz` (`src/config.rs:96-103`). `multi_channel_render: true` whenever the reference has two channels (`src/config.rs:78-100`).
- Cold restart = build a fresh `AudioProcessing` via the builder; `initialize()` exists but is documented as the FFI path (`src/audio_processing.rs:459-463`).
- Reference channel content follows `write_frame` (`src/audio/playback.rs:295-322`): mono file duplicates across channels; stereo maps L/R to the first two; stereo on a mono device averages. The tap carries what the device renders on its first `min(device_channels, 2)` channels.
- The renderer emits audio in three sites - playing (`src/audio/playback.rs:273`), EOF pad (`:277`), idle/failed silence (`:290`); the reference tap mirrors all three so the reference is exactly what the device renders, zeros included.
- Reference backlog bound: **4 render frames (40 ms)**. Rationale: worst benign transient is about two output callbacks (~21 ms at 512-frame buffers) plus two app frames (~17 ms); beyond that is real backlog. Well within AEC3's delay-estimation range.
- Ring items for the reference are `[f32; 2]` frames (second element zero on a mono device), so a partial `push_iter` can never split a frame across the admitted boundary; metadata counts whole frames.
- Deterministic test noise: a small inline LCG - no new dev-dependency (project has no `rand`).
- Callback cadence ~93 Hz (512 frames at 48 kHz) vs 120 FPS drain (`src/tuning.rs:35`); a 10 ms capture frame regularly spans two callback batches, which is what activates the spec's offset-adjusted timestamps.
- `Settings::new` renders labelled lines in two branches (`src/ui/settings.rs:35-46`); `ui::render` threads view data from `App::frame`'s snapshots (`src/ui/layout.rs:100-125`, call site `src/app.rs:235-244`). Five snapshots render the settings panel and regenerate: `wide_settings`, `stacked_settings`, `wide_amplitude_settings`, `wide_playback_settings`, and - despite its name - `wide_amplitude_mic_error_layout`, which passes `show_settings: true` (`src/ui/layout.rs:275-277`). Regenerate with `INSTA_UPDATE=always cargo test`, hand-review all five diffs.
- Convention: UI reads per-frame snapshots, never live state (`docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md:8`).

## Tasks

### Task 1: Echo-cancelling processor wrapper proves sonora end to end

**Implementation notes (post-hoc)** — three empirical findings changed details:
- sonora 0.1.0 (crates.io) panics in `sonora-aec3`'s `AdaptiveFirFilter::update_size` whenever the adaptive filter shrinks (`zero_filter` slices `h[old..new]` with `old > new`). Sustained genuinely-stereo render content triggers it deterministically ~2 s in, when the multichannel content detector switches the AEC from its initial mono-downmix mode to true stereo processing. Upstream `main` already carries the fix (early-return guard in `zero_filter`), unreleased; the dependency is pinned to git rev `70c67360` instead of the crates.io release.
- AEC3 engages true stereo processing only after 2 s of detected stereo content (`stereo_detection_hysteresis_seconds: 2.0`); the stereo convergence test feeds 6 s so the canceller can reconverge after the switchover.
- With the high-pass override off, AEC3 still shaves ~12% of a 60 Hz tone's energy internally (bin 0 of the suppressor). The no-high-pass threshold is 80% retention, not the planned 90% - the enforced high-pass leaves under 1%, so the discrimination is unambiguous.

**Changes** — `cargo add sonora`. New `src/audio/aec.rs` with a `Processor` wrapping `AudioProcessing`: echo canceller only (`enforce_high_pass_filtering: false`), `Rate48kHz`, `multi_channel_render` when the reference has two channels, capture `StreamConfig(mic_rate, 1)`, render `StreamConfig(ref_rate, ref_channels)`. Methods over 10 ms deinterleaved frames: feed a render frame, process a capture frame returning the processed samples, set the stream delay. This task retires the spec's headline risk - an unproven engine - before anything is built on it.

**Tests** (`src/audio/aec.rs`, unit, red first) —
- Convergence: 48 kHz mono; LCG-noise reference; capture = the same noise delayed 480 samples and attenuated ×0.5; feed frame pairs with the correct delay hint for ~2 s; the final 200 ms of output carries under 10% of the capture energy.
- Stereo discrimination: reference L = noise, R = −L (anti-phase; a mono downmix is exactly zero); capture = echo of L only. Same threshold: final 200 ms output energy under 10% of capture energy - fails red if sonora silently processes mono (`multi_channel_render` unset), since a zero reference cancels nothing.
- No high-pass: silent reference, capture = 60 Hz tone; the final 200 ms of output retains at least 90% of the capture energy.
- No band-limit: silent reference, capture = 18 kHz tone; the final 200 ms of output retains at least 90% of the capture energy (fails red at the 32 kHz default, whose 16 kHz Nyquist removes it).

**Files** — Modify: `Cargo.toml`, `Cargo.lock`, `src/audio/mod.rs`; Create: `src/audio/aec.rs`.

**Verification** — `cargo test` — green.

### Task 2: Playback renderer taps the rendered reference

**Changes** — `BatchMeta` and the cumulative-counter pairing consumer (phase 1 task 2) generalise out of `src/audio/capture.rs`/`src/app.rs` into a shared `src/audio/batch.rs`; the capture side re-uses them unchanged (phase 1's pairing tests keep passing). This gives the reference side the identical pairing mechanism the spec mandates - coverage, cumulative totals, orphan detection, discontinuity marking - instead of a second bespoke implementation. The playback renderer pushes one `[f32; 2]` reference frame per rendered device frame - the first `min(device_channels, 2)` channels as written, all three render sites - into a reference ring, then one `BatchMeta` per callback (app-monotonic `Instant`, output device latency `playback − callback` from `OutputCallbackInfo`, admitted frame count, cumulative total, discontinuity flag) under exactly the capture-side contract. `PlaybackHandle` exposes the reference consumers and the reference channel count. `test_playback` gains the reference side.

**Tests** (`src/audio/playback.rs`, unit, red first) — mono file on a stereo device taps `[s, s]`; stereo taps `[L, R]`; stereo on a mono device taps `[avg, 0]` with channel count 1; idle and EOF silence tap zeros; a full reference ring admits fewer frames than offered and marks the discontinuity while the audible output is unaffected; metadata carries the device latency from a constructed `OutputCallbackInfo` and cumulative totals across callbacks.

**Files** — Create: `src/audio/batch.rs`; Modify: `src/audio/capture.rs`, `src/audio/playback.rs`, `src/audio/mod.rs`, `src/app.rs` (adopts the shared pairing consumer for its capture-side pairing state).

**Verification** — `cargo test` — green, including phase 1's capture and pairing tests unchanged.

### Task 3: AEC session cancels against silence

**Changes** — `Session` in `src/audio/aec.rs`, owning a `Processor` built for a source (this task: silence at the capture rate, mono). The app-facing intake: paired capture batches (samples plus their `BatchMeta`-derived record) accumulate in a staging buffer that preserves batch attribution. The session assembles 10 ms capture frames across push and batch boundaries, holding remainders with their attribution. Per frame, in order: one silent render frame; `set_stream_delay_ms` with the capture term - the frame's first sample's device latency + its app-clock age at the process call, offset-adjusted within its batch at the capture rate, render term zero; process; return the processed samples. An incoming discontinuity flag resets the session - fresh processor, cleared staging - and that push's samples pass through unprocessed. A `#[cfg(test)]` accessor exposes the last delay passed, following `PlaybackHandle::fail()`'s pattern (`src/audio/playback.rs:210-213`).

**Tests** (`src/audio/aec.rs`, unit, red first) — pushing 480+33 samples at 48 kHz processes one frame and holds 33; the held remainder starts the next frame and its delay uses the offset-adjusted first-sample timestamp - bracket-asserted with fabricated batch instants (`d + offset_age(before) ≤ delay ≤ d + offset_age(after)` around the push); a frame spanning two batches attributes its first sample to the older batch; a discontinuity resets and passes samples through unprocessed, and the next clean push processes again; sample counts in equal sample counts out across many pushes, modulo the staged remainder; the delay never goes below zero.

**Files** — Modify: `src/audio/aec.rs`.

**Verification** — `cargo test` — green.

### Task 4: Session consumes the real reference with safety valves

**Changes** — `Session` gains the reference intake: `[f32; 2]` frames with their `BatchMeta`-derived records enter a FIFO holding at most 4 render frames (40 ms). Before each capture frame the session consumes exactly one 10 ms render frame FIFO-order, deinterleaved to the processor's channel layout. Shortfall zero-fills the remainder of that render frame; a frame that *starts* synthetic contributes a zero render term. Any reference-side fault - backlog beyond the bound (oldest frames dropped), an incoming reference discontinuity flag, or orphan reference frames - resets the session (fresh processor, both stagings cleared) *and* bypasses that frame's capture samples byte-identically, per the spec's reset-and-bypass rule; processing resumes with the next clean frame. The full delay becomes render term + capture term: render term = the render frame's first sample's output device latency − its app-clock age at the process call, offset-adjusted at the reference rate, negative allowed; the sum floors at zero before the `i32` call.

**Tests** (`src/audio/aec.rs`, unit, red first) — exactly one render frame consumed per capture frame, FIFO order; shortfall zero-fills and the render term is zero; a backlog of 5+ frames drops the oldest, resets, and passes that frame's capture through byte-identically; a reference discontinuity likewise resets and bypasses byte-identically; the combined delay bracket-asserts from fabricated metadata on both sides, including a render frame split across reference batches; unequal rates (capture 48 kHz, reference 44.1 kHz): each paired frame consumes exactly 480 capture samples and 441 reference frames, offset adjustments use each side's own rate, and sustained feeding at both rates neither drops nor misframes either stream (counts reconcile modulo the stagings); anti-phase stereo cancellation succeeds end to end through the session (staging, framing, and real processor together; final 200 ms output energy under 10% of capture energy); after a reset, cancellation reconverges to the same threshold.

**Files** — Modify: `src/audio/aec.rs`.

**Verification** — `cargo test` — green.

### Task 5: `e` toggle wires the session into the app

**Implementation notes (post-review)** — the final whole-branch review found the reset-and-bypass contract defeated end to end: the app drains the whole queued reference backlog before any capture, and a clean chunk after a mid-backlog fault un-latched the bypass in the same frame, so the faulting frame's capture was processed rather than bypassed. `Session::push_reference` now reports faults and `drain_reference` stops feeding the session for the remainder of that drain (the rings still drain to discard), keeping the bypass latched until the next frame's clean reference.

**Changes** — `App` gains the AEC flag (default off) and an optional `Session`. `e` in the settings view toggles: enabling builds a session for the current source (playback present → reference rate and channel count; otherwise silence at the capture rate); disabling drops it. Inert in Controls, under any observable error (exactly `v`'s guard), and on repeat/release. In `frame()`, the reference side drains and pairs *before* the capture side, so paired reference is admitted to the session ahead of the capture frames processed against it; orphan reference frames (no metadata) are discarded and signalled to the session as a reference discontinuity. Paired drained mic batches route through the session when on and the visualiser receives the session's output. Reference feeding is source-scoped: only a playback-source session receives reference; with a silence-source session (mic-only, or after an output failure) the reference rings drain to discard - queued pre-failure reference can never reach the fresh session by construction. The rings drain every frame regardless of the toggle so they never silently overflow. An output failure latched by the frame while AEC is on drops the session and builds a silence-source one - the spec's discard-unconsumed-reference transition. The settings panel adds `[e] aec: off|on` in both branches, threaded through `ui::render` from the per-frame snapshot. The five settings-rendering snapshots regenerate (list in Planning context, including `wide_amplitude_mic_error_layout`).

**Tests** — red first at the app layer, then the widget:
- `src/app.rs` (unit): default off; `e` toggles both ways in Settings; inert in Controls, on repeat/release, under a latched mic error, under an observable-but-unlatched error (matching the existing `v` tests); with AEC on, a 513-sample push yields a 480-sample visualiser drain that frame (10 ms framing holds 33 back) while off yields all 513 - the behavioural proof the path routes through the session; toggling off restores the direct path byte-identically; cold restart: stage a 33-sample remainder, toggle off then on, push 447 samples (= 480 − 33) and assert *zero* visualiser output that frame - a surviving stale remainder would complete a frame and emit 480; an output failure latched while on, with non-zero reference queued in the ring, keeps the mic visualiser live on subsequent frames, drains the ring fully, and feeds none of it to the rebuilt silence-source session; orphan reference frames (metadata entry lost) on a warmed playback-source session bypass that frame's capture byte-identically and processing resumes on the next clean input; reference rings are fully drained each frame with AEC off.
- `src/ui/settings.rs` (unit, buffer render): `[e] aec: off` renders in the mic-only branch and the playback branch; `on` when enabled; following the existing row-assertion pattern.
- Snapshots: regenerate; the diff shows only the added aec line, in exactly the five settings-rendering snapshots.

**Files** — Modify: `src/app.rs`, `src/ui/settings.rs`, `src/ui/layout.rs`, `src/ui/snapshots/*` (settings subset).

**Verification** — `cargo test` — green. Manual: the Overall validation demo - speakers, `e` toggling across the same passage, visible comparative drop; mic-only `e` toggles cleanly.
