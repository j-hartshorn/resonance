# Research: WebRTC as a transport, and its alternatives

All web claims verified live on 2026-07-15 (crates.io API, GitHub API, primary repos/specs). Claims that could not be verified against a primary source are marked UNVERIFIED.

## Scope

What the WebRTC stack actually is layer by layer, what the Rust implementations provide and omit as of mid-2026, how it fits Resonance's constraints (6-peer full mesh, E2EE authenticated by the join link, manual signalling, no managed servers, hi-fi Opus, low latency - [vision.md](../vision.md) pillars, [decisions.md](../decisions.md) §1, §4, §5), and a briefer survey of the alternative routes: raw UDP + Opus + Noise, QUIC via quinn, MoQ, iroh, libp2p. Covers Opus codec options in Rust. Does not cover: audio processing (AEC is settled via `sonora`, decisions.md §6), the joining/discovery flow itself, or jitter-buffer design (a build-it topic for a later doc regardless of transport).

## Summary

- WebRTC is separable layers: ICE, DTLS, SRTP, RTP/RTCP, SDP offer-answer. STUN/TURN are optional (host-candidate-only ICE is first-class); signalling transport is explicitly out of scope in the standard, so manual copy-paste/link-carried blobs are a normal pattern - Resonance's tiered joining (decisions.md §1) is literally manual signalling.
- Jitter buffer, codecs, packet-loss concealment, and audio processing are **not part of the WebRTC standard** and are absent from both major Rust implementations. Whatever transport is chosen, the playout/jitter/PLC layer and Opus integration get built in-app.
- Rust WebRTC in mid-2026: `webrtc` (webrtc-rs) has a feature-frozen stable line (0.17.1) and a not-yet-GA sans-IO rewrite (0.20.0-rc.3); DTLS 1.2 only. `str0m` (0.21.0) is markedly more active (~5x the PR throughput), sans-IO, DTLS 1.3 capable - but its maintainers state the P2P path is less battle-tested than the SFU path they run in production. libwebrtc bindings (LiveKit) mean prebuilt Google binaries and a LiveKit-shaped API.
- WebRTC's E2EE story fits the vision: a 6-peer mesh is 15 pairwise DTLS-SRTP sessions, end-to-end by construction; authentication rests entirely on verifying self-signed cert fingerprints out-of-band, which is exactly the job the join-link secret would do. A 2026 USENIX paper found this fingerprint check misimplemented in 19 of 33 surveyed stacks - it is the load-bearing step.
- The DIY route (UDP datagrams + Opus + Noise via `snow`) is what comparable projects actually do (Mumble's protocol, the Rift mesh project); `snow` 0.10.0 is alive, has a PSK mode that maps directly onto the link-as-credential design, and a stateless mode built for lossy transports. The cost is hand-building sequence/replay/keepalive logic that WebRTC's RTP/SRTP layers standardise.
- QUIC datagrams (quinn 0.11.11, RFC 9221) are unreliable but ride the connection's congestion controller - a fixed-rate voice sender can be throttled in a way raw UDP never is. iroh (1.0.2) can run relay-free for direct/LAN/manually-exchanged addresses but loses hole-punch coordination without a common relay. MoQ is pub/sub/relay-shaped, not mesh-voice-shaped, today.
- Per-packet overhead is similar across routes: ~50 bytes for IPv4+UDP+RTP+SRTP; QUIC's is variable and in the same ballpark; a Mumble-style custom header is smaller (~1 byte + varint seq + 4-byte crypto prefix over UDP/IP).

## Findings

### 1. What WebRTC actually is

Independently-specified layers; the browser JS API is not part of the wire protocol:

| Layer | Spec | Mandatory? | Notes |
|---|---|---|---|
| SDP offer-answer | RFC 8829 (JSEP) | Shape yes, transport no | How SDP is *produced*; carrying it (WebSocket, copy-paste, link blob) is explicitly out of scope. webrtc-rs ships copy-paste `trickle-ice` examples; str0m's README calls the exchange "outside the scope of this library" |
| ICE | [RFC 8445](https://datatracker.ietf.org/doc/html/rfc8445) | Yes | Host candidates (plain local addresses) are a first-class candidate type; **STUN/TURN are only needed for reflexive/relay candidates**. LAN/loopback works with zero servers |
| DTLS | RFC 6347 (1.2) / RFC 9147 (1.3) | Yes | Keys the SRTP session per RFC 5763. Handshake ≈ 3 RTTs for DTLS 1.2 with cookie exchange, additive after ICE nomination; DTLS 1.3 reduces this |
| SRTP | [RFC 3711](https://datatracker.ietf.org/doc/html/rfc3711) | Yes | Encrypts RTP payload in place + 10-byte auth tag (default HMAC-SHA1-80) |
| RTP/RTCP | [RFC 3550](https://datatracker.ietf.org/doc/html/rfc3550) | Yes | 12-byte minimum RTP header; RTCP feedback budgeted at 5% of session bandwidth |
| Jitter buffer, codecs, PLC, APM | — | **No** | libwebrtc implementation details (NetEQ, APM), not IETF-mandated; absent from Rust stacks |

**Peer authentication.** Each peer generates a self-signed cert; its SHA-256 fingerprint travels in the SDP `a=fingerprint` attribute ([RFC 8122](https://datatracker.ietf.org/doc/html/rfc8122)). The DTLS handshake checks the presented cert against that fingerprint - nothing more. The whole security model therefore inherits the trustworthiness of the channel that carried the fingerprint ([RFC 8827](https://datatracker.ietf.org/doc/html/rfc8827)). A 2026 USENIX Security paper ([Bach et al., "Analyzing the WebRTC Ecosystem and Breaking Authentication in DTLS-SRTP"](https://www.usenix.org/system/files/conference/usenixsecurity26/sec26_prepub_bach.pdf)) found DTLS-layer authentication bypasses in 19 of 33 surveyed media-server implementations, 9 exploitable to intercept live media - evidence that the fingerprint check is both the crux and easy to get wrong. Fingerprints can be pinned/verified fully out-of-band; for Resonance the join-link secret would authenticate the fingerprint-carrying blobs (e.g. MAC them with a key derived from the link secret), which is the standard mitigation shape the paper cites.

**Mesh E2EE.** Six peers = C(6,2) = 15 pairwise DTLS-SRTP sessions, no intermediary terminating media - end-to-end encrypted by construction, matching the vision's pillar 4. The E2E property is exactly as strong as the fingerprint authentication above.

### 2. Rust WebRTC implementations (verified 2026-07-15)

**`webrtc` (webrtc-rs).** Stable line 0.17.1 (2026-02-06), explicitly feature-frozen ("receives bug fixes only"); an in-progress sans-IO rewrite ([webrtc-rs/rtc](https://github.com/webrtc-rs/rtc)) is at 0.20.0-rc.3 (2026-07-13), not GA, runtime-agnostic via a Quinn-style trait. The maintainers' own stated reasons for the rewrite: "callback hell and Arc explosion, resource leaks in callbacks, tight Tokio coupling". ~42 merged PRs in the trailing 12 months. Includes the full transport stack (ICE, DTLS, SRTP, RTP/RTCP, SCTP, SDP, interceptors for NACK/TWCC). **DTLS 1.2 only** (no 1.3 handshake messages in the tree). No jitter buffer (grep-confirmed), no Opus codec (the `codec/opus` module is RTP payloading only - bytes pass through), no APM, no bandwidth estimation found (UNVERIFIED as exhaustively absent). Sponsors include Recall.ai and Stream.

**`str0m`.** 0.21.0 (2026-06-27), ~monthly releases, ~208 merged PRs in the trailing 12 months. Sans-IO throughout: the caller owns sockets, timers, and threading; the `Rtc` engine consumes `Input` and emits `Transmit`/`Event`/`Timeout`. Includes the ICE agent logic (candidate-pair nomination) but not gathering - the caller enumerates interfaces and supplies `Candidate`s; STUN/TURN client work is likewise the caller's. DTLS 1.2/**1.3** via its own sans-IO implementation ([`dimpl`](https://crates.io/crates/dimpl) 0.7.2, 2026-07-11), pluggable crypto backends. Internally avoids `Arc`/`Mutex`/callbacks by design (documented intent; no independent per-packet benchmarks exist - UNVERIFIED as measured numbers). Treats media as opaque encoded frames - no jitter buffer, no codecs. Built and run in production by Lookback **as an SFU**; the README states P2P "has received less testing". Real third-party user: BitWHIP.

**libwebrtc bindings (LiveKit `webrtc-sys` 0.3.38 / `libwebrtc` 0.3.41).** cxx-based bindings that download prebuilt libwebrtc archives from LiveKit's releases; per-platform rustflags overrides required; binary size UNVERIFIED but libwebrtc statically links BoringSSL/libvpx/libaom upstream. The APM is exposed with individual bool toggles (`create_apm(echo, gain, high_pass, ns)`), but whether the standard PeerConnection audio path can run APM-free without bypassing the media engine is UNVERIFIED. Centre of gravity is a LiveKit-server client SDK, not a bare mesh peer library.

**Others.** `mediasoup` 0.22.11 is healthy but SFU-architecture. Assorted small RTP/SIP crates exist (0.1-0.3, unvetted).

### 3. What no Rust WebRTC stack provides

Confirmed absent from both webrtc-rs and str0m; must be built or sourced regardless:

- **Adaptive jitter buffer** - a standalone [`neteq`](https://crates.io/crates/neteq) crate exists (0.9.0, 2026-06-30, from videocall-rs), itself evidence of the gap.
- **PLC** - comes from the Opus decoder (RFC 6716 §4.4 - decoder-side concealment plus optional in-band FEC), but detecting the loss and invoking it is the receiver's job.
- **Audio device IO** - out of scope for both; Resonance already owns this via cpal (`src/audio/capture.rs`, `src/audio/playback.rs`).
- **Encoder bitrate adaptation** - str0m emits a bandwidth estimate but doesn't hold the encoder; webrtc-rs has none found.

### 4. Opus in Rust

- **`opus`** (SpaceManiac) 0.3.1 - libopus FFI, the mainstream option. Verified from source: `Bandwidth::Fullband`, `Channels::Stereo`, in-band FEC controls with `decode(fec: bool)`, DTX controls, `Application::Audio`. Feature-complete for the vision's needs; the risk is maintenance cadence (3.5-year gap before the 2026-01 release; underlying `audiopus_sys` untouched since 2021).
- **Pure-Rust newcomers**, nearly all created in the ~5 months before this doc: [restsend `opus-rs`](https://github.com/restsend/opus-rs) 0.1.23 (encode+decode, ported from libopus 1.6, self-claimed production-ready with benchmarks at rough parity with C; repo 4.5 months old, 32 stars - adoption UNVERIFIED), `opus-decoder` (decode-only), several others explicitly early-stage. A fast-moving space; none has independent adoption evidence yet.

### 5. Alternative: raw UDP + Opus + Noise

The Mumble-shaped route. What must be hand-built on top of UDP: sequence numbers/timestamps, dedup/reordering, loss detection and playout deadlines, jitter buffer, PLC invocation, keepalive/NAT-binding refresh (RFC 4787 §4.3 - outbound traffic keeps mappings alive), key establishment, replay protection.

**Crypto layer.** [`snow`](https://crates.io/crates/snow) 0.10.0 (2025-07-19, commits through July 2026) is the live Noise implementation; rust-libp2p uses it for its handshake. Two API shapes matter here: `Builder::psk` (32-byte pre-shared key patterns - a direct fit for the link-as-credential design, decisions.md §4) and `StatelessTransportState` (caller supplies the nonce per packet - built for lossy transports; the packet carries the sequence, the app owns replay policy). Other options are stale (`snowstorm` 2022, `sodiumoxide` archived) or heavier (OpenSSL DTLS via the `openssl` crate).

**Prior art, Mumble.** Client-server, not P2P, but its UDP voice framing is the canonical small-header design: 1-byte type/target header, varint sequence number, one Opus frame per packet (varint length, `0x2000` terminator bit), ≤1020-byte packets, OCB-AES128 with a 4-byte wire prefix, timestamped UDP pings with automatic TCP-tunnel fallback ([voice protocol doc](https://github.com/mumble-voip/mumble/blob/master/docs/dev/network-protocol/voice_data.md)). A newer protobuf UDP path (`MumbleUDP.Audio`) carries session, frame number, Opus bytes, end-of-transmission flag.

**Prior art, Rift.** [infinityabundance/riftd](https://github.com/infinityabundance/riftd) (0.1.x, pushed May 2026) is the closest public Rust match to Resonance's shape: tokio UDP mesh, Opus via the `opus` crate, `Noise_XX_25519_ChaChaPoly_BLAKE2s` link sessions, STUN + hole punching + optional TURN/peer relays, explicit sequence numbers, dup/old-packet rejection, jitter/loss stats, `--no-internet` LAN mode. Early-stage; completeness of its playout/PLC path UNVERIFIED.

### 6. Alternative: QUIC (quinn), MoQ, iroh, libp2p

**quinn** 0.11.11, active. QUIC unreliable datagrams (RFC 9221) exist and are exposed (`send_datagram`/`read_datagram`/`max_datagram_size`). Two facts distinguish them from raw UDP: datagrams ride the QUIC connection's **congestion controller** (RFC 9221 §5.4 - a datagram may be held until the controller permits sending; a fixed-rate voice stream can be throttled), and overhead is variable (short header, connection ID, packet number, frame type/length, packet protection) rather than a fixed constant. Handshake is TLS 1.3; the documented P2P pattern is self-signed certs with a custom verifier; using a room PSK directly as the TLS credential through quinn/rustls is UNVERIFIED without integration work. Application-level checks after the handshake (or a Noise layer inside) are the plain alternatives.

**MoQ** (draft-ietf-moq-transport-19, expires 2027-01): pub/sub tracks with first-class relays; the main Rust implementation ([moq-dev/moq](https://github.com/moq-dev/moq)) is scale/fan-out/CDN-oriented, its `moq-lite` protocol currently doesn't use QUIC datagrams, and no six-peer mesh voice deployment was found (UNVERIFIED that one exists).

**iroh** 1.0.2 (2026-07-06): public-key endpoint identity as the TLS identity, QUIC-based (its own `noq` stack, not quinn), hole punching **requires a common relay server** for coordination; n0 runs three public relays. `RelayMode::Disabled` gives a direct-only mode covering loopback, LAN, public addresses, and manually exchanged candidates - losing relay-assisted rendezvous, hole-punch coordination, and relayed fallback. Identity is per-endpoint keys, not a room secret; a join-link design would sit on top as an application-level admission check. No known voice projects on iroh beyond MoQ's iroh connection mode. No published hole-punch success rate (UNVERIFIED).

**libp2p** 0.56.0: identity, discovery (Kademlia, mDNS, rendezvous), relays, DCUtR hole punching, Noise handshake (via snow), QUIC transport - but the QUIC transport exposes muxed streams, with no application datagram API in the inspected module (UNVERIFIED whether one exists elsewhere). No media layer. Its centre of gravity is protocol-multiplexed data networks, not latency-critical media.

**Other prior art.** Rust Mumble crates (`mumble-protocol`, `mum`) follow Mumble's server model. `sebpuetz/voices`: Opus + xsalsa20poly1305, server-distributed. Veilid: general P2P data routing, not a voice protocol.

### 7. Overhead comparison (per media packet)

| Route | Non-payload bytes (IPv4) | Notes |
|---|---|---|
| RTP+SRTP over UDP | ~50 (20 IP + 8 UDP + 12 RTP + 10 SRTP tag) | Before RTP header extensions; RTCP adds ~5% of bandwidth |
| Mumble-style custom | ~33-40 (20 IP + 8 UDP + 1 hdr + varint seq + 4 crypto) | Legacy framing; exact size varies with varints |
| QUIC datagram | variable, same ballpark | Short header + conn ID + packet number + frame type/len + AEAD tag; path-MTU dependent |

At the vision's ~128 kbps per stream (20 ms frames = 50 pkt/s, ~320-byte payloads), 50 bytes/packet ≈ 20 kbps extra per stream - material but not decisive on any route.

## Key references

- [vision.md](../vision.md) - pillars 2, 4, 6; operating envelope; staged path.
- [decisions.md](../decisions.md) - §1 manual signalling, §4 link-as-credential, §5 mesh maths, §9 serverless preference.
- [testing.md](../testing.md) - layer 2 already anticipates multi-binary UDP loopback E2E tests.
- `src/audio/capture.rs`, `src/audio/playback.rs` - the cpal device IO both routes plug into; `sonora` already vendors WebRTC's APM for opt-in AEC (decisions.md §6).
- [RFC 8445](https://datatracker.ietf.org/doc/html/rfc8445) (ICE), [RFC 3711](https://datatracker.ietf.org/doc/html/rfc3711) (SRTP), [RFC 8827](https://datatracker.ietf.org/doc/html/rfc8827) (WebRTC security architecture), [RFC 9221](https://www.rfc-editor.org/rfc/rfc9221.html) (QUIC datagrams), [RFC 4787](https://www.rfc-editor.org/rfc/rfc4787.html) (NAT UDP timers).
- [Bach et al., USENIX Security 2026](https://www.usenix.org/system/files/conference/usenixsecurity26/sec26_prepub_bach.pdf) - DTLS-SRTP fingerprint authentication failures in the wild.
- [webrtc-rs](https://github.com/webrtc-rs/webrtc) / [rtc rewrite](https://github.com/webrtc-rs/rtc), [str0m](https://github.com/algesten/str0m), [snow](https://github.com/mcginty/snow), [quinn](https://github.com/quinn-rs/quinn), [iroh](https://github.com/n0-computer/iroh), [riftd](https://github.com/infinityabundance/riftd), [Mumble voice protocol](https://github.com/mumble-voip/mumble/blob/master/docs/dev/network-protocol/voice_data.md).
