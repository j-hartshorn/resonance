# TODO

Manual list of things to add eventually, so I can keep track.

- [x] New visualisation, scrolling amplitude history
- [x] Move the output visualisation to the whole device output? IMPOSSIBLE
- [ ] Mute with "m" toggle (being delivered by docs/2026-07-15_loopback-peer-audio)
- [ ] Settings pop over as opposed to replace, better visual indication that a new menu is open
- [ ] Reset sound in settings on error, to recover from issues
- [ ] Select mic source and sound out
- [ ] theme selector
- [ ] latency display
- [ ] AEC
- [ ] intercept and react to signals properly. ([CTRL+C], [CTRL+D])
- [ ] gain management
- [ ] noise suppression

Deferred from the loopback peer audio slice (docs/2026-07-15_loopback-peer-audio/):

- [x] Network: codec choice + implementation (delivered by docs/2026-07-20_opus-voice-codec/ - Opus, mono 48 kHz VOIP at 40 kbps over protocol v3)
- [ ] Network: encryption + the transport decision (see docs/research/2026-07-15_webrtc-transport.md) - the loopback rung ships a recorded exception to vision pillar 4 (unencrypted audio to any --peer address); encryption removes it
- [ ] Network: adaptive jitter buffer (fixed prebuffer this rung)
- [ ] Network: packet loss concealment + per-gap silence insertion (lost packets compact the stream this rung)
- [ ] Network: NAT binding refresh - ping cadence exists from the loopback rung, but verify it against real NAT timers (RFC 4787) at the real-networks rung
- [ ] Network: voice activity detection (unmuted sends continuously this rung)
- [ ] Network: learn peer addresses from incoming packets (symmetric preconfigured addresses this rung; ephemeral/NAT-mapped source ports need it)
- [ ] Network: more than two peers - full mesh
- [x] Network: seat assignment + spatialisation of remote voices (delivered by docs/2026-07-20_spatial-peer-voice/)
- [ ] Network: per-peer volume adjustment
- [ ] Network: combine a call with --input-file playback (mutually exclusive this rung)
- [x] Headless: source EOF does not flush the trailing sub-frame remainder to the peer (delivered by docs/2026-07-20_opus-voice-codec/ - stop-sending is flush-then-stop: the remainder is zero-padded into one final frame)

Deferred from the spatial peer voice slice (docs/2026-07-20_spatial-peer-voice/):

- [ ] Audio: adaptive loudness matching across render modes (the slice ships unit-energy IR normalisation plus a fixed 1/√2 dry-lane calibration; signal-following gain was rejected for pumping risk)
- [ ] Network: join-flow admission control - real deny-and-retry for seat claims (a denied joiner is told to pick again rather than the ordering-key loser exiting) and the seventh-joiner cap; the collision-exit approximation this slice ships is replaced by that handshake

Deferred from the Opus voice codec slice (docs/2026-07-20_opus-voice-codec/):

- [ ] Network: Opus in-band FEC stays off - nothing consumes LBRR until a loss-handling rung (PLC/jitter) exists; revisit alongside packet loss concealment
- [ ] Network: 20 ms frames to halve WiFi packet rate - a sender-side-only change now (the receiver is duration-agnostic; AUDIO_FRAME_MS and the codec seam's fixed 480-sample frame length move together); flip only with real WiFi loss/latency measurements in hand
- [ ] Upstream: file the opus-rs RFC 8251 conformance failure with the reproduction (decoder state corruption at mode/duration switches; Q -597/-2081 on testvectors 06/12, cross-checked with the reference opus_compare)
