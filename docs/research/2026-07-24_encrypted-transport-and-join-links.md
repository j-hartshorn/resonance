# Research: Encrypted transport and join-link boundaries

## Scope

This document compares two encrypted peer-transport shapes for Resonance as of 2026-07-24:

1. the existing custom UDP media protocol protected by a Noise handshake and Noise transport keys, using the current `snow` crate; and
2. WebRTC media transport using ICE, DTLS-SRTP, RTP/RTCP, and a current Rust sans-I/O implementation, principally `str0m`, with the `webrtc-rs/rtc` rewrite covered as a less mature alternative.

It covers security properties, authentication by the session secret, datagram and replay mechanics, reachability, manual signalling, encoded Opus integration, application-owned responsibilities, wire cost, current library maturity, impact on the existing code, and how each choice changes the boundary of the next join-link slice.

It distinguishes four behaviours that are easy to collapse under “join links”: an encrypted preconfigured pair, a secure direct-dial capability link, the manual paste-back fallback, and a complete member join into a multi-peer session.

It does not select the transport, design a final wire or link format, specify the TUI interaction, or design the later adaptive jitter buffer, mixer, or distributed seat-admission protocol. The earlier broad survey remains at [WebRTC as a transport, and its alternatives](2026-07-15_webrtc-transport.md); this document updates and narrows the parts relevant to the current decision.

Current library and API claims were checked against the crates.io index, resolved crate sources, upstream repositories, Context7 documentation, and primary protocol specifications on 2026-07-24. Firecrawl searches were attempted but could not run because the configured account had insufficient credits.

## Summary

- The two choices are not merely alternative encryption wrappers. Raw UDP plus Noise retains Resonance's protocol, liveness, packetisation, and socket ownership; WebRTC replaces that transport layer with ICE, DTLS-SRTP, RTP/RTCP, and transport-specific signalling.
- Both can authenticate a connection from the session secret carried in a join link. Noise can consume a key derived from that secret directly as a PSK. WebRTC requires the secret to authenticate the signalling object that carries the peer's DTLS certificate fingerprint; DTLS fingerprint verification alone authenticates only whatever signalling supplied the fingerprint.
- `snow` 0.10.0 has an explicit stateless transport mode for UDP, but it does not provide replay rejection, packet numbering, handshake retransmission, address validation, NAT traversal, congestion control, or liveness. Resonance owns each of those. The crate's README states that it has not received a formal audit.
- The current protocol's separate audio and ping sequence counters cannot both be used directly as Noise nonces: audio sequence 0 and ping sequence 0 would reuse a nonce under one directional key. A Noise transport needs one nonce space per direction and an authenticated replay policy.
- `str0m` 0.21.0 is a non-prerelease, sans-I/O crate that accepts and emits encoded Opus frames and implements ICE, DTLS-SRTP, RTP/RTCP, replay protection, reports, NACK, and transport-wide congestion feedback. Upstream committed a DTLS timeout fix on 2026-07-22 ([98d3b401](https://github.com/algesten/str0m/commit/98d3b401e4fada626122b9846a5b4f9dd1d5d741)). Its maintainers state that their production use heavily tests the SFU path and that peer-to-peer receives less testing.
- `webrtc-rs/rtc` 0.20.0-rc.4 is also sans-I/O and can carry encoded RTP, but it remains a release candidate. Upstream committed DTLS and ICE fixes immediately after that release on 2026-07-23/24 ([6326a9bd](https://github.com/webrtc-rs/rtc/commit/6326a9bd) and [a10cd2c1](https://github.com/webrtc-rs/rtc/commit/a10cd2c18f7c4e646e83f6f00b792ef38ac3cdb2)). The non-prerelease `webrtc` line reached 0.17.2 on 2026-07-20 but retains the async/callback architecture that motivated the rewrite.
- Neither Rust WebRTC stack supplies Resonance's Opus codec, adaptive audio playout buffer, Opus PLC/FEC policy, audio devices, AEC, spatial rendering, room membership, seats, or mix protection. `str0m` has a fixed RTP reorder/depacketisation buffer, not an adaptive audio playout buffer.
- A secure direct-dial capability link can form the boundary of the first product transport slice. Under WebRTC, even the direct path requires authenticated offer/answer, candidate, and fingerprint signalling in both directions. The full tiered join flow additionally contains paste-back UX, multi-member introduction, mesh formation, seat admission, the seventh-member cap, and minter-departure continuity.
- Documentation alone leaves two implementation risks unresolved: the amount of custom security-sensitive UDP state required around `snow`, and the real integration/latency cost of a Rust WebRTC stack on the current encoded-Opus path. Pairwise headless experiments can measure the basic path; multi-peer timer, CPU, fan-out, and starvation costs require a later N-peer measurement.

## Findings

### 1. Product constraints that load the decision

The product requires audio to be end-to-end encrypted, prefers direct peer-to-peer transport, accepts visible failure for unconnectable pairs, and treats the join link as the admission credential ([vision](../vision.md), pillars 4–5 and “Honest security posture”; [decisions](../decisions.md), decisions 1–4). The staged experiment moves from local perception to a live LAN and only then to real networks, so Internet NAT traversal is not required to prove the next perceptual rung ([vision](../vision.md), “The experiment”; [decisions](../decisions.md), decision 11).

The settled join behaviour contains several separate properties:

- a link carries the minting member's address candidates and a session secret;
- the joiner first attempts direct dial, then emits a manual paste-back blob if that fails;
- unconnectable pairs fail rather than relay;
- any connected member may mint a link;
- a link ceases to be useful when its minter leaves, while established peer connections continue; and
- possession of the link grants admission and authenticates E2EE ([decisions](../decisions.md), decisions 1–4).

The current binary does not implement those properties. Network mode requires exactly one `--peer` socket address, rejects a second peer argument, and has no credential or signalling input (`src/cli.rs:5`, `src/cli.rs:14`, `src/cli.rs:64`, `src/cli.rs:167`, `src/cli.rs:178`). Both TUI and headless startup pass that one address into one `NetworkHandle` (`src/main.rs:36`, `src/main.rs:72`, `src/main.rs:143`, `src/main.rs:165`).

The current implementation is deliberately a single preconfigured pair:

- one UDP socket is bound for the address family of the configured peer (`src/net/thread.rs:234`);
- datagrams from any source other than the configured address are ignored (`src/net/thread.rs:370-371`);
- one `Session`, decoder, resampler, pair of BRIR convolvers, and playout path represent the remote side (`src/net/thread.rs:480`, `src/net/thread.rs:516`);
- the TUI state and participant view contain one peer (`src/app.rs:55-61`, `src/ui/participants.rs:73-88`); and
- the current session state is unauthenticated epoch, freshness, liveness, and mute tracking (`src/net/session.rs:51-54`, `src/net/session.rs:93-110`).

`TODO.md` separately defers encryption/transport selection, address learning, full mesh, adaptive jitter, PLC/FEC, and real join-flow admission (`../../TODO.md:21-27`, `../../TODO.md:36`). Those are not one latent module waiting to be switched on.

### 2. The existing wire and audio boundaries

Protocol v3 has an 18-byte audio header containing version, type, epoch, and sequence, followed by one Opus packet. Pings contain the same epoch and their own sequence plus mute and seat state (`src/net/protocol.rs:1`, `src/net/protocol.rs:12`, `src/net/protocol.rs:26`, `src/net/protocol.rs:36`).

The send loop maintains independent audio and ping sequence counters (`src/net/thread.rs:361-362`). The receive session likewise tracks freshness independently by packet type (`src/net/session.rs:53-54`, `src/net/session.rs:125-139`). The process-start timestamp acts as an unauthenticated epoch and controls restarts and decoder resets (`src/net/thread.rs:250`, `src/net/thread.rs:334`, `src/net/session.rs:93-110`).

The codec boundary is already transport-friendly: capture becomes one canonical 48 kHz mono Opus frame every 10 ms, and ingress decodes opaque Opus bytes before resampling, BRIR convolution, and playout (`src/net/thread.rs:353-362`, `src/net/thread.rs:480-560`; [codec decision](../decisions.md), decision 15). A new transport can preserve `src/audio/codec.rs` and the downstream DSP even if it replaces `src/net/protocol.rs`.

### 3. Raw UDP plus Noise

#### 3.1 Current `snow` status and API

The crates.io index resolves [`snow` 0.10.0](https://crates.io/crates/snow/0.10.0), released on 2025-07-19 with Rust 1.85 as its declared minimum. The upstream default branch's latest commit observed during this research was dated 2026-03-25, while the repository itself had later non-default-branch activity. The latest published release remains 0.10.0. The [0.10.0 README](https://github.com/mcginty/snow/blob/v0.10.0/README.md) explicitly says the library has not received a formal audit.

The released API provides:

- a 32-byte PSK through [`Builder::psk`](https://docs.rs/snow/0.10.0/snow/struct.Builder.html#method.psk);
- conversion from a completed handshake to [`StatelessTransportState`](https://docs.rs/snow/0.10.0/snow/struct.HandshakeState.html#method.into_stateless_transport_mode); and
- stateless `write_message(nonce, ...)` and `read_message(nonce, ...)`, where the application supplies each `u64` nonce ([0.10.0 source](https://github.com/mcginty/snow/blob/v0.10.0/src/stateless_transportstate.rs#L56-L98)).

The stateless state does not advance a receive counter and does not remember a replay window. Calling `read_message` again with the same valid nonce and ciphertext decrypts it again. The Noise specification assigns duplicate rejection to the application for unordered transports ([Noise Protocol Framework §11.4](https://noiseprotocol.org/noise.html#out-of-order-transport-messages)).

The release also exposes directional rekey operations, but its API documentation assigns rekey synchronisation to the application ([0.10.0 source](https://github.com/mcginty/snow/blob/v0.10.0/src/stateless_transportstate.rs#L100-L146); [Noise §11.3](https://noiseprotocol.org/noise.html#rekey)). Rekeying does not itself supply room-secret rotation, membership revocation, or packet-generation negotiation.

The current upstream branch contains stateless methods accepting AEAD additional authenticated data, added after 0.10.0 in [commit 42a0b28](https://github.com/mcginty/snow/commit/42a0b284). They are not part of a published release as of this research date. Context7's current-main documentation includes those methods; the resolved 0.10.0 crate source does not. This distinction matters if a clear packet number or routing header is to be authenticated without duplicating it inside the ciphertext.

#### 3.2 Handshake and authentication shape

The Noise framework combines a handshake pattern, DH function, cipher, and hash into a named protocol. PSK modifiers mix a 32-byte pre-shared key into the chaining key and handshake hash ([Noise §9](https://noiseprotocol.org/noise.html#pre-shared-symmetric-keys)). A pattern containing ephemeral-ephemeral DH can derive fresh pairwise transport keys even when every room member starts from the same session credential.

A PSK-only identity model is consistent with Resonance's settled posture: the link proves capability possession, names remain self-asserted, and there is no durable account identity ([vision](../vision.md), “Honest security posture”; [decisions](../decisions.md), decision 4). It does not distinguish two people who both possess the same room secret. That is also true at the product level: a leaked link is handled by starting a new session.

A two-message PSK-modified Noise handshake can complete in one round trip. The application still has to define initiator/responder roles, retransmit lost handshake packets, expire half-open handshakes, limit resource use, and bind a completed handshake to a source address or connection identifier. None of those behaviours comes from `StatelessTransportState`.

#### 3.3 Nonces, replay, and the current protocol

Noise requires a `(key, nonce)` pair not to be reused for encryption ([Noise §4.2 and §11.4](https://noiseprotocol.org/noise.html)). The current separate sequence spaces would reuse nonce 0 for the first audio packet and nonce 0 for the first ping if either field were passed directly to one directional cipher (`src/net/thread.rs:361-362`). A Noise-protected transport therefore needs a transport packet number distinct from, or unified across, the current application packet types.

The receiver also needs an authenticated replay policy. The current `Session` accepts only a sequence greater than the last sequence of that type (`src/net/session.rs:125-139`). That rejects duplicates but also rejects reordered packets, and it operates after plaintext decoding. An encrypted UDP transport normally needs to authenticate first, then mark the nonce in a bounded replay window so modest reordering can be accepted without replaying old audio or refreshing liveness. The window size interacts with the later jitter/reordering policy.

The current timestamp epoch is not a cryptographic generation identifier (`src/net/thread.rs:334`). While connected, a greater epoch can reset receiver state; after a liveness timeout, the next structurally valid packet can be adopted regardless of epoch ordering (`src/net/session.rs:93-110`). Once authentication exists, restart authority can be tied to a newly completed authenticated handshake rather than an unauthenticated clock value.

#### 3.4 Packet visibility and overhead

ChaCha20-Poly1305 adds a 16-byte authentication tag. A stateless layout also needs a clear packet number so the receiver knows which nonce to pass to `snow`; a multi-peer socket commonly needs a clear connection identifier for demultiplexing. Those clear fields reveal transport metadata even if the existing version, type, epoch, mute, seat, and Opus payload move inside the ciphertext.

The earlier acceptance phrase “packet capture exposes no protocol metadata” is therefore too strong. Noise can hide Resonance's inner protocol fields, but cannot hide source/destination addresses, packet timing, packet size, or whatever nonce/connection fields are required outside the ciphertext. WebRTC likewise leaves some RTP transport metadata visible while encrypting media.

At 100 packets per second, a 16-byte Noise tag adds 12.8 kbit/s per stream before any clear nonce/connection header and before IP/UDP. The current Opus payload is small enough that either encrypted layout remains far below the 1,500-byte MTU ([codec decision](../decisions.md), decision 15).

#### 3.5 Responsibilities retained by Resonance

Noise supplies handshake transcript processing and AEAD keys. The application retains:

- handshake packet framing, role selection, loss/retry, timeout, and DoS bounds;
- one per-direction nonce space and receive replay window;
- connection-generation and restart semantics;
- authenticated source-address adoption and NAT rebinding;
- candidate gathering, candidate probing, and route selection;
- keepalive and NAT-binding refresh;
- liveness, mute, seats, admission, and all room control state;
- loss detection, adaptive jitter, PLC/FEC invocation, and clock-drift correction; and
- congestion behaviour and send-rate policy.

Several of those responsibilities already exist in primitive form in the current UDP code, but their unauthenticated assumptions change at the crypto boundary (`src/net/thread.rs:370-371`, `src/net/session.rs:51-110`).

### 4. WebRTC with DTLS-SRTP

#### 4.1 What the stack includes

WebRTC media transport combines ICE connectivity checks, a DTLS handshake, DTLS-derived SRTP keys, RTP media packets, and RTCP control/statistics. Signalling transport is outside the standard, so links and copy/paste blobs remain application-defined ([RFC 8445 §3](https://www.rfc-editor.org/rfc/rfc8445#section-3); [RFC 8829](https://www.rfc-editor.org/rfc/rfc8829)).

Host candidates are first-class ICE candidates and do not require STUN or TURN ([RFC 8445 §5.1.1.1](https://www.rfc-editor.org/rfc/rfc8445#section-5.1.1.1)). STUN-derived server-reflexive candidates, UPnP mappings, and relay candidates require additional gathering or infrastructure. ICE selects among supplied candidates and performs consent/connectivity checks; it cannot make two fundamentally unconnectable endpoints reachable without a relay, matching Resonance's accepted limitation.

DTLS-SRTP uses a self-signed peer certificate and verifies it against a fingerprint carried in signalling ([RFC 5763](https://www.rfc-editor.org/rfc/rfc5763); [RFC 5764](https://www.rfc-editor.org/rfc/rfc5764)). The fingerprint's authenticity is only as strong as the signalling channel that supplied it ([RFC 8827 §4.1](https://www.rfc-editor.org/rfc/rfc8827#section-4.1)). For Resonance, the session secret therefore authenticates the offer/answer and candidate material; DTLS then proves that the media endpoint owns the certificate named by that authenticated material.

SRTP provides media confidentiality, integrity, and replay protection. RTP/RTCP also supplies standard sequence/timestamp fields, reports, and feedback. It does not supply the application room model or the audio playout policy.

#### 4.2 `str0m` 0.21.0

The crates.io index resolves [`str0m` 0.21.0](https://crates.io/crates/str0m/0.21.0), a non-prerelease version published on 2026-06-27 with Rust 1.85. Upstream committed a DTLS timeout fix on 2026-07-22 ([98d3b401](https://github.com/algesten/str0m/commit/98d3b401e4fada626122b9846a5b4f9dd1d5d741)). Its architecture is sans-I/O: the caller supplies datagrams and time, and drains network transmits, events, and timeout requests ([str0m README, “Design”](https://github.com/algesten/str0m#design)).

Its run loop has a strict invariant: every mutation of an `Rtc` must be followed by draining `poll_output()` through `Output::Timeout` before the next mutation; upstream says violating this can leave the engine inconsistent ([str0m README lines 116–156](https://github.com/algesten/str0m/blob/98d3b401e4fada626122b9846a5b4f9dd1d5d741/README.md#L116-L156)). A Resonance network owner driving up to five peer connections would need per-connection timeout scheduling and to preserve this ordering while demultiplexing shared or per-candidate sockets. The model does not impose work on the audio callback, but it is more constrained than the current single blocking-socket loop.

`str0m` exposes host candidate construction and local/remote candidate insertion, but leaves network-interface enumeration, socket ownership, STUN-server requests used to gather server-reflexive candidates, and TURN requests to the application ([str0m README example and FAQ](https://github.com/algesten/str0m)). ICE connectivity, consent, and keepalive STUN traffic are stack-owned once candidates and datagrams are supplied. It can use SDP offer/answer or lower-level direct APIs. Its default configuration verifies the remote DTLS fingerprint (`str0m` 0.21.0 resolved source, `src/config.rs:164-181`, `src/config.rs:685-701`).

It supports DTLS 1.2 and 1.3 through `dimpl`; DTLS 1.2 is the default (`str0m` 0.21.0 resolved source, `src/config.rs:588-596`). The default crypto feature uses `str0m-aws-lc-rs`; alternative OpenSSL and Rust-crypto backends exist ([str0m 0.21.0 crate features](https://crates.io/crates/str0m/0.21.0)). `dimpl` is a separate sans-I/O DTLS 1.2/1.3 implementation, currently version 0.7.2 ([dimpl on crates.io](https://crates.io/crates/dimpl/0.7.2)).

The frame-level media API accepts encoded media bytes and emits complete encoded frames. Its Opus packetiser/depacketiser does not encode or decode PCM. It can alternatively expose RTP packets directly ([str0m README, “Media data”](https://github.com/algesten/str0m#media-data)). Resonance's reference Opus seam can remain on either side of this API.

The stack includes RTP/SRTP/SRTCP, replay protection, sender/receiver reports, NACK, transport-wide congestion control, bandwidth estimates, packetisation, and a fixed depacketisation/reordering buffer. Its own feature table explicitly marks adaptive jitter buffering, capture, encode/decode, render, TURN requests, and interface enumeration as absent ([str0m README FAQ](https://github.com/algesten/str0m#features)).

The maintainers state that their production use is a server SFU, that this path receives heavy testing, and that peer-to-peer works but receives less testing ([str0m README, “Project status”](https://github.com/algesten/str0m#project-status)). A WebRTC standard and a production-used library do not by themselves establish the reliability or latency of this specific six-peer P2P audio path.

#### 4.3 `webrtc-rs/rtc` and the stable `webrtc` line

The sans-I/O rewrite is published as [`rtc` 0.20.0-rc.4](https://crates.io/crates/rtc/0.20.0-rc.4), released on 2026-07-22. Its `RTCPeerConnection` accepts caller-driven network reads/writes/events/timers and exposes encoded RTP packets. Upstream committed a DTLS timeout fix on 2026-07-23 and an ICE candidate-base fix on 2026-07-24 ([6326a9bd](https://github.com/webrtc-rs/rtc/commit/6326a9bd) and [a10cd2c1](https://github.com/webrtc-rs/rtc/commit/a10cd2c18f7c4e646e83f6f00b792ef38ac3cdb2)).

The legacy async/callback [`webrtc` line reached non-prerelease version 0.17.2](https://github.com/webrtc-rs/webrtc/releases/tag/v0.17.2) on 2026-07-20. It is maintained for fixes while the 0.20 rewrite changes the architecture. The two lines therefore present different risks: callback/Tokio ownership on 0.17, or prerelease API and implementation churn on `rtc` 0.20.

The current `rtc` source supports SDP, ICE candidate events, DTLS-SRTP, and encoded RTP messages. Its DTLS record implementation accepts DTLS 1.0/1.2 record versions rather than DTLS 1.3 ([resolved source](https://github.com/webrtc-rs/rtc/blob/a10cd2c18f7c4e646e83f6f00b792ef38ac3cdb2/rtc-dtls/src/record_layer/record_layer_header.rs#L11-L28)). Source inspection also found a setting named `disable_certificate_fingerprint_verification` whose field and setter had no other references in the resolved crate ([setting source](https://github.com/webrtc-rs/rtc/blob/a10cd2c18f7c4e646e83f6f00b792ef38ac3cdb2/src/peer_connection/configuration/setting_engine.rs#L339-L339), [setter](https://github.com/webrtc-rs/rtc/blob/a10cd2c18f7c4e646e83f6f00b792ef38ac3cdb2/src/peer_connection/configuration/setting_engine.rs#L771-L776)). That is an API-maturity warning, not evidence that normal fingerprint verification is absent; normal setup creates a verification closure from the remote SDP fingerprint.

`str0m` is the non-prerelease sans-I/O implementation in this comparison. `rtc` is closer to the browser `RTCPeerConnection` model, but remains a release candidate.

#### 4.4 Responsibilities retained by Resonance

A WebRTC transport removes several custom wire responsibilities: DTLS handshake retransmission, SRTP key derivation, media replay protection, RTP sequencing, ICE connectivity checks, and RTCP statistics are stack-owned. Resonance still owns:

- generation, serialisation, bidirectional transport, authentication, versioning, expiry, retransmission, and replay handling of offers, answers, and candidate blobs;
- the binding between the session secret and the signalled DTLS fingerprint;
- local-interface and public/UPnP candidate gathering to the extent the chosen stack does not provide it;
- one peer-connection instance and media/control state per remote participant;
- the existing Opus codec and 48 kHz frame clock;
- adaptive playout, device-clock drift, PLC/FEC policy, and decoded-audio timing;
- seat claims/admission, mute state, participant announcements, and room membership;
- BRIR convolution, mixing, limiting, and output; and
- the manual paste-back UX and failure semantics.

The existing ping carries liveness, mute, and seat data. ICE consent/connection state can replace part of its liveness role, but mute and seat state still need an authenticated control path. A WebRTC implementation could use a data channel, an RTCP/application extension, or a separate authenticated signalling/control message. That choice is not settled by the media stack and changes the amount of SCTP or custom protocol machinery retained.

### 5. Direct comparison

| Concern | Raw UDP + Noise | WebRTC DTLS-SRTP |
|---|---|---|
| Existing code retained | Current UDP socket ownership, Opus datagram protocol, ping/control shape, and most session flow remain recognisable. Authentication changes restart, sequence, and source-address assumptions. | Existing codec/DSP/headless seams remain; current UDP framing, packet liveness, and much of `Session` are replaced by ICE/DTLS/SRTP/RTP/RTCP plus a control path. |
| Authentication root | A Noise PSK derived from the link/session secret participates directly in the handshake. | The link/session secret authenticates SDP/candidate/fingerprint signalling; DTLS verifies the certificate against that authenticated fingerprint. |
| Forward secrecy shape | An ephemeral-DH PSK pattern can produce fresh pairwise keys; later compromise of only the PSK does not reveal recorded sessions when ephemeral keys were fresh and erased. | DTLS with ephemeral key exchange produces per-connection keys; the exact negotiated properties depend on the implementation and cipher suite. |
| Replay protection | Application-owned nonce space and receive window. | SRTP stack-owned for media; signalling replay remains application-owned. |
| Handshake loss/retry | Application-owned. | DTLS/ICE stack-owned once signalling and sockets are supplied. |
| Candidate checks | Application-owned probing and selection. | ICE stack-owned; candidate gathering and signalling remain partly or wholly application-owned. |
| NAT/public reachability | No improvement by itself. Host/public/UPnP candidates and hole-punching have to be built. | Standard ICE checks over host/server-reflexive/relay candidates; without STUN/TURN or UPnP gathering, host-only reachability remains limited. |
| Encoded Opus | Current packet payload used directly. | Supported as encoded frame/RTP payload; current Opus codec remains. |
| RTP/RTCP statistics and feedback | Custom or absent. | Included. |
| Adaptive audio playout and PLC | Application-owned. | Application-owned in the current Rust stacks. |
| Congestion behaviour | Fixed-rate application sender; no standard controller. | RTP/RTCP feedback and congestion mechanisms exist, though encoder adaptation remains application-owned. |
| Wire overhead | Existing app header or a replacement clear nonce/connection header, plus 16-byte AEAD tag and IP/UDP. | IP/UDP + 12-byte minimum RTP header + 10- or 16-byte SRTP authentication/tag, plus extensions and RTCP. |
| Metadata visibility | Addresses, timing, sizes, and required clear nonce/connection fields remain visible. | Addresses, timing, sizes, and RTP transport header fields remain visible; media payload is encrypted. |
| Library maturity concern | `snow` 0.10.0 is non-prerelease and focused, but explicitly unaudited; released stateless AAD API lags current main. Considerable security-sensitive glue remains in application code. | `str0m` 0.21.0 is non-prerelease, but P2P is less tested than its SFU path and its DTLS stack is comparatively young. `rtc` is still an RC. |
| Browser interoperability | None. | Protocol-compatible in principle; not a current product requirement. |
| Fit with current LAN rung | Smallest change to the proven pairwise audio path. | Larger transport replacement, but exercises the connectivity/security stack intended for later real networks. |

#### Wire-cost scale

For a minimal IPv4 media packet:

- raw UDP + Noise has 28 bytes of IPv4/UDP, a clear transport header whose final size is unsettled, and a 16-byte AEAD tag;
- WebRTC has 28 bytes of IPv4/UDP, at least 12 bytes of RTP, and typically a 10-byte HMAC-SHA1-80 or 16-byte AEAD SRTP tag, before RTP header extensions.

At 100 packets per second, every 10 bytes per packet is 8 kbit/s per stream. With five outbound copies in a six-person mesh, the difference remains within the project's rough bandwidth envelope but is no longer negligible relative to a 40 kbit/s Opus payload ([codec decision](../decisions.md), decision 15). Both fit comfortably within a normal MTU.

### 6. What “add join links” can mean

The settled decisions describe a complete user journey, but that journey can be widened vertically in four independently observable steps.

#### 6.1 Encrypted preconfigured pair

Two instances still receive explicit addresses and an out-of-band secret. They authenticate, exchange encrypted Opus and control state, and reject a wrong secret.

This proves the encrypted media path but does not deliver a product join flow. Under raw UDP plus Noise it is representative of the eventual pair channel. Under WebRTC it requires some test-only or manually supplied signalling, so it is closer to an integration spike than a finished user path.

Observable checks include the existing two-process tone/spatial/mute E2E, wrong-secret rejection before connection announcement, tamper and replay rejection, and capture inspection showing no plaintext Opus or inner control fields.

#### 6.2 Secure direct-dial capability link

One instance generates a secret and candidate set and emits a copyable capability. A second instance consumes that capability, proves possession of the session credential, and establishes the pair connection. A room-wide credential does not prove which named member is at the endpoint.

This is the narrow join-link behaviour directly coupled to encryption. It adds:

- cryptographically strong secret generation;
- a versioned, bounded, secret-safe link format;
- candidate enumeration and serialisation;
- a creator/listener and joiner role at startup;
- authenticated source-address adoption;
- authentication-before-announcement; and
- the `link_minted` event and bad-link rejection tests anticipated by the testing design (`../testing.md:16-17`, `../testing.md:40`).

Under Noise, the link can carry candidates plus material from which the pair PSK is derived. The Noise response returns over the candidate path as part of the handshake. Under WebRTC, the link can carry the minter's offer, candidates, and fingerprint, but the joiner's authenticated answer, fingerprint, ICE credentials, and candidates still need a return signalling path before DTLS can connect. That return path needs bounds, replay handling, retransmission, and authentication independently of WebRTC media.

The exact link payload differs by transport: Noise needs candidate and handshake bootstrap material, while WebRTC needs offer/answer, fingerprint, ICE credential, and candidate material. A transport-independent envelope could version an opaque payload, but the current design has only one concrete format at a time.

#### 6.3 Tiered two-peer join with paste-back

This adds the fallback in decision 1: when direct dial fails, the joiner emits a blob containing its side's candidates/signalling state; an existing member consumes it and completes direct connectivity or reports visible failure.

This adds another authenticated format, copy/paste UX, candidate-gather timing, retries and deadlines, and a deterministic topology test. It still does not admit a third member or prove any-member minting. Manual signalling cannot overcome a pair for which no direct route exists ([decisions](../decisions.md), decision 2).

WebRTC's offer/answer and ICE candidate exchange naturally occupy this blob, though trickle timing must be collapsed into a copyable flow. Raw UDP needs an application-defined candidate/handshake exchange and simultaneous probing policy.

#### 6.4 Complete member join into a mesh

The complete interpretation of decisions 1, 3, and 4 requires more than link parsing:

- a session roster and authenticated membership protocol;
- per-peer transport, decoder, spatialiser, liveness, mute, and event state;
- introduction of a new member to every existing member for full mesh;
- one mixed output containing every other participant;
- free-seat selection, sticky vacancies, concurrent-join resolution, denial/retry, and the seventh-member cap;
- links minted by any member without creating a durable host; and
- established peers continuing when the link minter leaves.

The current one-peer `NetworkHandle`, `Ingress`, app state, UI row, and headless lifecycle all have to widen for that behaviour (`src/net/thread.rs:121`, `src/net/thread.rs:480`, `src/app.rs:55-61`, `src/ui/participants.rs:73-88`). `TODO.md` already records full mesh and real admission as separate deferrals (`../../TODO.md:27`, `../../TODO.md:36`).

This is a session/mesh slice, not a small addition to packet encryption.

### 7. Encryption-only and link-inclusive boundaries

An encryption-only boundary isolates failures in handshake, nonce, replay, or DTLS/SRTP integration from failures in candidate gathering and link parsing. That separation is especially direct for raw UDP plus Noise because a PSK can be supplied beside the existing `--peer` address.

It also creates a temporary secret-distribution CLI and does not test the product claim that possession of the link both admits and authenticates the connection. For WebRTC, an encryption-only boundary still needs test-only or manually supplied bidirectional signalling because ICE, SDP, and fingerprint authentication are transport inputs.

A secure direct-dial capability link combines credential distribution, initial candidates, and transport bootstrap. The full tiered/session join flow additionally combines candidate fallback, mesh/session membership, admission, and seat allocation. These are distinct possible slice boundaries rather than one indivisible “join links” feature.

### 8. Decision-relevant unknowns and executable evidence

Primary documentation establishes feature boundaries but does not establish integration effort, call-setup latency, loss behaviour, or stability in Resonance. The existing headless source/sink/event seams can answer those questions with two narrow experiments without changing the audio oracle ([testing approach](../testing.md), layers 1–3).

A raw UDP plus Noise experiment can measure:

- one-RTT PSK handshake over a lossy UDP harness;
- retransmission and duplicate-handshake behaviour;
- one unified transport packet number and bounded replay window;
- authenticated source-port learning;
- wrong-secret, tamper, replay, and restart rejection;
- datagram size and added CPU/latency; and
- how much of the current `Session` can remain without retaining unauthenticated restart assumptions.

A `str0m` experiment can measure:

- host-candidate ICE plus authenticated offer/answer on loopback and LAN;
- feeding the current 10 ms encoded Opus frame into the frame API and receiving it before the existing decoder;
- connection setup time and steady-state packet/RTCP overhead;
- fingerprint mismatch and tampered-signalling rejection;
- mute/seat control over the smallest viable authenticated control path;
- restart and connection-loss behaviour; and
- the amount of current network/session code replaced versus retained.

The pairwise experiments need the same outside acceptance oracle: two real headless processes exchange the current tones through Opus and spatial rendering; no unauthenticated peer is announced or rendered; packets remain within MTU; and the existing realtime E2E remains stable.

A transport decision for the six-person target also has a separate scale unknown. An N-peer experiment needs to measure five simultaneous connection engines per participant, timer/poll scheduling, aggregate packet fan-out, CPU and memory, and whether media processing starves under the resulting load. The existing containerised-network research already scopes a multi-peer headless harness for that evidence ([containerised multi-peer testing](2026-07-20_containerised-network-testing.md)).

## Conventions & notable decisions

- The project grows through externally demonstrable vertical slices rather than technical layers (`../../AGENTS.md`, “Tracer bullets, not layers”). A crypto primitive or link codec alone is not a finished slice.
- Existing audio and headless seams are concrete rather than trait-heavy. A transport spike can feed encoded Opus into the existing ingress path without introducing a general networking abstraction prematurely (`../testing.md`, “The three seams”).
- The current unencrypted transport is a recorded exception, not a settled architecture. Its protocol and tests are evidence for behaviour, but unauthenticated epoch and source-address assumptions are not security requirements ([loopback peer audio spec](../2026-07-15_loopback-peer-audio/spec.md), non-goals and transport decisions).
- The link is a capability rather than an identity proof. Either transport needs authentication-before-announcement, but neither needs account identity or durable user keys under the current security posture ([vision](../vision.md), “Honest security posture”).
- A session secret used for multiple purposes needs labelled key derivation so signalling authentication and pairwise transport keys are separate cryptographic contexts. The final derivation and rotation scheme remains part of transport/link design rather than this fact-finding document.

## Key references

- `src/net/protocol.rs:1-89` — current protocol-v3 header, separate audio/ping forms, and Opus payload boundary.
- `src/net/thread.rs:121-312` — one-peer handle, socket creation, and one ingress pipeline.
- `src/net/thread.rs:334-471` — timestamp epoch, independent sequence counters, exact source-address filtering, and UDP send loop.
- `src/net/thread.rs:480-810` — session admission, Opus decode, reset, seat binding, and spatial playout path.
- `src/net/session.rs:51-180` — current unauthenticated epoch, sequence, liveness, restart, and mute state machine.
- `src/cli.rs:5-214` — current symmetric single-peer CLI and launch model.
- [Settled decisions](../decisions.md) — tiered joining, accepted connection failures, member-minted links, capability authentication, and six-seat mesh.
- [Vision](../vision.md) — E2EE, ephemeral links, staged experiment, and honest security posture.
- [Testing approach](../testing.md) — headless process E2E, future link events, session simulation, and degraded-network layers.
- [Earlier transport survey](2026-07-15_webrtc-transport.md) — broader WebRTC, QUIC, Noise, and Rust ecosystem context.
- [Noise Protocol Framework](https://noiseprotocol.org/noise.html) — handshake patterns, PSKs, nonces, replay responsibility, and rekey semantics.
- [`snow` 0.10.0](https://crates.io/crates/snow/0.10.0) and [release source](https://github.com/mcginty/snow/tree/v0.10.0) — published Noise API and audit warning.
- [`snow` stateless AAD commit](https://github.com/mcginty/snow/commit/42a0b284) — current-main API not present in 0.10.0.
- [RFC 8445](https://www.rfc-editor.org/rfc/rfc8445) — ICE candidate and connectivity-check model.
- [RFC 5763](https://www.rfc-editor.org/rfc/rfc5763), [RFC 5764](https://www.rfc-editor.org/rfc/rfc5764), and [RFC 8827](https://www.rfc-editor.org/rfc/rfc8827) — DTLS-SRTP keying and signalling-authentication boundary.
- [`str0m` 0.21.0](https://crates.io/crates/str0m/0.21.0) and [upstream README](https://github.com/algesten/str0m) — current sans-I/O API, feature boundaries, and P2P testing posture.
- [`dimpl` 0.7.2](https://crates.io/crates/dimpl/0.7.2) — DTLS implementation used by current `str0m`.
- [`rtc` 0.20.0-rc.4](https://crates.io/crates/rtc/0.20.0-rc.4) and [webrtc-rs releases](https://github.com/webrtc-rs/webrtc/releases) — current rewrite and stable-line status.
