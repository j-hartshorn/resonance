# Spec: Secure direct-link WebRTC voice

## Context

Resonance currently sends Opus packets and peer state over an unauthenticated, unencrypted UDP protocol. That tracer bullet proved two-peer spatial voice, but it remains an explicit exception to the product's end-to-end-encryption requirement and exposes transport details through `--port` and `--peer`.

This change replaces that path with a capability-authenticated WebRTC connection using `str0m` 0.21. WebRTC provides ICE connectivity checks, DTLS peer authentication, SRTP encryption and replay protection, RTP/RTCP, and a reliable ordered data channel. Resonance continues to encode and decode Opus itself, preserving mono 48 kHz audio, 40 kbit/s VOIP mode, 10 ms frames, AEC, BRIR spatialisation, and the existing playout path.

The tracer bullet remains deliberately narrow: one minter and one joiner connect directly over loopback or an IPv4 LAN using host candidates. The capability link bootstraps authenticated SDP over a short-lived peer-to-peer TCP connection. It does not add rendezvous infrastructure, NAT traversal, manual paste-back signalling, mesh membership, or more than two seats.

Delivery has two vertical phases. Phase 1 proves capability-authenticated WebRTC audio and control end to end through headless link files. The existing TUI network path remains temporarily available and explicitly legacy. Phase 2 adds the TUI flow and role-based recovery, then removes every supported plaintext network path. The secure direct-link capability is complete only after Phase 2.

## Goals

- Replace the two-peer plaintext transport with authenticated DTLS-SRTP using `str0m` 0.21.
- Treat possession of one process-scoped capability link as authority to claim the vacant joiner seat.
- Keep a minted link byte-for-byte stable while its minter role remains active, including relistening after connection loss.
- Preserve the existing reference-libopus encoding, decoding, AEC, spatialisation, and playout path without transcoding or WebRTC audio processing.
- Add no steady-state jitter holdback beyond the existing playout design; configure at most one RTP packet of `str0m` audio reordering.
- Carry mute and initial seat state over an authenticated reliable ordered data channel.
- Support loopback and directly reachable IPv4 LAN peers with visible, bounded failure behaviour.
- Provide file-based headless capability exchange and `[l]` mint/show/copy plus `[j]` paste/join TUI flows.
- Retire the milestone-only interactive file-playback TUI while retaining offline file rendering as an audio verification seam.
- Remove the old plaintext protocol and `--port` / `--peer` interface after the TUI migration.

## Non-goals

- More than two peers, mesh negotiation, roster propagation, or seat assignment beyond the initial pair.
- Session survival after the minter exits, minter migration, or rendezvous ownership transfer.
- STUN, server-reflexive candidates, UPnP, TURN, relays, or an Internet-reachability claim.
- Manual offer/answer paste-back when direct TCP signalling cannot reach the minter.
- Browser interoperability or support for non-Resonance WebRTC peers.
- New codecs, transcoding, WebRTC acoustic processing, or changes to Opus quality settings.
- An adaptive jitter buffer, new packet-loss concealment, or recovery of packets released as gaps.
- Stable human identity; the selected remote network address remains the displayed peer identity.
- Cross-platform clipboard integration; macOS `pbcopy` is attempted and the link modal remains the fallback.
- Link rotation or selective revocation while remaining in the minter role. Switching to joiner invalidates the local minted capability.
- Protecting a capability after the user shares it or leaves it in clipboard history.
- Interactive file playback or combining file playback with calls; `--input-file FILE... --render-to OUTPUT` remains only as a hardware-free verification frontend.

## Key discoveries

- The public network modes are currently defined by symmetric `--port` and `--peer` arguments, including headless mode (`src/cli.rs:5`, `src/cli.rs:45`, `src/cli.rs:62`, `src/cli.rs:167`).
- Both TUI and headless launches construct the same fixed-peer network worker before their main loops (`src/main.rs:72`, `src/main.rs:143`, `src/main.rs:165`).
- The worker binds one UDP socket, filters received datagrams by the configured peer, and writes raw protocol packets (`src/net/thread.rs:234`, `src/net/thread.rs:245`, `src/net/thread.rs:370`, `src/net/thread.rs:408`).
- Protocol v3 carries Opus in plaintext and carries mute/seat state in ping packets (`src/net/protocol.rs:26`, `src/net/protocol.rs:97`, `src/net/thread.rs:526`, `src/net/thread.rs:607`).
- The existing codec boundary already exposes encoded Opus packets independently from transport, while tuning fixes 10 ms frames and 40 kbit/s (`src/audio/codec.rs:88`, `src/audio/codec.rs:111`, `src/tuning.rs:57`, `src/tuning.rs:59`).
- Existing intentional receive buffering is a 30 ms playout prebuffer backed by a 250 ms ring (`src/tuning.rs:53`, `src/tuning.rs:55`).
- Headless mode and its JSON-lines event log are established outside-in test seams; link and seat events were explicitly deferred to the joining rung (`docs/testing.md:15`, `docs/testing.md:16`, `docs/testing.md:17`, `docs/testing.md:19`).
- Current headless lifecycle begins pacing after connection and exits after a connected peer becomes gone (`src/headless/mod.rs:35`, `src/headless/mod.rs:189`, `src/headless/mod.rs:210`).
- The settled initial-pair seat rule currently depends on raw transport epoch/port ordering and must be superseded for capability roles (`docs/decisions.md:49`).
- The settled codec is reference libopus, mono 48 kHz, 40 kbit/s, with 10 ms frames and no in-band FEC (`docs/decisions.md:61`).
- `str0m` exposes host-candidate insertion, encoded-frame writes, depayloaded `MediaData`, reliable ordered channels, and configurable audio reordering (`str0m-0.21.0/README.md:66`, `str0m-0.21.0/src/media/writer.rs:137`, `str0m-0.21.0/src/media/event.rs:217`, `str0m-0.21.0/src/change/sdp.rs:389`, `str0m-0.21.0/src/config.rs:407`).
- `str0m` requires every `Rtc` mutation to be followed by a complete `poll_output()` drain before the next mutation (`str0m-0.21.0/README.md:118`).

## Proposed approach

### Capability

A link has the form `resonance://join/<base64url-payload>`. Version 1 uses unpadded RFC 4648 URL-safe Base64 over this binary layout:

```text
version         u8       0x01
endpoint_count  u8       1..=16
endpoints       N * 6    IPv4 octets, then non-zero u16 big-endian TCP port
link_secret     32 bytes cryptographically random
```

Endpoints are strictly increasing by `(u32::from(ip), port)`, which both canonicalises and deduplicates them. The decoded payload is `34 + 6N` bytes: 40 bytes minimum and 130 maximum. The complete URI is at most 191 ASCII bytes. Parsers reject unknown versions, padded or non-canonical Base64, duplicate or unsorted endpoints, zero ports, trailing bytes, and lengths outside that exact shape. Advertised addresses may be loopback or usable unicast interface addresses; wildcard, broadcast, multicast, and IPv4 link-local addresses are excluded.

This deterministic vector uses secret bytes `00` through `1f` and is for tests only:

```text
hex: 01027f0000011b59c0a80102ffff000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f
uri: resonance://join/AQJ_AAABG1nAqAEC__8AAQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHw
```

The payload has no wall-clock expiry. Its authority exists only while the minter process retains the matching secret and listener. Secret-bearing types redact `Debug` and errors. Capabilities, SDP, ICE passwords, and authentication tags never appear in structured events, stderr details, or ordinary logs.

HKDF-SHA-256 uses salt `resonance/direct-link/v1` and the 32-byte secret as input keying material. It expands `context` to 16 bytes, `bootstrap/minter-to-joiner` to a 32-byte key, and `bootstrap/joiner-to-minter` to a separate 32-byte key. HMAC-SHA-256 authenticates signalling frames. For secret `00..1f`, the derived values are:

```text
context: c34fee66b8d6f05b7417a586b15620a0
m2j key: 93a7f6584e9e7297891c882aa640f1f5646dd29fa98760f52f89175dee103d0b
j2m key: eef4aa6c83154bf09da979d4e47559973d9475d6978578cf10fd68c629e75d0a
```

### Authenticated direct bootstrap

The capability endpoints identify a direct TCP listener. TCP provides reliable bounded framing, not identity or confidentiality. Version 1 frames use:

```text
frame_len       u32 big-endian, bytes after this field including tag
magic           4 bytes, "RSB1"
message_type    u8
link_context    16 bytes
attempt_nonce   32 bytes
challenge       32 bytes
payload_len     u32 big-endian
payload         payload_len bytes
hmac_tag        32 bytes
```

`frame_len` must equal `89 + payload_len + 32`. Payloads are at most 32,768 bytes, so `frame_len` is at most 32,889. The tag is HMAC-SHA-256 over `resonance/bootstrap/v1\0` followed by every frame byte from `magic` through the payload; the outer `frame_len` and tag are not MAC input. Verification uses the direction key selected by the message type and constant-time tag comparison.

Message types and type-specific constraints are:

| Value | Name | Direction | Nonce/challenge | Payload |
| --- | --- | --- | --- | --- |
| `0x01` | `hello` | joiner → minter | fresh nonce / all zero | empty |
| `0x02` | `ready` | minter → joiner | echoed nonce / fresh challenge | empty |
| `0x03` | `offer` | joiner → minter | echoed nonce / echoed challenge | non-empty UTF-8 SDP |
| `0x04` | `answer` | minter → joiner | echoed nonce / echoed challenge | non-empty UTF-8 SDP |
| `0x05` | `busy` | minter → joiner | echoed nonce / all zero | empty; retryable |
| `0x06` | `full` | minter → joiner | echoed nonce / all zero | empty; terminal |
| `0x07` | `reject` | minter → joiner | echoed nonce / echoed challenge | one byte: `1` malformed SDP, `2` unsupported SDP shape, or `3` local setup failure |

Unknown types or wrong field shapes are malformed. SDP is authenticated before UTF-8 decoding or parsing. A deterministic `hello` vector using the derivation vector above and nonce bytes `20..3f` is:

```text
000000795253423101c34fee66b8d6f05b7417a586b15620a0202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f000000000000000000000000000000000000000000000000000000000000000000000000073654bfd12b92a212b3b81ff7507571f1c7427ba998a5da85b512026204f86c
```

For each connection, the joiner sends `hello`; the minter authenticates it and returns `ready`, `busy`, or `full`. After `ready`, the joiner sends `offer`, the minter authenticates and validates it, and the minter returns `answer` or `reject`. The joiner verifies the complete response before applying an answer. TCP closes after the answer or status.

The fresh joiner nonce makes replayed initial status invalid. The per-connection challenge makes a captured offer invalid on another connection without an unbounded replay cache. Direction-separated keys and explicit types prevent reflection and cross-message reuse. Exact SDP authentication covers fingerprints, ICE credentials, candidates, and roles.

Bootstrap permits at most eight concurrently open TCP connections, a three-second connect budget across parallel endpoint attempts, a three-second read or write deadline per frame, one active reservation, and a ten-second deadline from `ready` to secure WebRTC readiness. Unauthenticated, malformed, oversized, stalled, or wrong-context connections close without creating `str0m` state or reserving a seat.

### WebRTC engine

The joiner creates the SDP offer from an empty codec configuration with exactly one custom payload: PT 111, Opus, 48 kHz RTP clock, RTP channel count 2 as required by the Opus RTP mapping, no resend payload, and mono format parameters `minptime=10;stereo=0;sprop-stereo=0;useinbandfec=0;usedtx=0`. Transport-wide congestion feedback may remain enabled; NACK, RTX, PLI, FIR, and REMB are disabled. This avoids `str0m`'s defaults, which include video codecs and advertise Opus in-band FEC.

Before either side applies remote SDP, it validates exactly one `sendrecv` audio m-line with that sole Opus payload, exactly one application m-line for the required data channel, RTCP mux, no extra media/codecs/directions, and no disallowed feedback. The complete SDP carries a fresh DTLS fingerprint, ICE credentials, and no more than sixteen IPv4 host candidates. `str0m` unconditionally emits `a=ice-options:trickle`; validation permits that capability declaration, but Resonance sends no candidate updates after the complete offer and answer.

The minter creates fresh WebRTC state only after authenticating and validating the offer and returns its similarly validated answer inside the authenticated response. Both sides reject SDP containing non-host, non-IPv4, wildcard, multicast, broadcast, or link-local candidates before `accept_offer` or pending-offer application. `str0m` fingerprint verification remains enabled and DTLS is explicitly pinned to 1.2, so the authenticated SDP selects the certificate identity and DTLS proves possession before SRTP keys are accepted.

A pairwise engine exclusively owns one `str0m::Rtc`, a bounded set of candidate sockets, SDP pending state, RTP timing, control channel, and protocol timers. Each advertised local address has its own bound UDP socket and candidate. `Output::Transmit.source` selects that socket; receipt on it supplies the exact destination address to `Input::Receive`. The minter likewise has one bound TCP listener per advertised capability endpoint. An address whose socket pair cannot bind is omitted; minting or joining requires at least one usable address. This avoids wildcard-socket source and destination ambiguity on multi-interface hosts.

Blocking TCP work has deadlines and cannot block the `Rtc` timer/input/output loop. Every mutation, including SDP changes, candidate insertion, input, media writes, and channel writes, is followed by a full output drain through `Output::Timeout`.

Each attempt is disposable. The minter can replace a failed attempt while retaining its listener and link. The joiner can create fresh attempt state while retaining the parsed capability.

### Media

Resonance's existing encoder continues producing one 10 ms, 480-sample, 40 kbit/s VOIP Opus packet. The encoded bytes pass directly to `str0m`'s frame writer without decoding or re-encoding. RTP media time advances by exactly 480 samples per frame.

Incoming `MediaData.data` passes unchanged to the existing reference-libopus decoder. Output resampling, BRIR convolution, five-lane rendering, the 30 ms prebuffer, live playout ring, sink, and AEC reference remain unchanged. Stale captured samples and partial encoder frames are cleared at connection boundaries; audio produced before secure readiness is dropped rather than queued.

`RtcConfig::set_reordering_size_audio(1)` replaces `str0m`'s 15-packet default. Audio does not negotiate NACK/RTX. A reported discontinuity increments a gap counter and the current packet is decoded immediately without waiting, PLC, FEC, retransmission, or decoder reset. Late packets already released as gaps are discarded.

The measurable buffering contract excludes network transit time: after an established in-process pair receives a no-loss RTP datagram at controlled time `T`, its `MediaData` must be emitted without advancing the clock beyond `T`. If one 10 ms packet is dropped, the following datagram delivered at `T + 10 ms` must likewise emit without advancing beyond its arrival time. The existing 30 ms playout prebuffer remains the only intentional steady-state audio holdback.

### Control and readiness

The joiner creates a reliable ordered channel labelled `resonance-control` with protocol `resonance-control-v1`. Each binary message is at most 64 bytes and uses:

```text
magic        4 bytes, "RSC1"
message_type u8
payload_len  u16 big-endian
payload      payload_len bytes
```

Type `0x01` is `initial_state` with exactly two payload bytes: seat, then muted as `0` or `1`. Type `0x02` is `mute_state` with exactly one `0` or `1` byte. Canonical vectors for minter seat `0` unmuted and a later muted update are `525343310100020000` and `5253433102000101`. Unknown types, invalid booleans, mismatched lengths, trailing bytes, and messages over 64 bytes fail the connection.

The minter must report seat `0`; the joiner must report seat `1`. This supersedes the raw transport's `(epoch, port)` ordering for the direct-link pair. Future mesh admission owns later sticky-seat assignment.

A peer is announced only after ICE and DTLS are connected, the control channel is open, and both initial states are received and validated. A role/seat mismatch or malformed message fails the connection. ICE and DTLS state replace the old application ping as liveness evidence.

### Application state and TUI

The application controller has three exclusive roles:

- `Idle`: no retained capability or active attempt.
- `Minter`: one secret, cached link, listener, and at most one WebRTC attempt.
- `Joiner`: one parsed remote capability and at most one WebRTC attempt.

The default no-argument TUI eagerly opens capture and live playback and retains one idle-capable direct worker for the application lifetime. Media rings remain attached while role changes replace only capability, listener, and attempt state. Interactive `--input-file` playback and `[p]` are removed; `--input-file` is valid only with `--render-to`.

Changing role destroys the previous role's secret and listeners before starting the new role. Link validation occurs before that destructive transition.

In Phase 1, the direct-link grammar is:

```text
resonance --headless --source FILE [--sink FILE] [--events FILE] (--mint-link FILE | --join-link FILE)
```

The two link options are mutually exclusive and reject `--port`, `--peer`, and `--seat`. `--source` remains required; sink and event behaviour remain as documented. The minter chooses ephemeral TCP and UDP ports, atomically writes the capability through a mode-`0600` temporary file in the destination directory, and renames it over the destination without following a destination symlink. Only after replacement succeeds, the event file receives exactly `{"event":"link_minted","t":N}` followed by `\n`, where `N` is integer milliseconds since process start; the event never contains the path or capability. On secure readiness, each process emits `{"event":"seat_assigned","t":N,"seat":S}` immediately before `peer_connected`, with `S = 0` for the minter and `S = 1` for the joiner.

Headless direct mode remains a one-session test frontend. Before connection it waits indefinitely as minter or uses the joiner's bounded initial setup. At local source EOF, it preserves the existing source contract by zero-padding a final incomplete 480-sample Opus frame, sends every complete frame, drains the existing playout window, and initiates clean WebRTC close. Only stale partial state abandoned at an attempt boundary is discarded. A peer close after connection follows the same drain path. Either clean path exits `0` within a one-second shutdown deadline. Argument errors retain the parser's exit code; link, setup, I/O, or protocol failure before secure connection exits `1`. This finite connected-session lifecycle lets process E2E exercise cleanup without changing the Phase 2 minter/reconnect product behaviour.

A clean minter shutdown removes the link file only if it still contains that minter's exact capability. A crash may leave a stale file, but a dead minter cannot authenticate it.

In Phase 2, `[l]` while disconnected mints, displays, and attempts to copy a link through `pbcopy` stdin without a shell. At most one copy job exists. A repeated `[l]` cancels and reaps any pending job, then starts a fresh copy of the exact cached link without regenerating network state. The asynchronous subprocess has a one-second deadline; spawn, write, exit, or timeout failure remains visible beside the full link. Timeout, valid role change, and application shutdown kill and reap any pending child before continuing. After peer loss `[l]` still returns the cached link. While connected, `[l]` is disabled and explains that another participant requires the future mesh slice.

`[j]` opens a paste/edit modal while disconnected or reconnecting. The modal retains at most 512 UTF-8 bytes. A typed insertion or complete paste that would exceed that byte bound is rejected atomically, leaves the existing buffer unchanged and editable, and shows a too-long error. Bracketed paste is enabled through an ownership guard that disables it on normal return, error, and panic unwind. Enter trims surrounding ASCII whitespace before capability validation; interior whitespace remains invalid. Invalid input remains editable without changing role. Submitting a valid link while minter cancels any clipboard job, destroys the local listener and cached link, then becomes joiner. Submitting a replacement while reconnecting changes the retry target. `[j]` is disabled while connected.

Status distinguishes listening, connecting, securely connected, relistening, redialling, unreachable, rejected, timed out, and `Room is full (2/2)`. The selected authenticated remote ICE address is the displayed peer identity.

### Admission and recovery

The first authenticated `hello` accepted while vacant atomically receives the sole ten-second provisional reservation and a `ready` response. Other valid holders receive authenticated retryable `busy` while that reservation exists. Reservation failure or timeout reopens admission. Only secure WebRTC readiness converts the reservation into occupancy; only then do other holders receive terminal authenticated `full`, displayed as `Room is full (2/2)`.

After a declared loss, the minter discards only the failed WebRTC attempt and relistens with the same capability. The joiner creates fresh attempt state and redials the same link after 250 ms, doubling to a five-second cap with ±20% random jitter. Captured audio is dropped while disconnected.

The first valid capability holder to reach secure readiness wins seat `1`; the former joiner has no identity reservation. `Busy` keeps automatic redial active, while `full` stops it. Initial unreachable or timed-out joins stop for user correction; unreachable or timed-out recovery attempts continue retrying with visible status.

### Failure handling

- Link syntax, version, bounds, and endpoint errors fail before role changes.
- Local bind or candidate-gathering failure prevents minting and leaves no link.
- Clipboard failure affects only copy status.
- Unauthenticated bootstrap input is bounded and closed without SDP parsing or peer state.
- Authenticated malformed SDP receives a typed authenticated rejection.
- ICE, DTLS, control-channel, or fatal `str0m` errors tear down only the attempt and invoke the role's recovery rule.
- Invalid media or control data cannot announce a peer or refresh connection state.
- Shutdown joins workers, destroys secrets, closes sockets, and best-effort removes an owned link file.

## Verification

### Protocol and unit tests

Capability tests cover canonical round-trip, stable serialisation, bounds, malformed encodings, address filtering, redaction, owner-only atomic file replacement, and owned-file cleanup.

Canonical vectors pin the exact link, HKDF, bootstrap HMAC, and control encodings. Real loopback TCP tests cover matching links, wrong secrets, tampered challenges/nonces/roles/status/offer/answer/fingerprint/candidates, cross-connection replay, truncation, oversize, three-second stalls, the eight-connection cap, retryable busy, terminal full, and ten-second reservation expiry. They prove no SDP is parsed before request authentication and that a waiting holder can join after the earlier reservation expires.

Candidate, SDP, and control tests cover host-only IPv4 policy, candidate bounds, exact Opus-only/FEC-off negotiation, rejection before remote SDP application, initial fixed seats, mute changes, message bounds/versioning, reliable ordered configuration, and rejection of incompatible state.

### In-process WebRTC tests

A deterministic two-`Rtc` pump with a controlled clock proves:

- joiner-offer/minter-answer negotiation with only Opus and the required channel;
- authenticated fingerprint success and substituted-fingerprint failure;
- byte-identical encoded Opus from frame writer to `MediaData.data`;
- absence of the known plaintext Opus payload from post-DTLS media datagrams;
- no media or announcement before authenticated readiness;
- 480-sample RTP timestamp increments;
- zero controlled-clock holdback after a no-loss datagram arrives and after the packet following one dropped 10 ms frame;
- current gap policy without PLC, retransmission, or decoder reset;
- ordered bidirectional mute transitions after the initial state;
- isolation between discarded and fresh control channels;
- complete output draining on every mutation path.

### Phase 1 process E2E

Real loopback binaries prove the exact direct-link CLI grammar, exact `link_minted` and `seat_assigned` events, link-file mint/join, fixed role seats and initial control readiness, unchanged rendered audio quality and spatialisation including the zero-padded final source frame, authenticated third-join denial, wrong/tampered-link rejection before announcement or playout, secret redaction, stale-link failure, role-specific exit codes, one-second clean shutdown, and owned-file cleanup. Existing output duration, frequency, level, channel-order, and spatial thresholds remain the quality gate. Mute transitions are covered at the deterministic control/WebRTC layer because headless mode has no mute command. Encrypted-datagram evidence comes from the in-process `str0m` wire test; the process test does not add a test-only packet-capture path.

### Phase 2 application tests

State and UI tests prove eager live-audio startup, exact minted-link reuse, one-second clipboard success/fallback, one-job cancellation and child reaping, 512-byte atomic input rejection, typed and bracketed-paste editing, surrounding-whitespace handling, bracketed-paste cleanup on normal, error, and panic-unwind paths, connected key disablement, non-destructive invalid input, destructive valid role switching, join-link replacement, same-link minter relisten, fresh-attempt joiner redial, retryable provisional busy, admission after reservation expiry, first-secure-ready vacancy admission, terminal connected-capacity denial, and identity publication only after authentication.

A final source and CLI audit proves interactive file playback, `[p]`, `--port`, `--peer`, `--seat`, raw protocol v3, plaintext ping state, and scripted raw-peer support are absent. Offline `--render-to` and secure headless mint/join remain supported. Active `docs/testing.md`, `docs/decisions.md`, and `TODO.md` describe the secure interface and no longer present retired raw or interactive-playback behaviour as current. A release binary has no supported unencrypted network mode.

Each phase passes:

```text
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```

Release-mode headless E2E remains part of transport acceptance because unoptimised reference libopus cannot sustain the real-time pacing budget.

## Key decisions & tradeoffs

- Use `str0m` 0.21 rather than a custom Noise transport: accept a larger integration for standard ICE, DTLS-SRTP, RTP/RTCP, replay protection, and data channels.
- Reject prerelease `webrtc-rs/rtc` for this slice: `str0m` is the credible released sans-I/O option.
- Use `str0m`'s encoded-frame API rather than RTP passthrough: retain Opus ownership without rebuilding RTP packetisation.
- Use standard SDP rather than the direct API: accept parsing overhead for the stable, exercised negotiation path.
- Have the joiner offer and minter answer: the link stays small, stable, and reusable across fresh attempts.
- Use short-lived direct TCP signalling rather than reliable UDP or fragmented datagrams: accept one TCP handshake for bounded multi-kilobyte SDP delivery.
- Authenticate both directions with challenge-bound HMAC rather than trusting TCP source or DTLS fingerprint alone.
- Keep signalling authenticated but unencrypted: SDP metadata is not treated as confidential; the capability secret and media remain protected.
- Use IPv4 host candidates only: deliver a clear loopback/LAN rung without IPv6 scope or NAT traversal complexity.
- Fix minter to seat `0` and joiner to seat `1`: replace ephemeral transport ordering with capability roles for this pair only.
- Use reliable ordered data for seat/mute state rather than RTP header extensions or legacy pings.
- Pin DTLS 1.2 rather than 1.3 or auto-negotiation: follow `str0m`'s lower-risk default for the two-Resonance tracer.
- Configure audio reordering to one packet and no NACK/RTX: prioritise live speech continuity over late recovery.
- Cache the minted capability for the whole minter role: repeated mint actions are idempotent; switching role is explicit revocation.
- Keep the raw TUI path during Phase 1: preserve existing product behaviour while the secure headless tracer proves the risky transport, but make no completed E2EE claim until Phase 2 removes it.
- Open live playback eagerly in the default Phase 2 TUI: accept output-device startup as a product requirement in exchange for one stable media pipeline across role changes.
- Remove interactive file playback rather than maintain a second TUI mode: retain offline rendering for deterministic audio verification.
- Split into two vertical phases rather than one large PR: first prove the secure outside-in headless path, then widen it into the TUI and delete plaintext.

## Risks / unknowns

- `str0m`'s dependency and crypto-provider build may affect binary size, build time, and supported development environments.
- Its sans-I/O mutation/drain invariant makes worker scheduling stricter than the current UDP loop; violating it can cause subtle stalls.
- Advertising multiple interface addresses from wildcard sockets can expose platform-specific source-address behaviour. Loopback and real LAN smoke tests are required.
- Direct TCP plus host-only ICE will fail on common routed or NATed networks by design. The error must not be mistaken for invalid credentials.
- DTLS, ICE, and data-channel setup add call-establishment latency even though steady-state buffering stays unchanged.
- Gating readiness on the data channel increases setup dependencies but prevents unauthenticated or semantically incomplete peer announcement.
- Clipboard managers and stale headless files can retain capability secrets outside Resonance's control.
- Eager live playback means the default TUI now fails visibly when no usable output device exists, even before a link action.
- Phase 1 temporarily leaves two transport implementations in the tree. The boundary is acceptable only if Phase 2 deletes the raw path rather than generalising both.

## Dependencies

- Product constraints: `docs/vision.md`, `docs/decisions.md`, `docs/testing.md`.
- Existing audio behaviour: `docs/2026-07-20_opus-voice-codec/spec.md`, `docs/2026-07-20_spatial-peer-voice/spec.md`.
- Transport research: `docs/research/2026-07-24_encrypted-transport-and-join-links.md`.
- `str0m` 0.21 with its AWS-LC crypto provider and without its example-only default feature.
- Current crates selected from the live index for Base64url, IPv4 interface enumeration, secure randomness, HKDF-SHA-256, and HMAC-SHA-256; exact versions are added with `cargo add` and verified against resolved sources.
- macOS `pbcopy` for best-effort clipboard integration in Phase 2.
- Tokio process support for bounded asynchronous `pbcopy`, and Crossterm bracketed-paste events with paired terminal cleanup.

## Phase outline

1. **Secure headless direct link** — Two headless Resonance processes exchange a file capability, authenticate SDP over direct TCP, establish DTLS-SRTP and a control channel, and exchange unchanged Opus audio over loopback/LAN with executable security and intentional-buffering evidence. The existing TUI path remains legacy during this tracer.
2. **TUI direct link and plaintext retirement** — The default call-ready TUI eagerly opens live audio; users mint, reuse, copy, paste, join, relisten, and redial; failures and two-seat capacity are visible; interactive playback, the raw UDP protocol, and the address-based CLI are removed while offline rendering and secure headless verification remain.
