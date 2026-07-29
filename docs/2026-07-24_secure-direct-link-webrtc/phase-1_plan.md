# Plan: Secure direct-link WebRTC voice — Phase 1: Secure headless direct link

## Source

- Spec: `docs/2026-07-24_secure-direct-link-webrtc/spec.md`, Phase 1

## Acceptance criteria

- The new headless grammar mints or joins through a link file, rejects raw-network flag combinations, and leaves the existing raw TUI/headless modes working as explicitly legacy.
- A successful mint atomically writes the canonical owner-only v1 capability, then emits the exact secret-free `link_minted` event. On secure readiness, exact `seat_assigned` events expose minter seat `0` and joiner seat `1` before `peer_connected`. Clean shutdown removes only the file still owned by that minter.
- Matching peers authenticate the complete bounded offer/answer transcript before applying SDP, establish DTLS 1.2/SRTP, and reject wrong secrets, tampering, replay, malformed SDP, stalls, and oversized input without announcing or playing a peer.
- Admission exposes retryable `busy` only during the provisional reservation and terminal `full` only after secure readiness; expired or failed reservations reopen the seat.
- Negotiation contains only the specified mono Opus profile and reliable ordered control channel, with fixed minter seat `0`, joiner seat `1`, and readiness gated on validated initial control state.
- Existing encoded Opus bytes cross WebRTC unchanged. Existing resampling, BRIR spatialisation, five-lane playout, 30 ms prebuffer, and final zero-padded source frame remain behaviourally unchanged.
- The WebRTC layer adds no intentional holdback beyond the packet arrival contract, uses one-packet audio reordering, and does not add FEC, NACK/RTX, PLC, or decoder resets on gaps.
- Loopback and directly reachable IPv4 LAN host candidates work through per-address sockets; no NAT or Internet reachability is claimed.
- Two real headless processes exchange bidirectional spatial audio through a file capability, shut down within one second after the connected session ends, produce the specified exit codes, and leak no capability or signalling secrets.
- Deterministic tests prove authenticated signalling, fingerprint binding, encrypted post-DTLS datagrams, output-drain sequencing, control ordering, gap behaviour, and attempt isolation.

## Overall validation

Automated gate:

```text
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo test --release --test direct_link_e2e -- --test-threads=1
```

Expected: formatting and lint clean; all existing legacy tests remain green; deterministic protocol/WebRTC tests pass; release-mode direct-link process scenarios pass without audio hardware.

Dependency/config audit:

```text
cargo tree -e features -i str0m
```

Expected: `str0m` 0.21 uses the selected AWS-LC provider without its example-only feature; engine tests observe DTLS 1.2, the exact codec profile, and one-packet reordering.

Manual two-host IPv4 LAN smoke, using valid mono WAVs:

```text
# Host A
target/release/resonance --headless --source "$SOURCE_A" --sink /tmp/a-out.wav \
  --events /tmp/a-events.jsonl --mint-link /tmp/resonance-link

# Copy /tmp/resonance-link to Host B, then:
target/release/resonance --headless --source "$SOURCE_B" --sink /tmp/b-out.wav \
  --events /tmp/b-events.jsonl --join-link /tmp/resonance-link
```

Expected: both select LAN host candidates, emit `peer_connected`, exchange non-silent spatial output, exit `0`, and Host A removes its owned link. This is a required release smoke, not a CI claim about arbitrary network topology.

## Planning context

- `src/net/thread.rs:121-310` already establishes the preferred process seam: a small handle over rings/atomics owns a dedicated network thread. Phase 1 mirrors that shape with a separate direct-link handle; the selected design uses a single-thread Tokio runtime inside that worker.
- `src/net/thread.rs:342-471` and `src/net/thread.rs:480-681` contain transport-independent Opus framing and peer-audio rendering mixed into raw UDP policy. Extract those concrete paths into a shared internal module and migrate the raw adapter in the same commit. Do not add a generic transport trait.
- `src/audio/codec.rs:36-97`, `src/audio/resample.rs:19-57`, and `src/audio/playback.rs:188-225` remain the codec, resampling, and playout seams. The secure path must not introduce alternate codecs or renderer paths.
- `src/headless/mod.rs:35-109` is coupled to raw liveness and `NetworkHandle`. Add a separate direct lifecycle rather than conditionals that merge raw timeout semantics with WebRTC close/readiness.
- `src/cli.rs:5-198` uses a hand-written parser and `Launch` enum; direct headless is a new variant while existing raw variants remain unchanged in Phase 1.
- `src/headless/events.rs:4-58` emits byte-stable flat JSON lines, with exact tests in the same file. `link_minted` and `seat_assigned` follow that existing interface.
- `tests/headless_e2e.rs:1-7` independently re-derives the binary wire contract because the package has no library target. Keep it as the plaintext regression suite; add `tests/direct_link_e2e.rs` for the secure process slice and reuse its process-reaping, fixture, and audio-analysis conventions.
- `Cargo.toml:20` currently enables Tokio runtime, macros, and time only. The authenticated TCP adapter adds networking, I/O, and synchronisation features when it first uses them.
- Bootstrap admission policy receives explicit `Instant` values, while its private TCP limit settings use production durations and short test durations. This keeps ten-second reservation and three-second I/O policy tests deterministic without a public clock trait or production-length sleeps; real loopback tests still exercise actual timeout cancellation.
- Direct runtime construction takes a concrete local-address list. Production interface discovery supplies that list; tests supply loopback plus unbindable addresses to prove omission and all-bind-failed behaviour without a socket trait.
- `str0m-0.21.0/src/change/sdp.rs:35-204` confirms `accept_offer` and `accept_answer` mutate session state. Authenticated bytes must pass Resonance validation before either call.
- `str0m-0.21.0/src/sdp/data.rs:24-76,246-355` exposes parsed m-lines, directions, and payload parameters sufficiently for pre-apply profile validation; a scratch compile probe confirmed those public fields are usable through `SdpOffer` and `SdpAnswer`.
- `str0m-0.21.0/src/config.rs:201-216,397-425,588-596` supports custom codecs, one-packet audio reordering, and explicit DTLS 1.2.
- `str0m-0.21.0/src/lib.rs:930-1080,1523-1833` makes the full `poll_output()` drain the engine's load-bearing sequencing rule. The deterministic engine seam exposes datagram input/output and controlled time without exposing `Rtc` to callers.
- `str0m-0.21.0/src/lib.rs:942-1002` reports DTLS-connected, channel, and media events separately. Secure readiness is Resonance policy layered over those events, not `Rtc::is_connected()` alone.
- `str0m-0.21.0/src/media/writer.rs:137-184` accepts complete encoded frames and drops writes before ICE connection; Resonance additionally drops all pre-readiness source audio.
- `str0m-0.21.0/src/media/event.rs:217-283` returns depayloaded bytes plus contiguous/gap metadata, matching the existing decoder seam.
- `str0m-0.21.0/src/io/mod.rs:35-64` and `str0m-0.21.0/src/lib.rs:1070-1083` preserve received destination and selected transmit-source addresses. One bound UDP socket per advertised address supplies unambiguous routing.
- `str0m-0.21.0/src/lib.rs:1954-1961` requires polling after `Rtc::close()` to emit DTLS `close_notify`, which the one-second headless shutdown path must drain.
- Direct roles map to seats `0` and `1`; `src/seat.rs:21-35` maps that pair to the 0° BRIR in both directions. Exact `seat_assigned` events make the role mapping process-observable; the sink tests then measure each peer tone against the established 0° response.

## Tasks

Phase 1 is one vertical PR. As the project instructions permit, its atomic commits need not each be end to end; they are coherent red-green steps, not separately shippable phases. Every module below is consumed by this phase, and no speculative transport abstraction is added. Each task ends in one `git commit --signoff`.

### Task 1: Pin the Resonance SDP and crypto profile

**Changes** — Add `str0m` exactly with `cargo add str0m@0.21.0 --no-default-features --features aws-lc-rs`. Build the private `Rtc` configuration and SDP construction/validation policy for the required Opus payload, application m-line, host candidates, one-packet audio reordering, fingerprint verification, and explicit DTLS 1.2. Keep parsing separate from remote SDP application.

**Tests** (`src/net/direct/sdp.rs`, unit) — Red first on a generated offer containing exactly the approved Opus/audio/application shape. Then reject extra codecs, media, directions, feedback, malformed or excessive candidates, missing fingerprint/RTCP mux, and substituted fields before any application callback runs.

**Files** — Create: `src/net/direct/mod.rs`, `src/net/direct/sdp.rs`. Modify: `src/net/mod.rs`, `Cargo.toml`, `Cargo.lock`.

**Verification** — `cargo test net::direct::sdp && cargo tree -e features -i str0m` — profile tests pass and only the AWS-LC provider, not `str0m`'s example feature, is resolved.

### Task 2: Drive one encrypted encoded frame through str0m

**Changes** — Add a private attempt engine around one `Rtc`. It accepts controlled time and datagrams, returns drained transmits/events, applies only validated SDP, and centralises the mutation → full `poll_output()` drain invariant.

**Tests** (`src/net/direct/engine.rs`, in-process two-engine pump) — Red first on two loopback candidates completing offer/answer and delivering one reference-libopus packet byte-for-byte. Then observe DTLS 1.2, fail a substituted fingerprint, find no plaintext packet in post-DTLS datagrams, prove 480-sample RTP increments, advance timers deterministically, and exercise every mutation path without a consecutive-mutation error.

**Files** — Create: `src/net/direct/engine.rs`. Modify: `src/net/direct/mod.rs`, `src/net/direct/sdp.rs`.

**Verification** — `cargo test net::direct::engine` — the in-process tracer exchanges an encrypted encoded frame and drains every mutation.

### Task 3: Gate readiness on control state

**Changes** — Add the exact RSC1 codec and the reliable ordered `resonance-control` channel. Widen the engine with fixed role seats, initial mute exchange, the secure-readiness gate, later mute updates, channel isolation, and clean channel/DTLS close.

**Tests** (`src/net/direct/control.rs`, unit; `src/net/direct/engine.rs`, controlled pump) — Red first on no readiness after DTLS alone. Then cover canonical vectors, exact label/protocol/reliability, wrong seats, malformed/oversized messages, ordered bidirectional mute, no pre-readiness media, discarded-channel isolation, and close-notify drain.

**Files** — Create: `src/net/direct/control.rs`. Modify: `src/net/direct/mod.rs`, `src/net/direct/sdp.rs`, `src/net/direct/engine.rs`.

**Verification** — `cargo test net::direct::control && cargo test net::direct::engine` — only validated initial control state makes the pair securely ready.

### Task 4: Share outbound Opus framing

**Changes** — Extract capture-rate resampling, 480-sample accumulation, reference-libopus encoding, mute reset, attempt reset, and EOF flush/padding from the raw worker into a concrete internal sender. Migrate both raw UDP and the direct engine in the same commit; add no transport trait.

**Tests** (`src/net/peer_audio.rs`, unit; existing raw tests; `src/net/direct/engine.rs`, controlled pump) — Red first on arbitrary chunks producing exact 10 ms packets and a final zero-padded packet. Then cover resampler flush, mute/attempt clearing, unchanged encoded bytes through WebRTC, and unchanged raw datagrams.

**Files** — Create: `src/net/peer_audio.rs`. Modify: `src/net/mod.rs`, `src/net/thread.rs`, `src/net/direct/engine.rs`.

**Verification** — `cargo test net::peer_audio && cargo test net::direct::engine && cargo test net::thread` — both transports use the same outbound codec path and raw behaviour remains green.

### Task 5: Share inbound spatial rendering

**Changes** — Move accepted Opus decode, output resampling, BRIR convolution, five-lane playout, reset, and overflow accounting behind the same concrete peer-audio module. Migrate raw ingress and direct `MediaData` in the same commit. Preserve raw session/seat policy in its adapter; apply direct fixed seats and gap policy in the direct adapter.

**Tests** (`src/net/peer_audio.rs`, unit; `src/net/direct/engine.rs`, controlled pump; existing raw process tests) — Red first on a direct Opus packet reaching the expected 0° spatial lanes. Then prove zero post-arrival holdback, one dropped packet, late discard, a gap count without PLC/FEC/reset, attempt isolation, unchanged raw resets/seats, and unchanged raw spatial output.

**Files** — Modify: `src/net/peer_audio.rs`, `src/net/thread.rs`, `src/net/direct/engine.rs`.

**Verification** — `cargo test net::peer_audio && cargo test net::direct::engine && cargo test --test headless_e2e -- --test-threads=1` — direct media renders through the real path and legacy raw E2E remains green.

### Task 6: Mint canonical process-scoped capabilities

**Changes** — Implement the exact v1 URI, endpoint policy, stable serialisation, secret generation/redaction, HKDF derivation, atomic mode-`0600` replacement, symlink refusal, and exact-owner cleanup. Add only dependencies used by this outcome through `cargo add`.

**Tests** (`src/net/direct/capability.rs`, unit/filesystem) — Red first on the canonical URI and HKDF vectors. Then cover bounds, padding, ordering, addresses, trailing bytes, redaction, replacement, permissions, symlinks, and changed-file cleanup.

**Files** — Create: `src/net/direct/capability.rs`. Modify: `src/net/direct/mod.rs`, `Cargo.toml`, `Cargo.lock`.

**Verification** — `cargo test net::direct::capability` — all value and real-filesystem contracts pass.

### Task 7: Authenticate offer and answer over bounded TCP

**Changes** — Add the RSB1 codec, direction-separated HMAC verification, nonce/challenge conversation, typed status/rejection, and vacant/reserved/occupied admission policy. Add Tokio networking/I/O/synchronisation features and an async TCP adapter that releases SDP only after authentication. Admission receives explicit times; private TCP limit settings retain production constants while tests use short deadlines.

**Tests** (`src/net/direct/bootstrap.rs`, unit plus real loopback TCP) — Red first on the hello vector and an authentication-before-SDP-consumer spy. Then cover wrong direction/context/secret, tampering, replay, truncation, oversize, eight-connection cap, reservation expiry, retryable `busy`, terminal `full`, short stalled reads/writes, and one successful authenticated offer/answer exchange.

**Files** — Create: `src/net/direct/bootstrap.rs`. Modify: `src/net/direct/mod.rs`, `Cargo.toml`, `Cargo.lock`.

**Verification** — `cargo test net::direct::bootstrap` — vectors, admission policy, actual timeout cancellation, and authenticated loopback exchange pass without production-length sleeps.

### Task 8: Own the engine and UDP timers on an isolated worker

**Changes** — Add the worker core on a dedicated OS thread with its own single-thread Tokio runtime. For one caller-supplied loopback address, own the engine, UDP socket, application commands, timer wakeups, source-address routing, state publication, and joined shutdown. A private test driver exchanges validated SDP between two worker cores; TCP/capability coordination remains outside this commit.

**Tests** (`src/net/direct/runtime.rs`, real-UDP integration) — Red first on two worker cores completing negotiation through the private driver and exchanging reference-Opus audio over real UDP. Then cover timer wakeups, selected source/destination addresses, command ordering, worker error propagation, stale-audio teardown, and bounded joined shutdown.

**Files** — Create: `src/net/direct/runtime.rs`. Modify: `src/net/direct/mod.rs`.

**Verification** — `cargo test net::direct::runtime` — `Rtc` and UDP are isolated from the application thread and work on real loopback sockets.

### Task 9: Establish a capability-bound loopback attempt

**Changes** — Integrate the authenticated TCP adapter and capability with the worker core. A minter binds one loopback TCP listener and UDP candidate, retains one reservation/attempt, and answers authenticated SDP; a joiner reads one capability and offers through it. Expose the narrow direct-link handle needed by headless mode, without CLI or interface discovery yet.

**Tests** (`src/net/direct/runtime.rs`, real TCP/UDP integration) — Red first on matching minter/joiner handles reaching secure readiness and exchanging reference-Opus audio. Then cover wrong secrets before engine creation, authenticated answer-before-application, reservation-to-occupancy, clean attempt teardown, state/counter publication, and handle shutdown.

**Files** — Modify: `src/net/direct/runtime.rs`, `src/net/direct/mod.rs`.

**Verification** — `cargo test net::direct::runtime` — the full capability-authenticated loopback path works through real TCP and UDP without the CLI or audio hardware.

### Task 10: Expose the loopback headless tracer

**Changes** — Add the exact direct-link CLI variant, `link_minted` and `seat_assigned`, main composition, and a direct-only lifecycle. Mint ordering is bind listeners/candidate → build capability → atomic file replacement → `link_minted` → accept join; write failure shuts down the worker, emits no mint event, and leaves no owned file/listener. Start source pacing only after secure readiness; emit local `seat_assigned` immediately before `peer_connected`; preserve final-frame padding; drain playout and DTLS close; map pre-connection failures to exit `1`; remove only the owned mint file. Keep raw launch paths unchanged.

**Tests** (`src/cli.rs`, `src/headless/events.rs`, `src/headless/direct.rs`, unit; `tests/cli.rs`, binary integration; `tests/direct_link_e2e.rs`, process) — Red first on grammar conflicts, exact event bytes/order, lifecycle transitions, and unwritable-mint rollback. The process test then mints and joins by file, observes seats `0`/`1` before connection, verifies both peer tones against the established 0° response, checks the zero-padded tail, exits within one second, and cleans up.

**Files** — Create: `src/headless/direct.rs`, `tests/direct_link_e2e.rs`. Modify: `src/cli.rs`, `src/main.rs`, `src/headless/mod.rs`, `src/headless/events.rs`, `tests/cli.rs`.

**Verification** — `cargo test --bin resonance && cargo test --test cli && cargo test --release --test direct_link_e2e -- --test-threads=1` — binary unit tests, the public secure tracer, mint rollback, and legacy CLI tests are green.

### Task 11: Widen the tracer to host candidates and failures

**Changes** — Add IPv4 interface discovery through `cargo add`, pass its concrete address list into the runtime, and bind one TCP/UDP socket pair per usable address. Omit individual bind failures and fail when none remain. Complete process-visible wrong, tampered, stale, busy, and full handling; guarantee no pre-readiness announcement/playout or secret-bearing diagnostics. Document secure and legacy headless seams plus the LAN smoke.

**Tests** (`src/net/direct/runtime.rs`, real-socket integration; `tests/direct_link_e2e.rs`, process) — Red first with explicit loopback plus unbindable address lists for omission/all-failed behaviour. Then cover multi-socket source routing, candidate bounds, wrong/tampered/stale links, provisional `busy`, connected `full`, reservation reopening, no secret leakage, unchanged output duration/spectral thresholds, and owned-file cleanup. Tests pass concrete lists; no network or socket trait is introduced.

**Files** — Modify: `src/net/direct/runtime.rs`, `src/headless/direct.rs`, `src/main.rs`, `tests/direct_link_e2e.rs`, `docs/testing.md`, `Cargo.toml`, `Cargo.lock`.

**Verification** — `cargo fmt --check && cargo clippy --all-targets --all-features -- -D warnings && cargo test && cargo test --release --test direct_link_e2e -- --test-threads=1` — the complete Phase 1 gate passes; follow with the Overall validation LAN smoke.
