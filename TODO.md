# TODO

Manual list of things to add eventually, so I can keep track.

- [x] New visualisation, scrolling amplitude history
- [x] Move the output visualisation to the whole device output? IMPOSSIBLE
- [x] Mute with "m" toggle
- [ ] Settings pop over as opposed to replace, better visual indication that a new menu is open
- [ ] Reset sound in settings on error, to recover from issues
- [ ] Select mic source and sound out
- [ ] theme selector
- [x] Input/output device latency display
- [x] Per-user AEC toggle
- [ ] intercept and react to signals properly. ([CTRL+C], [CTRL+D])
- [ ] gain management
- [ ] noise suppression

Deferred from the loopback peer audio slice (docs/2026-07-15_loopback-peer-audio/):

- [x] Network: codec choice + implementation (delivered by docs/2026-07-20_opus-voice-codec/ - Opus, mono 48 kHz VOIP at 40 kbps)
- [x] Network: authenticated encryption + direct transport (delivered by docs/2026-07-24_secure-direct-link-webrtc/ - capability-authenticated signalling, ICE, DTLS-SRTP, and RTP)
- [x] Network: adaptive jitter buffer (docs/decisions.md 16)
- [x] Network: packet loss concealment (docs/decisions.md 16)
- [x] Network: calls between ordinary homes (public address lookup and one pasted reply code; docs/2026-12-23_internet-joining/)
- [ ] Network: router port mapping or an E2EE-compatible TURN-style relay for strict networks that reply codes cannot cross
- [x] Network: playout delay returns to normal after interruptions (docs/decisions.md 16)
- [ ] Network: voice activity detection (an unmuted direct link sends continuously)
- [ ] Network: more than two peers - full mesh, roster, and per-peer connection state
- [x] Network: seat assignment + spatialisation of remote voices (the current direct pair has authenticated minter seat 0 and joiner seat 1; delivered by docs/2026-07-20_spatial-peer-voice/ and docs/2026-07-24_secure-direct-link-webrtc/)
- [ ] Network: per-peer volume adjustment
- [x] Headless: source EOF does not flush the trailing sub-frame remainder to the peer (delivered by docs/2026-07-20_opus-voice-codec/ - stop-sending is flush-then-stop: the remainder is zero-padded into one final frame)

Deferred from the spatial peer voice slice (docs/2026-07-20_spatial-peer-voice/):

- [ ] Audio: adaptive loudness matching across render modes (the slice ships unit-energy IR normalisation plus a fixed 1/√2 dry-lane calibration; signal-following gain was rejected for pumping risk)
- [ ] Network: group join-order seat admission, sticky vacancies, and the seventh-joiner cap for the future mesh (the current direct-link admission is complete for one minter and one joiner)

Deferred from the Opus voice codec slice (docs/2026-07-20_opus-voice-codec/):

- [ ] Network: Opus in-band FEC stays off - lost packets are concealed instead, which left 5-9% of 200 ms speech segments noticeably changed at 5% loss; the receiver now holds packets long enough to use LBRR if real calls need it
- [ ] Network: 20 ms frames to halve WiFi packet rate - AUDIO_FRAME_MS and the codec seam's fixed 480-sample frame length move together, and both ends must change (the jitter buffer counts in frames); flip only with real WiFi loss/latency measurements in hand
- [ ] Upstream: str0m picks an offer's two media labels at random without checking they differ, so about 1 join in 240,000 is refused and must be retried
- [ ] Upstream: file the opus-rs RFC 8251 conformance failure with the reproduction (decoder state corruption at mode/duration switches; Q -597/-2081 on testvectors 06/12, cross-checked with the reference opus_compare)
