# Resonance - E2E Testing Approach

How we verify the app end to end. This sits on top of, not instead of, unit tests and tests at the seams of deep modules - those cover the internals; this doc covers the outside.

Testability here is an architecture decision: three seams - each arriving when a rung needs it, not necessarily the first rung that touches it - make every slice verifiable from the outside.

## The three seams

1. **Audio file source/sink.** The pipeline reads from an audio source (live mic, or a WAV file paced in real time by the sample clock) and writes to an audio sink (output device, or a WAV file capturing exactly what would have hit the headphones). Tests inject known audio and capture real output; CI needs no audio hardware.

   The local WAV-playback rung deliberately adopted no general source/sink traits. Live mic capture is callback-pushed while file playback is output-callback-pulled, and forcing both timing models through one public trait is premature. Instead it verifies the output path through a timing-specific, hardware-free renderer seam in `audio::playback`: the exact callback core, driven directly by tests with no CPAL stream.

   The spatial rung adopted the *sink half* concretely: `resonance --input-file ... --render-to out.wav` drives the exact production renderer offline at 48 kHz, faster than real time with no device, and writes the stereo WAV the headphones would have received. `tests/cli.rs` uses it for binary-level E2E: time-separated noise voices rendered through the real BRIRs must come out right-dominant then left-dominant (per-window L/R energy, ~5x measured ratios against 2x margins), inside the peak ceiling, at the exact padded length. The echo path is composed in-process instead: an app-level test feeds rendered playback back as a delayed mic echo through `App::frame` and asserts the canceller attenuates it.

   The loopback network rung landed both halves for headless mode, still concretely rather than as general traits: `--source` (a mono WAV standing in for the mic, paced in real time at its native rate) and `--sink` (a 48 kHz stereo WAV of exactly what the output device would have received, leading silence included). A general trait pair stays deferred until a rung actually needs interchangeable sources and sinks beyond these.
2. **Headless mode.** The secure direct seam is `resonance --headless --source FILE [--sink FILE] [--events FILE] (--mint-link FILE | --join-link FILE)`. It exchanges a file capability, authenticates signalling, and carries audio through DTLS-SRTP without the TUI or audio hardware. The address-based `--port`/`--peer` headless and TUI paths remain available only as the explicitly legacy plaintext seam during Phase 1.
3. **Structured event log.** JSON-lines via `--events` records `peer_connected`, `peer_lost`, `peer_muted`, and per-second `stats`, each with integer milliseconds since process start. Secure direct minting adds secret-free `link_minted`; secure readiness adds `seat_assigned` immediately before `peer_connected`, with minter seat `0` and joiner seat `1`. Tests assert events rather than scrape the TUI, and assert that capabilities never enter events or diagnostics.

## Secure direct-link process E2E

`tests/direct_link_e2e.rs` drives the public binary through link files. The release-only success scenario preserves the established two-tone duration and spectral thresholds, verifies fixed role seats, the non-frame-aligned final source tail, bounded shutdown, mode-`0600` publication, and exact-owner cleanup. It is ignored in debug builds because real-time libopus scheduling is not stable there; `cargo test --release --test direct_link_e2e -- --test-threads=1` is the audio gate.

The failure scenario uses independent processes plus a minimal test-side RSB1 client:

- a capability with a tampered secret exits `1` without readiness events or non-silent playout, while the minter remains usable;
- an authenticated RSB1 holder sends `Hello`, verifies `Ready`, and withholds `Offer`; another process receives the typed provisional-busy diagnostic and exits `1`;
- dropping that holder reopens admission and a replacement real join process reaches secure readiness;
- while that pair is connected, a third process receives the typed full diagnostic and exits `1`;
- after the minter exits and removes only its owned publication, a copied stale capability exits `1` within the bootstrap bound.

Every failure path explicitly checks for no `seat_assigned` or `peer_connected`, no non-silent sink samples, and no full URI, Base64url secret, or hexadecimal secret in stdout, stderr, or events. Every child has a deadline and is reaped.

Production discovery advertises up to sixteen usable IPv4 host addresses. The runtime binds a distinct TCP/UDP pair per address, omits an address if either bind fails, and fails setup if none remain. SDP carries all retained host candidates and the selected transmit source determines the exact socket; this supports loopback and directly reachable LAN routes without wildcard-source ambiguity.

Manual two-host LAN smoke, after `cargo build --release`, using valid mono WAV files:

```bash
# Host A
target/release/resonance --headless --source "$SOURCE_A" --sink /tmp/a-out.wav \
  --events /tmp/a-events.jsonl --mint-link /tmp/resonance-link

# Copy /tmp/resonance-link to Host B, then on Host B:
target/release/resonance --headless --source "$SOURCE_B" --sink /tmp/b-out.wav \
  --events /tmp/b-events.jsonl --join-link /tmp/resonance-link
```

Both processes should emit `peer_connected`, produce non-silent spatial output, exit `0`, and Host A should remove its owned link. This smoke covers directly reachable IPv4 LAN host candidates only. There is no STUN, TURN, NAT traversal, relay, IPv6, Internet-reachability, or arbitrary-topology claim; host firewalls must permit the ephemeral direct TCP and UDP traffic.

## The legacy raw E2E test: two instances, two tone fixtures

Shipped as `tests/headless_e2e.rs` (layer 2 below):

```bash
resonance --port 7001 --peer 127.0.0.1:7002 --headless --source a_440hz.wav --sink a_out.wav --events a.jsonl
resonance --port 7002 --peer 127.0.0.1:7001 --headless --source b_1khz.wav --sink b_out.wav --events b.jsonl
```

Symmetric flags, no roles, no stdout link. The lifecycle is EOF-driven and deterministic - no fixed-duration timer controls completion (a 30 s harness deadline only bounds failure): each instance starts pacing its source when the peer first connects, stops sending entirely (audio and pings) at source EOF while continuing to receive, and exits 0 once the peer is marked gone. Two instances therefore wind down a liveness timeout after the longer file ends. Assert:

- **Connection**: `peer_connected` and `peer_lost` exactly once per event log; both processes exit 0; every log line is a flat JSON object whose `t` values never decrease.
- **Stats**: a `stats` line per elapsed second (minus one for cadence slack), all five counters non-decreasing.
- **Audio**: distinct pure-tone fixtures (440 Hz × 3 s and 1 kHz × 4 s; 48 kHz mono f32 at amplitude 0.5, so the E2E exercises the equal-rate capture-to-wire path - the resampling paths are covered at the seams in-process). Outbound audio crosses protocol v3 as mono 48 kHz Opus in VOIP mode at 40 kbps, one 10 ms frame per datagram, and is decoded before rendering. The default seat pair (0/1) renders at 0°, so the peer's tone arrives convolved through the vendored 0° BRIR. Each sink's left channel is analysed in twenty non-overlapping 100 ms Goertzel windows anchored at that instance's own `peer_connected.t` × 48 samples/ms plus a 500 ms guard. A window passes when the peer's tone sits above a positive floor, at ≥ 10× the own-tone energy, with the own tone below the floor - a sink contains only peer audio by construction. The floor is re-derived against the 0° IR's measured (fixed, vendored) response: 1% of `|H_L(0°, f)|² ×` the fixture's own per-window band energy (`|H_L(0°, 440)|² = 0.3072`, `|H_L(0°, 1000)|² = 1.2887`), so it tracks each tone's actual level rather than assuming a uniform one; it stays an anti-silence anchor, not a level assertion (a floor at 4× the measured response makes the run fail - it is load-bearing). ≥ 18 of 20 windows must pass per sink.
- **Spatial reciprocity**: a second scenario launches the pair with explicit lateral seats (`--seat 0`, `--seat 2`), so each hears the other at ±60°, and asserts opposite near-ear dominance in the two sinks. The 440/1000 Hz pair shows no reliable head-shadow contrast at a single tone (the spec's single-tone colouration risk), so this run uses tones chosen for a robust, ±20 Hz-stable ratio with integer cycles per 100 ms window: instance A plays 2250 Hz (3 s), instance B plays 1880 Hz (4 s). A at seat 0 hears B through the L60° BRIR (near ear left); B at seat 2 hears A through R60° (near ear right). Over the same anchoring and 20 windows, each sink requires near-ear band energy ≥ K × far-ear, with K the measured near/far ratio quartered: sink A K = 6.9 (measured 27.8; `|H_L(L60°, 1880)|² = 1.6673` vs `|H_R|² = 0.0600`), sink B K = 2.5 (measured 10.2; `|H_R(R60°, 2250)|² = 1.2535` vs `|H_L|² = 0.1227`) - K is the measured ratio quartered and rounded down - plus the same anti-silence floor. All response constants are full-length complex DFTs of the unit-energy-normalised vendored IRs (`assets/brir/M+000.wav`, `M+060.wav`, `M-060.wav`; revision pinned by the per-WAV SHA-256 hashes in `assets/brir/NOTICE`) at 48 kHz. The opposite handedness between the two sinks is reciprocity asserted from outside - the whole chain (flag → ping → geometry → convolution → sink) in both directions. ≥ 18 of 20 windows per sink. (The ratio is common-mode-stable across windows even though the absolute per-window energy swings ~10× from clock/resample drift; that is why the near/far ratio, not an absolute level, carries the claim.) On 2026-07-23 the floor and dominance thresholds were re-measured through the v3 Opus path using the same windows over three runs. Minimum peer-energy/floor margins were 1.62×/0.65× for the default sinks and 0.17×/2.89× for the seat sinks; each sub-1× value was one permitted realtime dropout and at least 19/20 windows passed. The default sinks kept own-tone energy below the floor by at least 86.6×/72.5×. Minimum seat near/far ratios were 23.37×/9.89×, still about 4× the 6.9/2.5 assertions. The fixed-file BRIR DFTs do not depend on the codec, so no constant changed. One codec-era flake mode was found and fixed rather than absorbed: with the dev profile's Debug C build of libopus the seat run failed twice at 17/20 (floor sub-check, dropout windows), while a matched experiment showed the pre-codec baseline at 10/10; building `opusic-sys` at `opt-level = 3` under the dev profile (`Cargo.toml [profile.dev.package.opusic-sys]`) restored 15/15. Unoptimised libopus starved realtime pacing under test load; release builds were never affected.
- **Wire contract**: a further scenario scripts the peer side directly - hand-crafted protocol-v3 pings against one instance - asserting `peer_muted` true then false lands between `peer_connected` and `peer_lost`, and the instance exits 0 on its own (mute needs a keyboard, so the two-binary case cannot exercise it). It also captures every datagram received from the instance, requires at least one audio-typed datagram, and asserts every such datagram is ≤ 300 bytes in total; this observes the real wire rather than an encoder return value and guards the no-fragmentation budget.

This legacy seam exercises file source → outbound pacing → Opus encode → plaintext protocol-v3 UDP → Opus decode → playout → render → file sink. Broader dropout and fidelity assertions (SNR, ViSQOL) are deferred to later rungs; codec group delay is pinned at its seam.

## The four layers

1. **In-process simulation** - multiple client cores in one test process, in-memory transport, mock clock. No sockets, no realtime, no flake. Future home of session logic tests when those rungs land: seat assignment, link minting, host-leaves-session-continues, bad-link rejection. Milliseconds per test.
2. **Process-level E2E** - the two-instance tests above (tone exchange, spatial seat-asymmetry with reciprocity, and scripted-peer wire-contract edges), scaled to N clients. Real UDP, real timing, on loopback or LAN; real codec when one exists.
3. **Degraded networks** - same tests through simulated latency/jitter/loss. macOS: `dnctl`/`pfctl` (dummynet). Industrial option: Linux containers with `tc netem` per client, which also enables NAT-ish topologies for join-flow tests. Deferred until the happy path is solid.
4. **Humans** - the spatial/centred toggle experiment from the vision. No harness replaces ears.

## Mapping concerns to tests

### Spatial audio

Stereo output is measurable - the single-client version of this already runs in CI via `--render-to` (see above). For N clients: give each a distinct tone/band, then in client X's stereo sink measure per-source ILD (left/right energy ratio) and ITD (GCC-PHAT):

- Each source's measured azimuth matches its seat.
- **Consistency**: A's measured azimuth for B ≈ −(B's for A).
- **Sticky seats**: churn clients in and out; a surviving source's ILD/ITD never moves.
- **Toggle**: in centred mode, ILD ≈ 0 for every source.

### Mix protection

N overlapping sources at full level: output peak stays below 0 dBFS (limiter works) and each source remains spectrally detectable (nobody squashed out).

### Session lifecycle

The Phase 1 direct-link process seam covers one minter, one joiner, fixed seats `0`/`1`, capability admission, provisional busy, connected full, stale/wrong capabilities, and owner-only cleanup. Multi-member continuity, member-minted replacement links, and host departure remain later session rungs and belong primarily at layer 1 with selected process regressions.

### Soak

One long-running layer 2 test (hours): underrun and overflow counters staying flat in the event-log stats. On loopback that catches buffer creep in the pipeline itself; real-time audio's other classic slow failure - sound-card clock drift - needs a live-device long run and latency telemetry, both later rungs.

## Implication for the tracer bullets

The legacy raw two-instance test was a milestone, not the first slice: binary runs → local audio in → local audio out → loopback pair. The secure direct-link rung reuses the same `--headless`, file source/sink, and event seams while replacing address exchange with a capability and encrypted transport. Local WAV playback was the exception noted above: it proved the output path with a hardware-free renderer seam; the concrete file source/sink arrived with the loopback network rung that needed them.
