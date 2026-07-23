# Spec: Opus voice codec

## Context

Peer audio travels as raw mono f32 PCM: 22-byte header + 480 samples × 4 B = 1,942-byte datagrams at 48 kHz (`src/net/protocol.rs:4`, `src/net/protocol.rs:28`), which exceeds the 1,500-byte Ethernet/WiFi MTU and IP-fragments every packet — one lost fragment kills the whole datagram, and WiFi (the realistic stage-2 living-room link) loses small frames routinely. Bandwidth is also hostile to the upcoming mesh rung: 1.55 Mbps per stream means ~7.8 Mbps upstream at six peers. The codec rung was deliberately sequenced before mesh so the wire format settles before N peers multiply it.

Research ([voice codec options](../research/2026-07-20_voice-codec.md)) picked Opus; the project's pure-Rust preference picked `opus-rs` 0.1.23 (pure-Rust port of libopus 1.6), verified by spike: f32-native API, 10 ms frames, 50-byte packets at 40 kbps. TODO.md defers one framing wart to this rung: the send path drops sub-frame EOF remainders.

## Goals

- Peer audio crosses the wire as Opus (fullband mono, VOIP hybrid, 40 kbps): datagrams shrink ~1,942 B → ~70 B and never fragment at 1,500 MTU
- Canonical 48 kHz wire: sender resamples capture→48 kHz; the `rate` header field disappears (22 → 18 B); protocol version 2 → 3, mixed versions fail visibly
- Receiver is frame-duration-agnostic: frame length comes from the decoder, so 10 ms → 20 ms later is a sender-side tuning change, not a protocol bump
- A source's trailing sub-frame remainder is zero-padded into one final frame and sent (EOF wart fixed)
- Decoder conformance is pinned against vendored official RFC 8251 test vectors (06: hybrid-fullband; 12: mode-switching), SHA-256 provenance recorded
- Superseded machinery is deleted, not kept dormant: the wire `rate` field and its validation, the dynamic wire-rate resampler rebuild, and the same-epoch rate-change reset path (and its tests) all go
- End-to-end behaviour survives the swap: existing E2E suite (tones, seat asymmetry, mute, collision) passes with re-derived thresholds; added latency ≈ encoder look-ahead only (~6.5 ms), pinned by measurement in a test

## Non-goals

- PLC/FEC/DTX/VAD — deferred rungs; `use_inband_fec` stays off (opus-rs exposes no decoder-side recovery yet)
- Adaptive jitter buffer, encryption, mesh, per-peer volume — later rungs
- 20 ms frames — enabled-by-design but not flipped; needs real WiFi measurement first
- Encoder *quality* certification — conformance vectors cover the decoder; encoder is validated by round-trip properties, E2E tone analysis, and ears
- Any v2 compatibility — pre-publication, a version bump is a hard break

## Key discoveries

- The send path accumulates capture-rate samples and emits one datagram per 10 ms frame at *capture* rate; the header carries the rate (`src/net/thread.rs:353`, `src/net/thread.rs:415`; `src/tuning.rs:57`). Frame length is derived per-rate via `samples_at_rate`.
- Ingress already owns a streaming mono resampler rebuilt on wire-rate change (`src/net/thread.rs:680-689`); with a canonical 48 kHz wire it becomes a fixed 48 kHz→output-rate stage. The same `StreamResampler` is reusable send-side; it's a no-op when rates match (`src/audio/resample.rs:44`) and chunks at 1,024 frames otherwise (`src/audio/resample.rs:4`) — so non-48 kHz mics pay ~21 ms that today is paid receive-side instead (latency-neutral move; new cost only in the rare same-non-48k-rate-both-ends case).
- `opus-rs` 0.1.23 verified against the resolved registry source and by live spike: `OpusEncoder::new(rate, channels, Application)` accepts only {8, 12, 16, 24, 48} kHz, `encode(&[f32], frame_size, &mut [u8])`, `decode(&[u8], frame_size, &mut [f32])`; public knobs `bitrate_bps`, `complexity`, `use_inband_fec`, `packet_loss_perc`. 40 kbps VOIP → constant 50 B packets. `decode` rejects empty input: **no PLC/FEC recovery surface exists yet**.
- Opus packets are self-describing (TOC byte: mode/bandwidth/duration/channels; code bits give the frame count), a frame is capped at 60 ms and a packet at 120 ms — the receiver can derive the exact sample count from the TOC, enabling duration-agnostic receive.
- `opus-rs`'s `decode(input, frame_size, output)` does **not** report the decoded length: it returns `Ok(frame_size)` — echoing the caller's argument — and the CELT path synthesises exactly `frame_size` samples (verified in the resolved source, `decode` match arms return `Ok(frame_size)`). The caller must therefore compute the packet's true sample count from the TOC and pass exactly that; a 60 ms guess for a 10 ms packet would mis-synthesise.
- The official RFC 8251 vector set is 74 MB compressed; per-packet TOC classification shows `testvector06` is hybrid-fullband (our operating mode) and `testvector12` is the mode-switching torture case — together ~10.2 MB with mono references (48 kHz s16 `.dec` files, `opus_demo` bitstream format: 4 B BE length + 4 B final range + payload).
- Conformance comparison is defined by `opus_compare` (the reference C tool's psychoacoustic spectral metric) — float decoders don't bit-match the fixed-point references, so the gate needs a Rust port of that metric in test-support code.
- Mute clears the send accumulator and stops audio datagrams (`src/net/thread.rs:395`); with a stateful encoder, unmute resumes with an encoder-state gap — the same class of discontinuity as today's sequence-gap compaction, which the decoder self-recovers from.
- Ingress reset paths (epoch change, rate change, gone/recovery) already clear the accumulator and convolvers (spatial-rung invariant); the decoder joins that reset set.
- E2E tests hand-craft v2 pings only (`tests/headless_e2e.rs`), never audio datagrams; the version bump migrates them the same way the v1→v2 bump did.
- `opus-rs` ships a large internal test suite but no RFC vector conformance harness — the vendored-vector gate is genuinely additive.

## Proposed approach

A payload swap behind the existing `Packet::Audio` boundary, plus one new pipeline stage on each side.

**Send**: capture samples flow through a send-side `StreamResampler` (capture rate → 48 kHz; no-op for 48 kHz mics) into the existing frame accumulator, now fixed at 480 samples. Each full frame is encoded by a persistent `OpusEncoder` (VOIP, mono, 48 kHz; `bitrate_bps`/`complexity` as `tuning.rs` constants) and the Opus packet becomes the datagram payload. At source EOF (headless), a trailing remainder is zero-padded to one final full frame before encode. Mute keeps clearing the accumulator; the encoder persists across mute (state gap accepted, decoder recovers).

**Wire**: protocol v3. Audio header shrinks to 18 B (version, type, epoch, sequence); payload is one Opus packet (validated: non-empty, ≤ 1,275 B — the spec's single-frame maximum). Ping format unchanged apart from the version byte. v2↔v3 never connects, malformed counters rise — same visible-failure contract as v1→v2.

**Receive**: `Ingress` decodes each accepted packet with a persistent `OpusDecoder` (48 kHz mono). The codec module parses the TOC byte (config → frame duration, code → frame count), computes the packet's exact sample count at 48 kHz, validates it (≤ 120 ms, the RFC packet cap), passes it to `opus-rs` as `frame_size`, and returns that computed length (duration-agnostic — the wire never states a duration). Decoded 48 kHz audio then flows through the existing (now fixed-rate) resampler → partition accumulator → BRIR convolution → quintet playout, unchanged. Every existing reset path also resets the decoder. The wire-rate-change handling (resampler rebuild, same-epoch rate reset, `set_source_rate`) is deleted — the wire rate is a constant, and a packet that can't decode is malformed, not a rate change.

**Conformance**: `assets/opus-testvectors/` vendors `testvector06` + `testvector12` (`.bit` + mono `.dec`) with a NOTICE recording source URL and SHA-256s, mirroring `assets/brir/`. A test-support port of `opus_compare`'s metric decodes each vector and asserts the RFC pass threshold. The encoder side is pinned by round-trip property tests (energy, group-delay measurement ≈ documented look-ahead) and the existing E2E tone analysis with re-derived thresholds.

## Key decisions & tradeoffs

- **Opus over s16 PCM** — s16 fixes fragmentation alone but fails the 6-peer budget (~3.9 Mbps up) and contributes nothing to the deferred PLC/FEC/DTX/VAD rungs.
- **`opus-rs` (pure-Rust port) over `opusic-c` (C binding)** — keeps the dependency tree C-free (currently zero vendored C); accepts young-crate risk, contained by the conformance gate. `opusic-c` rejected: first vendored-C build (cmake everywhere). Mainstream `opus` crate rejected: unmaintained backend pinned to libopus 1.3.
- **Canonical 48 kHz wire over nearest-supported-rate** — one wire format; deletes the rate field and all dynamic wire-rate machinery. Per-rate wire rejected: keeps complexity to save encoder CPU nobody measured a need for.
- **10 ms frames, receiver duration-agnostic** — keeps current latency and framing; TOC-driven decode makes 20 ms a sender-side tuning flip later, informed by real WiFi data. 20 ms now rejected: +10 ms mouth-to-ear plus framing churn, no stage-2 benefit.
- **VOIP hybrid @ 40 kbps over RestrictedLowDelay** — speech-tuned fullband, keeps the SILK FEC door open; costs ~6.5 ms look-ahead inside a comfortable budget. Both values are `tuning.rs` constants.
- **In-band FEC off** — `opus-rs` exposes no decoder-side recovery; enabling it would spend bits nothing can use.
- **Vendored RFC 8251 subset (06 + 12, ~10 MB) over libopus dev-dep oracle** — external ground truth without C in any build; trust-the-port (round-trip only) rejected: a systematic port bug that round-trips cleanly would pass undetected.
- **EOF tail zero-padded to one full frame** — a shorter Opus tail frame (2.5/5 ms) rejected: more framing states for no audible gain.
- **Encoder persists across mute** — the state gap on unmute is the same class as today's gap compaction; decoder self-recovers within a frame or two.
- **Header slims to 18 B by dropping `rate` only** — epoch/sequence widths untouched (ordering-key semantics from the seat model stay intact); further slimming deferred until overhead measurably matters.
- **Superseded machinery is deleted, not deprecated** — pre-publication, breaking changes are free; each deletion must trace to "the wire rate is now constant".

## Risks / unknowns

- **`opus-rs` is five months old with one maintainer.** Decoder correctness is gated by the vectors; *encoder* quality and look-ahead fidelity are not externally certified — pinned instead by round-trip properties, a measured group-delay test, re-derived E2E tone thresholds, and a manual listen. Fallback is `opusic-c` behind the same seam: the wire carries standard Opus, so swapping implementation needs no protocol bump.
- **The `opus_compare` port could itself be wrong.** Contained: the metric is validated by fixture (reference `.dec` vs itself scores perfect; a deliberately degraded copy fails).
- **E2E thresholds shift.** Lossy coding changes Goertzel energies; the seat-asymmetry constants and floors get re-measured by the same recorded method as the spatial rung.
- **Quality at 40 kbps vs the hi-fi pillar** — research says transparent; ears decide. One tuning constant to raise if not.
- **Encode CPU under E2E contention** — expected trivial; confirmed by the existing serialised-E2E + soak methodology before merge.
- **~10 MB permanent repo growth** from vendored vectors — accepted for offline, forever-reproducible conformance.

## Dependencies

- [Voice codec research](../research/2026-07-20_voice-codec.md) — codec landscape, crate verification, bitrate/mode rationale
- `opus-rs` 0.1.23 (crates.io, BSD-3-Clause) — added via `cargo add`, API verified against the resolved registry source
- RFC 8251 test vectors (opus-codec.org) — one-time download, vendored subset with SHA-256 provenance
- [Spatial peer voice spec](../2026-07-20_spatial-peer-voice/spec.md) — ingress structure, reset invariants, protocol-bump precedent this spec builds on

## Plan

### Acceptance criteria

- Two instances on loopback exchange live voice as Opus: every audio datagram ≤ 300 B (typ. ~70 B), fitting a 1,500 MTU with headroom — verified from a scripted peer's actual received datagrams
- A v2 binary and a v3 binary never connect; the v3 side's malformed counter rises (same visible-failure contract as v1→v2)
- A headless source shorter than one frame now sends exactly one zero-padded frame and the peer renders it (wart demonstrably gone)
- Vendored `testvector06` and `testvector12` decode within the RFC conformance threshold via the ported `opus_compare` metric; the metric itself is fixture-validated
- Measured encoder group delay matches the documented hybrid look-ahead (pinned with tolerance in a test)
- Existing E2E behaviours survive the swap: tones detected, seat asymmetry opposite-handed, mute/collision/gone contracts unchanged
- Soak criterion unchanged: zero growth in underruns/playout overflows after 30 s warm-up, two instances, ≥3 min
- Superseded rate machinery is gone: no `rate` on the wire, no dynamic resampler rebuild, no same-epoch rate-reset path

### Overall validation

- `cargo test` (unit + CLI + E2E), `cargo fmt --check`, `cargo clippy --all-targets` — all clean
- Release-build soak: two instances, seats 0/2, 3.5-min fixtures, stats delta check per [testing.md](../testing.md)
- Manual: two TUI instances, wired headphones — voice quality judged by ear at 40 kbps; `[s]` toggle still clean
- Manual: WAV→TUI listen for codec artefacts (headless `--source` peer, TUI listener)

### Tasks

#### Task 1 — Opus codec module

**Changes** — `src/audio/codec.rs`: thin seam over `opus-rs` (added via `cargo add`): mono 48 kHz encoder (VOIP; new `tuning.rs` constants `OPUS_BITRATE_BPS = 40_000`, `OPUS_COMPLEXITY = 10`) encoding one 480-sample frame → packet bytes. Decoder: parse the TOC byte (config → frame duration, code bits → frame count), compute the packet's exact sample count at 48 kHz, reject > 120 ms (RFC packet cap), pass that count to `opus_rs::OpusDecoder::decode` as `frame_size` (the crate echoes the argument back rather than reporting a length — see Key discoveries), and return the computed count.

**Tests** (in-module) — round-trip energy on speech-band tones; packet size bounds at the configured bitrate; measured group delay via cross-correlation ≈ hybrid look-ahead (tolerance); TOC parsing across durations and code 0-3 packet forms (hand-encoded 20 ms frame yields 960 samples; >120 ms packet rejected); decoder reset restores deterministic state.

**Files** — Create: `src/audio/codec.rs`; Modify: `src/audio/mod.rs`, `src/tuning.rs`, `Cargo.toml`.

**Verification** — `cargo test codec` green; `cargo tree` shows no new C-building crates.

#### Task 2 — Decoder conformance gate

**Changes** — Vendor `testvector06`/`testvector12` (`.bit` + mono `.dec`) under `assets/opus-testvectors/` with NOTICE (source URL + SHA-256s, `assets/brir/NOTICE` convention). Test-support: `opus_demo` bitstream reader + Rust port of the `opus_compare` quality metric.

**Tests** — metric fixture-validated (reference vs itself = perfect; degraded copy fails); both vectors decode to the reference tool's own PASS verdict — the threshold hard-coded in `opus_compare.c`, ported verbatim, not re-tuned, with the numeric value recorded in the test.

**Files** — Create: `assets/opus-testvectors/*`; test-support in the `src/audio/codec.rs` tests module or `tests/conformance.rs`.

**Verification** — `cargo test conformance` green; NOTICE SHA-256s match `shasum -a 256`.

#### Task 3 — Send path speaks canonical 48 kHz

**Changes** — Send-side `StreamResampler` (capture→48 kHz, no-op at 48 kHz) ahead of the accumulator; frame length fixed at 480; at source EOF the remainder is zero-padded to one final frame and flushed before the terminal stop (stop-sending becomes flush-then-stop). Wire still v2 f32, now always carrying 48,000.

**Tests** (`src/net/thread.rs`) — non-48 kHz capture arrives as 48 kHz on the wire (tone preserved); 48 kHz passthrough bit-exact; sub-frame source emits exactly one padded frame (red first — this is the wart); no datagram after the flush. Existing `pushed_samples_become_well_formed_audio_packets` (`src/net/thread.rs:1528`) updates: wire rate is 48,000 and frames are 480 samples for every capture rate.

**Files** — Modify: `src/net/thread.rs`.

**Verification** — `cargo test thread` green; existing stalled-peer E2E still green.

#### Task 4 — Protocol v3: Opus on the wire

**Changes** — `Packet::Audio { epoch, sequence, payload }` (opaque bytes; non-empty, ≤ 1,275 B), 18 B header, `VERSION = 3`; send encodes each frame via Task 1's encoder; `Ingress` decodes before the (now fixed-rate) resample→convolve chain; every reset path resets the decoder. Delete: `rate` field + `MIN/MAX_SAMPLE_RATE` + `MAX_PAYLOAD_MS` validation, f32 sample serialisation, `StreamResampler::set_source_rate`, dynamic rebuild + same-epoch rate-reset path and their tests. Migrate crafted v2 pings and the mixed-version E2E (v2 vs v3).

**Tests** — protocol round-trips + malformed set (empty/oversized payload, v2 rejected); ingress decode-fail counts malformed and never panics; reset paths restore clean decoder state (engage-fade invariants from the spatial rung still hold); E2E suite green in the same commit.

**Files** — Modify: `src/net/protocol.rs`, `src/net/thread.rs`, `src/audio/resample.rs`, `tests/headless_e2e.rs`.

**Verification** — full `cargo test` green; `rg -n "rate" src/net/protocol.rs` shows no wire rate.

#### Task 5 — E2E hardening and threshold provenance

**Changes** — Scripted-peer E2E asserts every received audio datagram ≤ 300 B; tone floors / seat-asymmetry constants re-derived through the codec path by the recorded method; `docs/testing.md` updated (conformance gate, datagram bound, re-derivation provenance).

**Tests** — the datagram-size assertion (red against a hypothetical fat payload); re-derived constants with measured margins.

**Files** — Modify: `tests/headless_e2e.rs`, `docs/testing.md`.

**Verification** — E2E suite green ×3 consecutive runs.

#### Task 6 — Docs and deferrals

**Changes** — TODO.md: codec delivered, EOF wart resolved; new deferral "opus-rs decoder-side FEC/PLC surface absent — revisit at PLC rung". decisions.md: codec decision section (Opus/opus-rs, canonical 48 kHz, 10 ms duration-agnostic, deletion policy).

**Files** — Modify: `TODO.md`, `docs/decisions.md`.

**Verification** — links resolve; `cargo test` still green.
