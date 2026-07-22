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

- [ ] Network: codec choice + implementation (raw PCM this rung; not settled on Opus - research the options first)
- [ ] Network: encryption + the transport decision (see docs/research/2026-07-15_webrtc-transport.md) - the loopback rung ships a recorded exception to vision pillar 4 (raw audio to any --peer address); encryption removes it
- [ ] Network: adaptive jitter buffer (fixed prebuffer this rung)
- [ ] Network: packet loss concealment + per-gap silence insertion (lost packets compact the stream this rung)
- [ ] Network: NAT binding refresh - ping cadence exists from the loopback rung, but verify it against real NAT timers (RFC 4787) at the real-networks rung
- [ ] Network: voice activity detection (unmuted sends continuously this rung)
- [ ] Network: learn peer addresses from incoming packets (symmetric preconfigured addresses this rung; ephemeral/NAT-mapped source ports need it)
- [ ] Network: more than two peers - full mesh
- [x] Network: seat assignment + spatialisation of remote voices (delivered by docs/2026-07-20_spatial-peer-voice/)
- [ ] Network: per-peer volume adjustment
- [ ] Network: combine a call with --input-file playback (mutually exclusive this rung)
- [ ] Headless: source EOF does not flush the trailing sub-frame remainder to the peer (the send path emits only full ~10 ms frames, and the terminal stop can cut off a queued backlog under scheduler stalls; a sub-frame-length source sends no audio at all). Revisit when framing is redone at the codec rung.

Deferred from the spatial peer voice slice (docs/2026-07-20_spatial-peer-voice/):

- [ ] Audio: adaptive loudness matching across render modes (the slice ships unit-energy IR normalisation plus a fixed 1/√2 dry-lane calibration; signal-following gain was rejected for pumping risk)
- [ ] Network: join-flow admission control - real deny-and-retry for seat claims (a denied joiner is told to pick again rather than the ordering-key loser exiting) and the seventh-joiner cap; the collision-exit approximation this slice ships is replaced by that handshake
