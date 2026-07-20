# Spec: Spatial peer voice - the remote voice takes a hexagon seat

## Context

Everything the network rung delivers arrives centred: the loopback slice (`docs/2026-07-15_loopback-peer-audio/spec.md`) proved capture → network → playout, but the peer's voice is duplicated mono to both ears (`src/audio/playback.rs`, `write_frame`), untouched by the spatial pipeline that stage 1 of the experiment validated. The two proven tracks - offline per-seat BRIR spatialisation with a live 3-way toggle (`docs/2026-07-13_spatial-perceptual-test/spec.md`) and live peer audio - have never met.

This spec joins them: the remote peer's live stream is convolved in real time with the BRIR for its hexagon seat, and the existing spatial/centred/dry toggle works mid-call on the identical pipeline. It also introduces the real seat model in miniature: seats are absolute hexagon positions numbered in join order (0 originator, 1 opposite, 2 hard left, 3 forward right, 4 forward left, 5 adjacent right); each instance announces its seat in pings, and the relative azimuth each listener hears derives from the seat difference - the vision's consistency guarantee (A hears B left ⇒ B hears A right) falls out of geometry rather than convention. With two peers the default is the first pair opposite (seats 0/1, via a deterministic ordering key), which renders at 0°; `--seat` overrides for experiments where the direction should be audible.

The offline renderer convolves whole buffers ahead of time (`src/audio/spatial.rs`); a live stream needs streaming partitioned convolution - the one genuinely new capability, and the piece stage 2 of the experiment (live LAN sessions) cannot exist without. The crates research anticipated this rung: `sofar`'s pure-Rust partitioned convolver is the ranked pick (`docs/research/rust-spatial-audio-crates.md`).

## Goals

- The remote peer's live voice renders at its hexagon seat through per-seat BRIR convolution, in real time, at the ingress side of the playout path - mismatched device rates, prebuffer, and underrun behaviour all unchanged.
- `[s]` cycles spatial / centred-in-room / dry mid-call with the existing click-free crossfade; placement is the only variable between spatial and centred (identical pipeline, `decisions.md` §11). Default mode is spatial.
- Seats are absolute hexagon positions in join-order numbering (0 originator, 1 opposite, 2 L60°, 3 R30°, 4 L30°, 5 R60° from seat 0's perspective); each instance claims one via `--seat N` or the zero-config default (ordering key → seats 0 and 1), announces it in every ping, and renders the peer at the azimuth derived from the seat difference - any distinct pair maps onto the five measured BRIRs.
- Seat collision approximates deny-and-retry: the ordering-key loser exits with a clear seat-conflict error naming the fix; the winner stays up and surfaces the event.
- The participants panel shows your seat number on your row and the peer's seat number plus heard direction on theirs.
- Mode loudness relies on the unit-energy BRIR normalisation plus one fixed dry-lane calibration (`1/√2`) - no adaptive gain stage; adaptive matching goes to the backlog (`TODO.md`).

## Non-goals

- No mesh - two peers only. The seat *model* generalises to six; the connection logic does not widen here.
- No admission control - "denied, retry" as a real handshake, and the seventh-joiner cap, are join-flow rung concerns. This rung approximates denial with the ordering-key exit; the full semantics are recorded in `TODO.md`.
- No changes to the transport: still raw PCM, unencrypted (the recorded pillar-4 exception stands until the encryption rung), fixed prebuffer, no PLC.
- No spatialisation of file playback beyond what exists; no changes to the offline pre-rendered modes path.
- No latency display for the convolution stage - the network latency figure is already a deferred item (`TODO.md`).
- No adaptive loudness matching across modes (backlog).
- No seat re-selection mid-session - seats are sticky for the process lifetime (vision pillar 1); changing seat means restarting the instance.

## Key discoveries

- The playout path is a mono `f32` SPSC ring: the network thread resamples to the output rate and pushes (`src/net/thread.rs:388-404`); `LiveSource` pops per output frame inside the callback with prebuffer/underrun logic, duplicating mono to all device channels (`src/audio/playback.rs:864-905`).
- The 3-way toggle already has all its machinery: `RenderMode` on an atomic (`src/audio/playback.rs:123`, `request_mode` at `:532`), mode-select plus 10 ms crossfade at a shared playhead in `Buffers::Modes::render_frame` (`src/audio/playback.rs:626-685`), `crossfade_frames(rate)` (`:984`). `Kind::Live` never reads the mode atomic today.
- `[s]` is gated to playback with voices (`src/app.rs:240-258`); the settings panel shows `[s] render:` only when voices are non-empty (`src/ui/settings.rs:59-66`). Network mode has a live `PlaybackHandle` with empty voices, so both are inert in a call today.
- BRIRs are embedded, resampled to the device rate at prepare time, and unit-energy normalised; `Brirs::prepare(target_rate)` yields five seats labelled R30°/L30°/R60°/L60°/0° with 16,384-frame stereo IRs at 48 kHz (`src/audio/brir.rs:5-62`, tests at `:118`).
- The ping datagram is exactly 23 bytes with reserved bytes 18-21 and the mute flag at byte 22 (`src/net/protocol.rs:38-48`); validation rejects any other length (`:105-119`). The version byte exists precisely so the layout can change (`:1`).
- The send loop drains and sends queued audio frames *before* it evaluates the first ping (`src/net/thread.rs:303-332`), so ping-before-audio is not guaranteed today - the seat-resolution design below establishes that ordering as a new invariant.
- Every datagram header carries the sender's session epoch - process start as ms since the Unix epoch (`src/net/thread.rs:264-269`) - and both sides know both ports from their own CLI (`--port`, `--peer`), so `(epoch, port)` is an ordering both ends compute identically once one packet arrives.
- Epoch changes and same-epoch rate changes already bump `ResetControl`, which clears the playout ring and re-arms prebuffering in the callback (`src/net/thread.rs:345-360`, `src/audio/playback.rs:871-877`); ingress state (resampler) is rebuilt on reset - a convolution stage resets the same way.
- `sofar` 0.3.0 (verified live via `cargo add --dry-run`) is a pure-Rust rewrite: `Filter` is a plain struct (left/right IRs plus delays) buildable by hand from WAV data - no SOFA file needed - and `render::Renderer` does uniformly-partitioned convolution with all allocation in `build()`; `process_block` requires block length a multiple of `partition_len` (`docs/research/rust-spatial-audio-crates.md` §4, verified against `render.rs`/`filter.rs` upstream in `docs/research/brir-room-acoustics.md` §2).
- Real-time cost is trivial: the research arithmetic bounds 6 sources × 500 ms IRs at ~1.4 GFLOP/s; this rung is 1 source × 2 renders × 341 ms IRs on the network thread, far below that (`docs/research/brir-room-acoustics.md` §2).
- The headless sink records what a 48 kHz stereo output device would have received through the same `Renderer` (`src/main.rs:48-82`); the dual-binary E2E asserts per-sink tone energy via Goertzel analysis (`tests/headless_e2e.rs`), so seat-dependent left/right asymmetry is directly assertable.
- Hardware-free seams cover every layer this spec touches: `live_core` (`src/audio/playback.rs:438`), ingress step tests (`src/net/thread.rs` tests), `test_handle` for app-loop tests (`src/net/thread.rs:471`), and 18+ insta snapshots that will churn on participants/settings changes.

## Proposed approach

**Geometry.** Seat numbers are join-order ordinals bound to fixed hexagon vertices. With vertices numbered anticlockwise and every seat facing the centre, the relative azimuth of vertex `b` heard from vertex `a` depends only on `d = (b − a) mod 6`: `1→R60°, 2→R30°, 3→0°, 4→L30°, 5→L60°`. The ordinal→vertex table `[0, 3, 5, 2, 4, 1]` realises the agreed map (from seat 0: seat 1 ahead, 2 at L60°, 3 at R30°, 4 at L30°, 5 at R60°). Reciprocity (A hears B left ⇒ B hears A right) is a property of the vertex maths, pinned by a test over all pairs. A small geometry module owns the tables and the azimuth→BRIR mapping; every distinct pair lands on one of the five measured IRs.

**Protocol v2.** The ping grows a seat byte (24 bytes total): 0-5 a claimed seat, 255 unclaimed; anything else is malformed. `VERSION` bumps to 2 so a mixed old/new pairing fails visibly (malformed counter, never connects) instead of silently misreading. Audio datagrams are unchanged except the version byte.

**Seat resolution.** An explicit `--seat N` is claimed from the first ping. Otherwise the seat resolves on the first accepted current-epoch *ping* - never from audio, so a peer's explicit claim can never be defeated by packet ordering: every ping carries the sender's current claim (or 255 while unresolved), so the resolving packet always brings the peer's claim along with its epoch. Both sides order themselves by `(session epoch, port)` - the lower key takes seat 0, the higher seat 1 (in the common launch sequence the earlier-started process is the lower key, so "originator gets 0"; the rule itself is purely the key). If the resolving ping carries a claim equal to the derived candidate, the default takes the other of {0, 1}. The send loop is reordered so the startup ping goes out before any audio datagram - a new invariant with a wire-level regression test (today audio drains first, `src/net/thread.rs:303-332`). Once resolved, a seat is sticky for the process lifetime - a later peer epoch change never moves it. The peer's seat is *bound to its epoch value*, not to reset events: the first non-255 claim binds for that epoch; a later differing claim carrying the same epoch is ignored. This matters because the session layer adopts equal-epoch packets after a gone/recovery and fires a playout reset (`src/net/session.rs:83-105`, equal-epoch adoption tested) - such a reset clears audio state (accumulator, convolvers, prebuffer) but *retains* the binding, and the spatial filter rebuilds from it under the prebuffer silence. Only an adopted epoch *different* from the bound one clears the binding to unknown until that epoch's first claiming ping. A resolved or explicit claim is announced with an immediate ping (the same prompt-send mechanism mute changes use), so in the two-default case each side learns the other's claim about one round trip after first contact - on loopback and LAN, before the prebuffer first drains.

**Collision.** If both ends claim the same seat, the ordering-key loser (higher key) exits: the app leaves the TUI (or the headless loop) and reports a seat-conflict error on stderr naming the conflicting seat and the fix (choose a different `--seat`, or omit it), exit code 1. The loser's verdict is a *polled terminal state* in `PublishedState` - the best-effort event ring (`src/net/thread.rs:427-443`) is not trusted with a terminal edge; both the TUI app loop and the headless lifecycle check the state every tick, and events serve only non-terminal UI updates. The winner stays up and marks the peer row `(seat conflict)`; the marker clears when a *different* adopted peer epoch binds a non-conflicting claim or the peer goes gone (an ignored same-epoch claim can neither create nor clear a conflict). Exactly equal keys (same epoch ms and port - vanishingly rare) mean both exit.

**Ingress convolution.** The network thread gains a convolution stage after the resampler, built from `Brirs::prepare(output_rate)` (prepared once in `main`, passed into `net::thread::start`). Two `sofar` renderers run continuously: the 0° IR (centred lane) and the seat IR for the pair's relative azimuth (spatial lane). The partition length is pinned at 64 frames (a named tuning constant - the research doc's costed configuration). The alignment contract: one ingress-owned accumulator gathers resampled samples and emits only complete partition-multiple blocks; the carried remainder is at most 63 samples (≤ 1.32 ms at 48 kHz), waiting for the next packet. Every emitted block produces exactly the same frame count in all three lanes, with the dry lane drawn from the same accumulator - lanes can never skew. The convolver itself accepts only partition-multiple input; its contract is causal-prefix equality: fed any partition-multiple chunking of input X, its output equals the first `len(X)` samples of the offline zero-state convolution of X (the oracle test's definition; no flush/tail semantics exist because the stream is continuous and resets discard state). Until both seats are known the spatial lane carries a copy of the dry signal; when the seat filter first engages, the spatial lane crossfades from the dry copy over `CROSSFADE_S` - and that is the only mid-stream filter transition: a peer's binding claim cannot change within an epoch (see Seat resolution), and any reset silences and rebuilds under re-prebuffering. Resets clear the accumulator and convolver state exactly as they clear the resampler today; the seat binding survives equal-epoch resets and only a different adopted epoch discards it.

**Playout ring.** The ring element becomes a per-frame quintet `[dry, centredL, centredR, spatialL, spatialR]`; prebuffer and capacity keep their ms constants, now counted in frames. `LiveSource` picks a lane by the requested `RenderMode` with the same crossfade semantics as `Buffers::Modes` (fade state local to `LiveSource`, `crossfade_frames(output_rate)`); the dry lane renders as the mono pair `(d, d)`. Buffering, underrun, and reset behaviour are untouched. The callback stays pop-only - no FFT work crosses into it.

**CLI and UI.** `--seat N` (0-5) is valid only alongside `--port`/`--peer` (usage errors exit 2, matching existing conventions). `[s]`'s gate extends to network mode and requests the mode on the live handle; the settings panel shows `[s] render: <mode>` in a call. The participants panel renders your seat as `#N` on your row and the peer's as `#N <direction>` on theirs, with existing mute/gone markers unchanged and `(seat conflict)` added while a conflict persists.

**Loudness.** No *adaptive* gain stage - but one fixed, deterministic calibration: the dry pair `(d, d)` carries twice the stereo energy (`2d²`) of the same signal through a unit-energy stereo IR, so the dry lane is scaled by `1/√2` (a named tuning constant). With that, the unit-energy IR normalisation keeps all three lanes' broadband loudness matched without watching the signal (the exact offline RMS match cannot apply to an unbounded stream). A tolerance test pins broadband energy across the three lanes for a noise fixture.

**Verification end to end.** The dual-binary E2E gains a seat run: explicit seats with a lateral relative azimuth (e.g. 0 and 2 → each hears the other at ±60°) must produce opposite near-ear energy dominance in the two sinks - the whole chain (flag → ping → geometry → convolution → sink) plus reciprocity, asserted from outside. The existing default-seat run continues to pass with spatial-at-0° output; tone thresholds are re-derived against the 0° IR's (fixed, vendored) response.

## Key decisions & tradeoffs

- **Convolve at ingress, not in the callback** - keeps FFT work off the audio thread; costs a 5-float ring element and always-on dual convolution (trivial by the research arithmetic). Rejected: callback convolution (block-size buffering and no-alloc risk in the most dangerous context for no payoff).
- **`sofar` over hand-rolling** - tested partitioned convolution, pure Rust, `Filter` buildable from our WAVs; young crate risk is contained by an oracle test against the offline convolver. Rejected: hand-rolled rustfft partitioning (real duplicated work), `hrtf` crate (wrong data shape).
- **Ring carries all three lanes** - the toggle stays instant at pop time and reuses the proven crossfade shape. Rejected: baking the mode at ingress (toggle latency ≈ queue depth, crossfade across a ring boundary).
- **Seat = absolute hexagon position, exchanged in pings** - geometry consistency by construction; the miniature of the join-flow claim. Rejected: a local "where do I hear the peer" knob (dies at mesh, no consistency guarantee).
- **`(epoch, port)` ordering key** - symmetric, already on the wire, gives "originator takes seat 0" for free. Rejected: address comparison (the local IP is unknowable behind an unspecified bind).
- **Version bump to 2** - a seat byte reinterpreted as padding by a v1 peer would claim seat 0 silently; failing visibly is cheaper than a compatibility shim nothing needs yet.
- **Collision exit approximates denial** - real deny-and-retry needs an admission handshake (join-flow rung). Rejected for now: a claim/ack protocol (scope creep), warn-only (user chose denial semantics).
- **Fixed calibration, no adaptive loudness matching** - unit-energy IRs plus a `1/√2` dry-lane scale match broadband lane energy deterministically; signal-following gain is backlogged (pumping risk), and exact per-signal RMS matching is impossible on a stream.

## Risks / unknowns

- **`sofar` is a young rewrite** (0.3.0, ~4 months old, thin docs). Mitigated by the oracle test (streaming output vs the offline `spatial.rs` convolution within tolerance) and by its use being confined to one module behind our own type.
- **Filter-engage transient**: the spatial lane switching from dry copy to convolver output mid-stream could click; mitigated by the `CROSSFADE_S` engage fade. The prompt claim ping typically resolves both seats within a round trip of first contact - before the prebuffer first drains on loopback/LAN - but the worst case (lost ping) legitimately begins dry and fades in on the next ping cadence.
- **Single-tone colouration**: the 0° IR can dip several dB at a given frequency even at unit broadband energy; the E2E tone thresholds must be derived against the vendored IR's actual response, not guessed. The IRs are fixed assets, so this is deterministic.
- **Network-thread stalls**: convolution adds work between socket reads; the research arithmetic says the load is far below real-time cost on a modern laptop, but it is arithmetic, not a benchmark (`docs/research/brir-room-acoustics.md` § gaps). The existing overflow/underrun counters are the guard: overall validation requires a sustained call to show no growing playout overflows or underruns.
- **Crossfading between lanes with different group character** (dry vs convolved carries the IR's onset delay, ~ToF of the 2 m measurement) briefly overlays the two - the same property the offline modes crossfade already has and ships with.

## Dependencies

- `sofar` 0.3.0 (new dependency, `cargo add`; API claims verified against the resolved registry source at implementation time per `AGENTS.md`).
- Vendored BBC/Salford BRIRs (`assets/brir/`, already embedded).
- Research: `docs/research/rust-spatial-audio-crates.md`, `docs/research/brir-room-acoustics.md`.
- Prior specs: `docs/2026-07-13_spatial-perceptual-test/spec.md`, `docs/2026-07-15_loopback-peer-audio/spec.md`.

## Plan

### Acceptance criteria

- Two instances launched with `--seat 0` and `--seat 2` (or any lateral pair) each hear the other's live voice from the correct, opposite-handed direction over headphones; `[s]` cycles spatial/centred/dry mid-call without clicks; default launch (no `--seat`) yields seats 0 and 1 and a 0° render.
- A seat conflict exits the ordering-key loser with a stderr message naming the seat and the fix, exit code 1; the winner stays up and marks the peer row.
- The participants panel shows `#N` on the you-row and `#N <direction>` on the peer row.
- Mixed v1/v2 binaries never connect: the peer row never announces in the TUI, and the malformed counter rises (asserted via the headless stats event - no new TUI surface for counters this rung).
- Existing loopback behaviours are unregressed: prebuffer/underrun semantics, mute, epoch reset, headless lifecycle, and the dual-binary E2E all pass.
- The new E2E seat run asserts opposite near-ear dominance in the two sinks.

### Overall validation

- `cargo test` (unit + snapshot + integration) and `cargo test --test headless_e2e` green.
- Manual: two TUI instances on loopback with `--seat 0`/`--seat 2`, wired headphones - voice arrives from the left in one instance and the right in the other; `[s]` audibly flips the render; a deliberate `--seat` collision exits one side with the documented message.
- Soak (headless, 48 kHz): two headless instances on loopback exchanging a ≥3-minute fixture (extend `scripts/generate_conversation.py` output or a generated noise WAV) with `--events`; after a 30 s warm-up, deltas between consecutive `stats` records show zero growth in `underruns` and `playout_overflows` - the convolution stage keeps up. (TUI counters have no surface this rung; the live-device path is validated by ear in the manual check above.)

### Planning context

- Conventions: hand-rolled CLI with exit 2 usage errors (`src/cli.rs`); runtime failures exit 1 via `err.message()` in `main`; tunables live in `src/tuning.rs`; audio-callback code forbids locks/allocation/logging; insta snapshots under `src/ui/snapshots/`; commits are atomic with red-green TDD where applicable.
- `net::thread::start` signature already threads playout seams through `main` for both TUI and headless paths (`src/main.rs:62-74`, `:135-152`) - new parameters (prepared BRIRs, seat config) follow the same route.
- `PlayoutProducer`/`PlayoutConsumer` are `ringbuf::HeapProd<f32>`/`HeapCons<f32>` aliases (`src/audio/playback.rs:22-23`); `live_core(...)` capacities are in samples today (`src/audio/playback.rs:438`).
- `PublishedState` + `PeerEvent` + `drain_events` is the established thread→app notification shape (`src/net/thread.rs:48-63`, `:127-133`).
- `App::on_key` `'s'` gate: `src/app.rs:240`; settings render line: `src/ui/settings.rs:59-66`; peer row: `src/ui/participants.rs:63-70`.
- The E2E launches real binaries via `CARGO_BIN_EXE_resonance` and analyses sinks with Goertzel filters (`tests/headless_e2e.rs`); a mock-socket rig drives protocol edges without a second binary.

### Tasks

#### Task 1: Streaming BRIR convolver with an offline oracle

**Changes** - Add `sofar` via `cargo add` (verify the 0.3 API against the resolved registry source first). New module `src/audio/convolve.rs`: a streaming convolver built from one of our stereo IRs (deinterleaved, zero extra delay), mono in, stereo out, partition length 64 (named tuning constant), accepting only partition-multiple block input (the causal-prefix contract from the approach - block accumulation is the caller's job), plus a reset that clears all state.
**Tests** (`src/audio/convolve.rs`, unit) - red first: for partition-multiple input fed in varying partition-multiple chunkings, output equals the causal prefix of a *test-local direct (naïve O(N·K), f64) convolution* within tolerance - an independent oracle, not shared production code; non-multiple input is rejected by contract; reset forgets history (no tail from prior input); unit-energy in ≈ unit-energy out for broadband noise.
**Files** - Modify: `Cargo.toml`, `Cargo.lock`, `src/audio/mod.rs`, `src/tuning.rs`; Create: `src/audio/convolve.rs`.
**Verification** - `cargo test convolve` - all green.

#### Task 2: Seat geometry module

**Changes** - New `src/seat.rs`: ordinal→vertex table `[0,3,5,2,4,1]`, `relative_azimuth(listener_seat, source_seat)` via vertex difference, and mapping from azimuth to the five BRIR indices/labels (R30°/L30°/R60°/L60°/0° as in `src/audio/brir.rs:5-11`). `Brirs` gains a lookup by that index alongside the existing fill-order `assign`, and the `brir` module's needed types become `pub(crate)`-reachable from `main`/`net` (today it is a private `audio` child, `src/audio/mod.rs:3`).
**Tests** (`src/seat.rs`, unit) - red first: the agreed map from seat 0 (1→0°, 2→L60°, 3→R30°, 4→L30°, 5→R60°); reciprocity over all 30 ordered pairs (left ⇔ right mirror, 0° ⇔ 0°); every pair maps to one of the five IRs.
**Files** - Create: `src/seat.rs`; Modify: `src/main.rs` (module decl), `src/audio/mod.rs` (visibility), `src/audio/brir.rs`.
**Verification** - `cargo test seat` - green.

#### Task 3: Protocol v2 - seat byte in pings

**Changes** - `VERSION` 1→2. `encode_ping`/`decode_ping` carry a seat byte at offset 23 (`PING_LEN` 24): 0-5 or 255 (unclaimed); other values malformed. `Packet::Ping` gains the optional claim. The E2E's hand-crafted scripted-peer pings (`tests/headless_e2e.rs:498-506`) move to v2 with seat 255 so the dual-binary and mock-socket tests keep connecting.
**Tests** (`src/net/protocol.rs` unit; `tests/headless_e2e.rs` integration) - red first: round trip with and without a claim; layout offsets; length ±1 rejected; seat 6..254 rejected; v1 datagrams of both types rejected as malformed; an integration case pinning that v1 pings/audio increment `malformed` and never connect.
**Files** - Modify: `src/net/protocol.rs`, `src/net/thread.rs` (call-site compile fixes only, announcing 255), `src/net/session.rs` and `src/app.rs` (test-helper `encode_ping`/`Packet::Ping` literals gain the unclaimed field), `tests/headless_e2e.rs`.
**Verification** - `cargo test protocol` and `cargo test --test headless_e2e` - green.

#### Task 4: Playout ring carries three lanes; the callback picks one

**Changes** - Ring element becomes `[f32; 5]` (`dry, cL, cR, sL, sR`); `PlayoutProducer`/`PlayoutConsumer` aliases, `live_core`/`prepare_live` capacities and `LiveSource.prebuffer` counted in frames (same ms constants). `render_live` reads the mode atomic, selects the lane (dry as the `1/√2`-scaled pair per the loudness rule - the scale applied at ingress so the ring holds render-ready lanes), applies `Buffers::Modes`-style crossfade with local fade state, and writes via `write_stereo_frame`. Ingress pushes quintets with all lanes copying the dry value for now (behaviour-preserving apart from the documented dry calibration).
**Tests** (`src/audio/playback.rs`, unit) - red first: lane selection per mode; crossfade sample maths mirrors the modes tests; prebuffer/underrun/reset semantics unchanged counted in frames; reference feed gets the rendered stereo pair. Existing live tests updated to quintet pushes, including the headless sink tests' fixture pushes into `LiveCore.playout` (`src/headless/sink.rs:203-313`).
**Files** - Modify: `src/audio/playback.rs`, `src/net/thread.rs`, `src/headless/sink.rs` (test fixtures push render-ready quintets), `src/main.rs`.
**Verification** - `cargo test playback` and `cargo test --test headless_e2e` - green (lanes identical to each other; absolute level drops by the documented `1/√2` dry calibration, and the ratio-based E2E assertions stay green).

#### Task 5: Ingress convolution stage (centred lane live)

**Changes** - `net::thread::start` takes prepared BRIRs; `main` calls `Brirs::prepare(output_rate)` for both TUI-network and headless paths. Ingress owns two streaming-convolver slots: centre always convolving post-resample; spatial lane a dry copy until a seat filter exists (next tasks). The ingress accumulator emits complete partition-multiple blocks and keeps all lanes aligned; epoch/rate resets clear convolvers and accumulator alongside the resampler.
**Tests** (`src/net/thread.rs`, unit) - red first: pushed frames carry the calibrated dry lane, centred ≠ dry and matching the oracle for a tone burst, spatial == dry copy; every ingress step emits identical frame counts across lanes (alignment across ragged packet sizes); broadband lane energies match within tolerance (the loudness rule); reset clears convolver history and the accumulator (no tail leaks across epochs).
**Files** - Modify: `src/net/thread.rs`, `src/main.rs`, `src/app.rs` (the `attach_real_handle` test helper supplies prepared BRIRs, `src/app.rs:2537-2548`), `src/audio/brir.rs` (if a borrow-friendly handle is needed).
**Verification** - `cargo test thread` - green; headless E2E still green.

#### Task 6: `--seat` CLI flag, seat resolution, and announcement

**Changes** - `--seat N` (0-5) parsed only with `--port`/`--peer` (usage error otherwise, exit 2); carried on `Launch::Network` and `Launch::Headless` into `net::thread::start`. The network thread resolves its own seat: explicit claim announced from the first ping; default resolves only on the first accepted current-epoch ping via the `(epoch, port)` key (lower → seat 0, higher → seat 1), taking the other of {0,1} when the resolving ping carries an equal claim; sticky once resolved. The send loop is reordered so the startup ping precedes any audio datagram. Peer seat tracked from ping claims bound to the peer's epoch value (first non-255 claim binds; later differing claims carrying the same epoch are ignored; the binding survives equal-epoch gone/recovery resets and clears only when a different epoch is adopted). Own resolved/explicit claims trigger an immediate ping via the existing prompt-send path. Both seats published via `PublishedState` atomics (255 = unknown) with `PeerEvent` edges for non-terminal changes.
**Tests** (`src/cli.rs` unit; `src/net/thread.rs` unit + socket) - red first: CLI range/context/duplicate validation with named messages; a complete audio frame queued before the loop starts still yields ping-first on the wire; explicit claim in the startup ping; default derivation for both key orderings; audio-before-ping never resolves a default (regression for the packet-ordering race); avoidance when the resolving ping claims the candidate; stickiness across a peer epoch change; binding: a differing same-epoch claim is ignored, the binding survives a gone → equal-epoch recovery, a different adopted epoch rebinds; a resolved claim goes out as an immediate ping (two-default handshake resolves both sides within one exchange); peer seat unknown → known → cleared only on a different adopted epoch.
**Files** - Modify: `src/cli.rs`, `src/main.rs`, `src/net/thread.rs`, `src/net/session.rs` (if claim state sits with epoch state), `src/app.rs` (the `attach_real_handle` test helper supplies the test seat configuration).
**Verification** - `cargo test cli` and `cargo test thread` - green.

#### Task 7: Seat-driven spatial lane

**Changes** - When both seats are known, ingress builds the seat convolver from `relative_azimuth` and engages it once, with a `CROSSFADE_S` fade from the dry copy - the only mid-stream filter transition (binding claims cannot change within an epoch). Resets tear down audio state; an equal-epoch reset rebuilds the filter from the retained binding under prebuffer silence, and only a different adopted epoch waits for that epoch's binding claim.
**Tests** (`src/net/thread.rs`, unit) - red first: spatial lane matches the oracle for the seat IR once engaged; the engage fade asserted deterministically with synthetic lane values - linear blend weights progress over exactly `crossfade_frames(output_rate)` frames, each pushed frame equals the expected weighted mix, the final frame is pure spatial lane; a differing same-epoch claim leaves the engaged filter untouched; gone → equal-epoch recovery rebuilds the same seat's filter; a different adopted epoch → dry copy until its binding claim, then the new seat's filter.
**Files** - Modify: `src/net/thread.rs`.
**Verification** - `cargo test thread` - green; manual loopback listen with `--seat 0`/`--seat 2`.

#### Task 8: Collision - loser exits, winner surfaces

**Changes** - On a claim equal to the local seat: compare keys; the loser stores a terminal conflict verdict in `PublishedState` (with the conflicting seat, so the exit message needs nothing else); the TUI app loop and the headless lifecycle poll it every tick and turn it into exit 1 with a message naming the seat and the fix. The winner's state marks the peer row `(seat conflict)`, clearing when a new epoch binds a non-conflicting claim or the peer goes gone. Exactly equal keys exit both sides. TUI exit restores the terminal before printing (existing error funnel in `app::run`). Events stay best-effort UI edges only - no terminal semantics ride the event ring.
**Tests** - unit (`src/net/thread.rs`): loser/winner/equal-key verdicts; an ignored same-epoch claim equal to the local seat creates no terminal collision; app-loop test via `test_handle`: polled conflict state → quit outcome with message *with the event ring full* (a dropped event must not lose the exit); headless: lifecycle exits on the polled state; winner marker clears on a different-epoch non-conflicting rebind or gone, never on an ignored same-epoch claim. Integration (`tests/headless_e2e.rs`): mock-socket rig sends a v2 ping claiming the binary's seat with a winning key → process exits 1 with the documented stderr line.
**Files** - Modify: `src/net/thread.rs`, `src/app.rs`, `src/headless/mod.rs`, `tests/headless_e2e.rs`.
**Verification** - `cargo test` and `cargo test --test headless_e2e` - green.

#### Task 9: `[s]` works in a call

**Changes** - `on_key('s')` gate extends to network mode (same settings-view + no-observable-error conditions), requesting the mode on the live handle; the settings panel shows `[s] render: <mode>` whenever the app is in network mode (in addition to the voices case).
**Tests** (`src/app.rs`, `src/ui/settings.rs`, unit + snapshots) - red first: `'s'` cycles and requests on the live handle in network mode; inert under observable error; settings line renders in a call. Snapshot churn reviewed and accepted.
**Files** - Modify: `src/app.rs`, `src/ui/settings.rs`, `src/ui/layout.rs` (view threading), snapshots.
**Verification** - `cargo test` - green; `cargo insta review` clean.

#### Task 10: Participants panel seats

**Changes** - `NetworkView` gains your seat, the peer's seat, the heard direction label, and the conflict flag; the you-row renders `#N` when resolved, the peer row `#N <direction>` plus existing markers and `(seat conflict)`.
**Tests** (`src/ui/participants.rs`, unit + snapshots) - red first: rows with and without resolved seats; conflict marker; mute/gone markers compose.
**Files** - Modify: `src/ui/participants.rs`, `src/ui/layout.rs`, `src/app.rs` (view mapping), snapshots.
**Verification** - `cargo test` - green; `cargo insta review` clean.

#### Task 11: E2E - seat asymmetry and re-derived tone thresholds

**Changes** - Dual-binary E2E gains a lateral-seat run (`--seat 0`/`--seat 2`, relative ±60°): the per-channel Goertzel analysis extends to both sink channels over the established overlap window and window count; the criterion is near-ear band energy ≥ K × far-ear band energy in ≥90% of windows, with K derived from the vendored ±60° IRs' measured near/far response at the fixture frequency with explicit slack (constant recorded with provenance: fixture frequency, IR revision, measured ratio, margin), opposite-handed between the two sinks. The default-seat run's tone floors are re-derived the same way against the vendored 0° IR's response. `docs/testing.md`'s E2E contract updated to match, including the recorded constants.
**Tests** (`tests/headless_e2e.rs`, integration) - the new run red-first against the pre-spatial binary behaviour; existing runs stay green.
**Files** - Modify: `tests/headless_e2e.rs`, `docs/testing.md`.
**Verification** - `cargo test --test headless_e2e` - green.

#### Task 12: Docs - backlog and settled decisions

**Changes** - `TODO.md`: mark the "seat assignment + spatialisation" deferral delivered; add adaptive gain matching; record the join-flow denial semantics (admission deny-and-retry, seventh-joiner cap) as deferred design. `decisions.md`: new entry for the seat model (join-order ordinals on fixed vertices, the agreed numbering, ping announcement, ordering-key default, collision-exit approximation and its planned replacement by real admission control).
**Tests** - none (documentation).
**Files** - Modify: `TODO.md`, `docs/decisions.md`.
**Verification** - docs read coherently against this spec.
