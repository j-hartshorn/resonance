# Spec: Opus voice codec

## Context

Peer audio travels as raw mono f32 PCM: 22-byte header + 480 samples × 4 B = 1,942-byte datagrams at 48 kHz (`src/net/protocol.rs:4`, `src/net/protocol.rs:28`), which exceeds the 1,500-byte Ethernet/WiFi MTU and IP-fragments every packet — one lost fragment kills the whole datagram, and WiFi (the realistic stage-2 living-room link) loses small frames routinely. Bandwidth is also hostile to the upcoming mesh rung: 1.55 Mbps per stream means ~7.8 Mbps upstream at six peers. The codec rung was deliberately sequenced before mesh so the wire format settles before N peers multiply it.

Research ([voice codec options](../research/2026-07-20_voice-codec.md)) picked Opus; the project's pure-Rust preference initially picked `opus-rs` 0.1.23 (pure-Rust port of libopus 1.6), verified by spike. During implementation the planned RFC 8251 conformance gate showed the port's decoder non-conformant, and the codec switched to reference libopus via `opusic-c` (see Key discoveries and Key decisions). TODO.md defers one framing wart to this rung: the send path drops sub-frame EOF remainders.

## Goals

- Peer audio crosses the wire as Opus (fullband mono, VOIP hybrid, 40 kbps): datagrams shrink ~1,942 B → ~70 B and never fragment at 1,500 MTU
- Canonical 48 kHz wire: sender resamples capture→48 kHz; the `rate` header field disappears (22 → 18 B); protocol version 2 → 3, mixed versions fail visibly
- Receiver is frame-duration-agnostic: frame length comes from the decoder, so 10 ms → 20 ms later is a sender-side tuning change, not a protocol bump
- A source's trailing sub-frame remainder is zero-padded into one final frame and sent (EOF wart fixed)
- Superseded machinery is deleted, not kept dormant: the wire `rate` field and its validation, the dynamic wire-rate resampler rebuild, and the same-epoch rate-change reset path (and its tests) all go
- End-to-end behaviour survives the swap: existing E2E suite (tones, seat asymmetry, mute, collision) passes with re-derived thresholds; added latency ≈ encoder look-ahead only (~6.5 ms), pinned by measurement in a test

## Non-goals

- PLC/FEC/DTX/VAD — deferred rungs; in-band FEC stays off (nothing consumes it until a loss-handling rung)
- Adaptive jitter buffer, encryption, mesh, per-peer volume — later rungs
- 20 ms frames — enabled-by-design but not flipped; needs real WiFi measurement first
- Encoder *quality* certification — validated by round-trip properties, a group-delay pin, E2E tone analysis, and ears
- Any v2 compatibility — pre-publication, a version bump is a hard break

## Key discoveries

- The send path accumulates capture-rate samples and emits one datagram per 10 ms frame at *capture* rate; the header carries the rate (`src/net/thread.rs:353`, `src/net/thread.rs:415`; `src/tuning.rs:57`). Frame length is derived per-rate via `samples_at_rate`.
- Ingress already owns a streaming mono resampler rebuilt on wire-rate change (`src/net/thread.rs:680-689`); with a canonical 48 kHz wire it becomes a fixed 48 kHz→output-rate stage. The same `StreamResampler` is reusable send-side; it's a no-op when rates match (`src/audio/resample.rs:44`) and chunks at 1,024 frames otherwise (`src/audio/resample.rs:4`) — so non-48 kHz mics pay ~21 ms that today is paid receive-side instead (latency-neutral move; new cost only in the rare same-non-48k-rate-both-ends case).
- Opus packets are self-describing (TOC byte: mode/bandwidth/duration/channels; code bits give the frame count), a frame is capped at 60 ms and a packet at 120 ms — a receiver needs no configured frame duration.
- **The conformance gate, built first as planned, falsified `opus-rs` 0.1.23**: against the official RFC 8251 vectors its decoder scored Q −597 (testvector06, hybrid fullband) and Q −2081 (testvector12, mode switching) where pass is Q ≥ 0 — output collapses at frame-duration and mode transitions, and even the constant-duration prefix scored a marginal Q 35.6 (libopus ≈ 90+). The compiled reference `opus_compare` agreed on the decoded PCM (weighted error 4.498), ruling out the metric port. Constant-10 ms round-trips look fine, so no in-repo test short of the official vectors would have caught it.
- `opusic-c` 1.6.1 (thin binding to vendored, statically linked libopus 1.6.1; builds via cmake + the system C compiler, bindings pre-generated) verified by probe: `Encoder::new(Channels, SampleRate, Application)` with `set_bitrate`/`set_complexity`, `encode_float_to_slice`; `Decoder::decode_float_to_slice(packet, out, fec)` returns the **true decoded length**; native `reset()` on both; errors are values, no panics. Empty input engages libopus PLC rather than erroring — the seam must reject empty packets until the PLC rung. 40 kbps VOIP 10 ms packets measured 40-91 B (real VBR).
- Mute clears the send accumulator and stops audio datagrams (`src/net/thread.rs:395`); with a stateful encoder, unmute resumes with an encoder-state gap — the same class of discontinuity as today's sequence-gap compaction, which the decoder self-recovers from.
- Ingress reset paths (epoch change, rate change, gone/recovery) already clear the accumulator and convolvers (spatial-rung invariant); the decoder joins that reset set.
- E2E tests hand-craft v2 pings only (`tests/headless_e2e.rs`), never audio datagrams; the version bump migrates them the same way the v1→v2 bump did.

## Proposed approach

A payload swap behind the existing `Packet::Audio` boundary, plus one new pipeline stage on each side.

**Send**: capture samples flow through a send-side `StreamResampler` (capture rate → 48 kHz; no-op for 48 kHz mics) into the existing frame accumulator, now fixed at 480 samples. Each full frame is encoded by a persistent `OpusEncoder` (VOIP, mono, 48 kHz; `bitrate_bps`/`complexity` as `tuning.rs` constants) and the Opus packet becomes the datagram payload. At source EOF (headless), a trailing remainder is zero-padded to one final full frame before encode. Mute keeps clearing the accumulator; the encoder persists across mute (state gap accepted, decoder recovers).

**Wire**: protocol v3. Audio header shrinks to 18 B (version, type, epoch, sequence); payload is one Opus packet (validated: non-empty, ≤ 1,275 B — the spec's single-frame maximum). Ping format unchanged apart from the version byte. v2↔v3 never connects, malformed counters rise — same visible-failure contract as v1→v2.

**Receive**: `Ingress` decodes each accepted packet with a persistent decoder (48 kHz mono). libopus reports the true decoded length per packet (bounded by the 120 ms RFC packet cap; the seam's scratch buffer holds 5,760 samples), so the receiver is duration-agnostic — the wire never states a duration. The seam rejects empty packets (libopus would treat them as loss concealment). Decoded 48 kHz audio then flows through the existing (now fixed-rate) resampler → partition accumulator → BRIR convolution → quintet playout, unchanged. Every existing reset path also resets the decoder. The wire-rate-change handling (resampler rebuild, same-epoch rate reset, `set_source_rate`) is deleted — the wire rate is a constant, and a packet that can't decode is malformed, not a rate change.

**Conformance**: retired. The gate was built first as planned (vendored vectors 06/12 plus a fixture-validated Rust port of `opus_compare`), failed `opus-rs`, and forced the backend switch — after which it would only compare Xiph's decoder against Xiph's outputs, so the vectors (~10 MB) and metric port were dropped before ever being committed. If a pure-Rust backend is reconsidered, re-vendor the gate first (`opus_testvectors-rfc8251.tar.gz` from opus-codec.org, NOTICE-style provenance). The encoder side is pinned by round-trip property tests (energy, group-delay measurement ≈ documented look-ahead) and the existing E2E tone analysis with re-derived thresholds.

## Key decisions & tradeoffs

- **Opus over s16 PCM** — s16 fixes fragmentation alone but fails the 6-peer budget (~3.9 Mbps up) and contributes nothing to the deferred PLC/FEC/DTX/VAD rungs.
- **Reference libopus via `opusic-c` over `opus-rs` (pure-Rust port)** — `opus-rs` was the original choice to keep the tree C-free, with the RFC 8251 gate as insurance; the gate failed it decisively (decoder state corruption on mode/duration switches, marginal quality elsewhere) and the spec's named fallback was taken mid-implementation. First C build dependency (cmake + system compiler, ~29 MB vendored libopus source) accepted for a reference-exact codec. Mainstream `opus` crate still rejected: unmaintained backend pinned to libopus 1.3.
- **Canonical 48 kHz wire over nearest-supported-rate** — one wire format; deletes the rate field and all dynamic wire-rate machinery. Per-rate wire rejected: keeps complexity to save encoder CPU nobody measured a need for.
- **10 ms frames, receiver duration-agnostic** — keeps current latency and framing; decoder-reported lengths make 20 ms a sender-side tuning flip later, informed by real WiFi data. 20 ms now rejected: +10 ms mouth-to-ear plus framing churn, no stage-2 benefit.
- **VOIP hybrid @ 40 kbps over RestrictedLowDelay** — speech-tuned fullband, keeps the SILK FEC door open; costs ~6.5 ms look-ahead inside a comfortable budget. Both values are `tuning.rs` constants.
- **In-band FEC off** — available in libopus, but nothing consumes it until a loss-handling rung; enabling it now would spend bits nothing uses.
- **Conformance gate retired after the backend switch** — against reference libopus it verifies Xiph against Xiph; dropped before the ~10 MB of vectors entered git history. Its one delivered artefact is the finding that killed `opus-rs` — exactly the systematic-port-bug scenario it was built to catch.
- **EOF tail zero-padded to one full frame** — a shorter Opus tail frame (2.5/5 ms) rejected: more framing states for no audible gain.
- **Encoder persists across mute** — the state gap on unmute is the same class as today's gap compaction; decoder self-recovers within a frame or two.
- **Header slims to 18 B by dropping `rate` only** — epoch/sequence widths untouched (ordering-key semantics from the seat model stay intact); further slimming deferred until overhead measurably matters.
- **Superseded machinery is deleted, not deprecated** — pre-publication, breaking changes are free; each deletion must trace to "the wire rate is now constant".

## Risks / unknowns

- **`opusic-sys` compiles C at build time** — cmake plus a system compiler required on every dev/CI machine (the future Docker E2E image gains cmake/gcc). The binding is single-maintainer but thin; the codec underneath is reference libopus 1.6.1. The seam keeps any future backend swap to one file, wire unchanged.
- **E2E thresholds shift.** Lossy coding changes Goertzel energies; the seat-asymmetry constants and floors get re-measured by the same recorded method as the spatial rung.
- **Quality at 40 kbps vs the hi-fi pillar** — research says transparent; ears decide. One tuning constant to raise if not.
- **Encode CPU under E2E contention** — expected trivial; confirmed by the existing serialised-E2E + soak methodology before merge.

## Dependencies

- [Voice codec research](../research/2026-07-20_voice-codec.md) — codec landscape, crate verification, bitrate/mode rationale
- `opusic-c` 1.6.1 (crates.io, BSD-3-Clause, vendors libopus 1.6.1) — added via `cargo add`; requires cmake and a C compiler at build time
- [Spatial peer voice spec](../2026-07-20_spatial-peer-voice/spec.md) — ingress structure, reset invariants, protocol-bump precedent this spec builds on

## Plan

### Acceptance criteria

- Two instances on loopback exchange live voice as Opus: every audio datagram ≤ 300 B (typ. ~70 B), fitting a 1,500 MTU with headroom — verified from a scripted peer's actual received datagrams
- A v2 binary and a v3 binary never connect; the v3 side's malformed counter rises (same visible-failure contract as v1→v2)
- A headless source shorter than one frame now sends exactly one zero-padded frame and the peer renders it (wart demonstrably gone)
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

#### Task 2 — Swap the codec seam to reference libopus (opusic-c)

*(Originally "Decoder conformance gate". The gate was built, falsified `opus-rs` — Q −597/−2081 vs pass ≥ 0, confirmed by the compiled reference `opus_compare` — and was retired uncommitted once the backend became reference libopus. This task is what replaced it.)*

**Changes** — Replace `opus-rs` with `opusic-c` inside `src/audio/codec.rs`: encoder via `Encoder::new(Channels::Mono, SampleRate::Hz48000, Application::Voip)` with `set_bitrate`/`set_complexity` from the tuning constants; decoder via `decode_float_to_slice`, trusting its returned length (5,760-sample scratch buffer); reject empty packets before decode (libopus treats empty as PLC); native `reset()`. Delete the TOC parser and `catch_unwind` — both were `opus-rs` workarounds. Remove `opus-rs` from Cargo.toml; update THIRD_PARTY_LICENSES.md.

**Tests** — Task 1's behavioural suite carries over minus TOC internals: round-trip energy; packet size bounds (real VBR, 40-91 B measured at 40 kbps); group delay re-pinned against libopus (~6.5 ms hybrid look-ahead expected); duration-agnostic decode (20 ms packet → 960 samples); decoder reset vs virgin; never-panic/garbage corpus (errors as values); empty packet rejected.

**Files** — Modify: `src/audio/codec.rs`, `Cargo.toml`, `THIRD_PARTY_LICENSES.md`.

**Verification** — `cargo test codec` green; clean build succeeds with cmake present; `cargo tree` shows `opusic-sys`, no `opus-rs`.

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

**Changes** — Scripted-peer E2E asserts every received audio datagram ≤ 300 B; tone floors / seat-asymmetry constants re-derived through the codec path by the recorded method; `docs/testing.md` updated (datagram bound, re-derivation provenance).

**Tests** — the datagram-size assertion (red against a hypothetical fat payload); re-derived constants with measured margins.

**Files** — Modify: `tests/headless_e2e.rs`, `docs/testing.md`.

**Verification** — E2E suite green ×3 consecutive runs.

#### Task 6 — Docs and deferrals

**Changes** — TODO.md: codec delivered, EOF wart resolved; deferrals: in-band FEC off until a loss-handling rung; file the opus-rs conformance reproduction upstream. decisions.md: codec decision section (Opus via reference libopus after the conformance gate falsified opus-rs, canonical 48 kHz, 10 ms duration-agnostic, deletion policy).

**Files** — Modify: `TODO.md`, `docs/decisions.md`.

**Verification** — links resolve; `cargo test` still green.
