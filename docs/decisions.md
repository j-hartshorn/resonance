# Resonance - Settled Decisions

Decisions from the vision grilling sessions, with rationale. High-level; architecture comes later.

## 1. Joining is tiered: direct dial, then manual paste-back

The temporary link carries the minting peer's address candidates. The joiner dials directly, which works when networks allow (public IP, UPnP, friendly NATs). When it fails, the fallback is manual: the joiner's client emits a blob, a session member pastes it in, the connection completes. Zero infrastructure; friction only appears on unfriendly networks.

## 2. Unconnectable pairs are an accepted limitation

Some pairs (CGNAT↔CGNAT, blocked UDP, corporate firewalls) cannot form a direct route, and manual signalling cannot fix that. No relaying for now - not via peers, not via servers. The pair fails visibly. An E2EE-compatible relay (TURN-style) is the named future improvement if this bites in practice. Note: P2P and E2EE are independent properties - a future relay does not weaken the encryption story.

## 3. Any member can mint a link; no rendezvous migration

"Host" just means "whichever peer's link you used". A link dies when its minter leaves; existing participants are unaffected (connections are direct), and anyone present can mint a fresh link. True link persistence requires DHT-based session naming - deferred (see 10).

## 4. The link is the credential

It contains the session secret; possession admits you and the E2EE is authenticated against it. Every connection is announced in the TUI. Names are self-asserted - no identity verification. No removal mechanism; ejecting someone means rotating to a new session. Peers see each other's network addresses - inherent to P2P, stated plainly.

## 5. Six sticky hexagon seats

Six fixed positions around a virtual hexagon, facing inward. A participant claims a seat on join and keeps it for the session; leavers vacate, joiners fill gaps. No automatic re-spacing, ever - stable perceived location beats geometric neatness. Relative geometry is consistent across all listeners (A hears B left ⇒ B hears A right). The six-seat hexagon makes the group-size cap structural. Bandwidth check: the settled codec (decision 15) puts ~77 kbps of datagrams on the wire per stream at 10 ms framing, so five peers ≈ 0.4 Mbps upload - comfortable.

## 6. Headphones-first; no AEC in the default path

Headphones usually make the echo path negligible, so echo cancellation - the most fidelity-destructive stage in ordinary VoIP - is omitted by default. AEC ships as a per-user toggle applied to that user's own capture. Automatic echo detection (prompting the offender, not the victims) is deferred to post-proof.

## 7. Polish, not transformation

Default mic pipeline: light noise suppression and gentle compression - enough to even out microphone and environment differences, never enough to reshape a voice. Heavier processing is per-user opt-in. Nothing ever gates or ducks. At the receiving end, the mix is protected by loudness calibration, headroom, and transparent limiting (five uncorrelated voices sum ~7 dB hotter than one).

## 8. Shared system audio: deferred, design retained

Post-proof nice-to-have, first in the Later queue. When built: a separate hi-fi stereo stream rendered as an ambient backdrop - never spatialised, never through the voice pipeline - with a per-listener fader. Deferred because macOS system-capture (permissions, excluding our own output, feedback risk) teaches us nothing about the hypothesis.

## 9. Serverless is a strong preference, not dogma

The main goal is the multiplexed high-quality conversation. No managed servers is secondary - kept because it looks achievable and is part of what makes the project interesting, relaxed if it demonstrably blocks real users. Escape hatch: an E2EE-compatible relay.

## 10. Persistent rooms: later, via DHT session naming

Members republish the room key to a public DHT so a stable link resolves to whoever is present. Honest scope: the DHT provides discovery only - not reachability (NAT still applies), not identity, not empty-room persistence, not membership management. Accepts a public-infrastructure dependency and privacy-hardening work on announcements. No half-measures before it.

## 11. The experiment is a toggle plus a checklist

A centred non-spatial rendering mode on the identical pipeline isolates spatial placement as the only variable and neutralises novelty effects. Deliberate observations during real calls: speaker identification without looking, followability through overlap, measured mouth-to-ear latency, comparative fatigue. Staged path: perceptual test (local) → live LAN sessions → real networks. The audio experiment is never gated on the networking system. Escalate to a formal counterbalanced protocol only if results are promising but ambiguous.

## 12. Seats are join-order ordinals on fixed hexagon vertices

Seat numbers 0-5 are claimed in join order and bind to fixed vertices via the table [0, 3, 5, 2, 4, 1], so from seat 0's perspective: seat 1 sits opposite (0°), 2 hard left (L60°), 3 forward right (R30°), 4 forward left (L30°), 5 adjacent right (R60°). The relative azimuth any listener hears derives from the vertex difference, so the consistency guarantee of decision 5 (A hears B left ⇒ B hears A right) is a property of the geometry, not a convention, and every distinct pair lands on one of the five measured BRIRs.

That six-seat geometry remains the settled model for a future group session. The current direct-link implementation admits exactly two people and assigns seats by authenticated capability role: the minter is seat 0 and the joiner is seat 1. Initial seat state crosses the authenticated reliable control channel before secure readiness. Admission reserves the one joiner vacancy during setup, reopens it after a failed attempt, and reports the room as full after secure readiness. Group join-order assignment, vacancies, and the six-person cap remain deferred with the mesh.

## 13. Audience is concentric

Me → technically comfortable friends and teammates → maybe wider post-proof. "Remote teams" in general is not a current claim; the operating envelope (terminal app, wired headphones, capability links, tolerance for connection failure) is stated rather than hidden.

## 14. Interface and platform

TUI only - the terminal app is the product. macOS first, Rust, cross-platform aspiration that we don't block on.

## 15. Voice crosses the wire as Opus on a canonical 48 kHz clock

Peer audio is Opus - mono, fullband, VOIP mode, 40 kbps, one 10 ms frame per RTP packet over authenticated DTLS-SRTP. The sender resamples capture to 48 kHz before encoding, RTP time advances by 480 samples per frame, and the receiver derives frame length from the decoder, making a later 20 ms flip a sender-side tuning change. The implementation is reference libopus 1.6.1 via `opusic-c` - the pure-Rust `opus-rs` port was chosen first and rejected when the RFC 8251 conformance gate showed its decoder non-conformant (state corruption at mode/duration switches), which is exactly the failure class the gate was built to catch; the first C build dependency (cmake) was accepted in exchange for a reference-exact codec. The gate itself was retired once the decoder became the reference implementation. Bitrate and complexity are tuning constants; in-band FEC stays off because concealment covers ordinary loss.

## 16. The output device sets the pace, and one buffer decides what it hears

Received packets wait undecoded in `src/net/jitter.rs` until the output device needs sound. That one place orders them, invents a frame when one is missing (Opus concealment, fading to silence after 100 ms), waits longer when packets arrive too late, and takes delay away when there is some to spare. Decoding on arrival was rejected because by then the delay is already baked into rendered audio and a late packet can only be thrown away.

Delay grows at once and shrinks carefully. A late packet adds just enough to have caught it. Delay is removed only after every packet for five seconds arrived at least 15 ms early, a pitch period at a time, so nobody hears a skip. Beyond about 200 ms, old audio is dropped, because in conversation a gap is better than a lag. With 5% loss and 40 ± 15 ms delay, damaged 200 ms speech segments fell from 99% to 9%, and a good network gained no delay.
