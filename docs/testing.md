# Resonance - E2E Testing Approach

How we verify the app end to end. This sits on top of, not instead of, unit tests and tests at the seams of deep modules. Those cover internals; this document covers behaviour through supported frontends.

## The three seams

1. **Offline audio renderer.** `resonance --input-file FILE... --render-to OUTPUT` drives the production spatial renderer at 48 kHz, faster than real time and without audio hardware. `tests/cli.rs` verifies the binary frontend with time-separated noise voices rendered through the real BRIRs: output must be right-dominant and then left-dominant by per-window channel energy, stay inside the peak ceiling, and have the exact padded length. Decode and output failures, multi-input ordering, and render modes are covered at the renderer and CLI seams. The echo path is composed in process: an app-level test feeds rendered playback back as delayed microphone echo through `App::frame` and asserts attenuation.
2. **Secure direct headless mode.** `resonance --headless --source FILE [--sink FILE] [--events FILE] (--mint-link FILE | --join-link FILE)` exchanges a file capability, authenticates signalling, establishes DTLS-SRTP, and carries Opus audio without the TUI or audio hardware. The source is a mono WAV paced in real time at its native rate. The optional sink is a 48 kHz stereo WAV containing exactly what the output device would have received, including leading silence. This remains a concrete test frontend rather than a general source/sink trait pair.
3. **Structured event log.** JSON-lines via `--events` records `link_minted`, `seat_assigned`, `peer_connected`, `peer_lost`, `peer_muted`, and per-second `stats`, each with integer milliseconds since process start. `seat_assigned` is emitted immediately before `peer_connected`, with minter seat `0` and joiner seat `1`. Stats contain monotonic underrun, outbound-overflow, playout-overflow, malformed, and stale counters. Capabilities and signalling secrets never enter events or diagnostics.

## Secure direct-link process E2E

`tests/direct_link_e2e.rs` drives the public binary through capability files. The release audio scenario verifies:

- a mode-`0600` capability publication and minter-only cleanup;
- fixed authenticated role seats `0` and `1`, announced before connection;
- bidirectional two-tone isolation and the expected 0° BRIR output;
- the non-frame-aligned final source tail;
- exact sink duration, zero overflows, and bounded clean shutdown.

The real-time audio scenario is ignored in debug builds because an unoptimised reference libopus build is not stable under its pacing budget. Run it with:

```bash
cargo test --release --test direct_link_e2e -- --test-threads=1
```

The failure scenario uses independent processes plus a minimal test-side RSB1 client:

- a capability with a tampered secret exits `1` without readiness events or non-silent playout, while the minter remains usable;
- an authenticated holder sends `Hello`, verifies `Ready`, and withholds `Offer`; another process receives the typed provisional-busy diagnostic and exits `1`;
- dropping that holder reopens admission and a replacement process reaches secure readiness;
- while that pair is connected, a third process receives the typed full diagnostic and exits `1`;
- after the minter exits and removes only its owned publication, a copied stale capability exits `1` within the bootstrap bound.

Every pre-readiness failure checks that no seat or peer is announced and no non-silent samples are rendered. Every child has a deadline and is reaped. Full capability URIs, Base64url secrets, and hexadecimal secrets are excluded from stdout, stderr, and events.

Production discovery advertises up to sixteen usable IPv4 host addresses. The runtime binds a distinct TCP/UDP pair per address, omits an address if either bind fails, and fails setup if none remain. SDP carries every retained host candidate, and the selected transmit source determines the exact socket. This supports loopback and directly reachable LAN routes without wildcard-source ambiguity.

## Manual secure LAN smoke

After `cargo build --release`, use valid mono WAV files on two hosts:

```bash
# Host A
target/release/resonance --headless --source "$SOURCE_A" --sink /tmp/a-out.wav \
  --events /tmp/a-events.jsonl --mint-link /tmp/resonance-link

# Copy /tmp/resonance-link to Host B, then on Host B:
target/release/resonance --headless --source "$SOURCE_B" --sink /tmp/b-out.wav \
  --events /tmp/b-events.jsonl --join-link /tmp/resonance-link
```

Both processes should emit `peer_connected`, produce non-silent spatial output, exit `0`, and leave no minter-owned link file. This smoke covers directly reachable IPv4 LAN host candidates only. There is no STUN, TURN, NAT traversal, relay, IPv6, Internet-reachability, or arbitrary-topology claim; host firewalls must permit the ephemeral direct TCP and UDP traffic.

## Current test layers

1. **In-process deterministic tests.** Audio renderer, codec, resampling, convolution, capability, bootstrap, SDP, WebRTC engine, direct worker, recovery policy, application controller, widgets, and snapshots run without external peers or audio hardware. Controlled clocks and deterministic jitter samples pin timing policy; real loopback socket tests cover the direct runtime where the socket boundary matters.
2. **Process-level E2E.** `tests/cli.rs` verifies the offline binary frontend. `tests/direct_link_e2e.rs` verifies secure capability exchange, process lifecycle, admission failures, redaction, encrypted direct audio, event ordering, and rendered output through real loopback TCP/UDP.
3. **Degraded-network tests.** Controlled latency, jitter, and loss are deferred. The intended harness is macOS dummynet or Linux `tc netem`; current automated coverage does not claim those conditions.
4. **Humans and real devices.** LAN smoke, wired-headphone listening, the spatial/centred toggle, and long-running live-device checks cover hardware, perceived quality, and network environments that deterministic tests cannot.
