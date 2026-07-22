# Research: Voice codec options for Resonance

All web claims verified live on 2026-07-22 (crates.io API, GitHub API, xiph/opus tags, opus-codec.org primary docs). Live-index checks used `cargo search` and the crates.io/GitHub APIs, never training-data recollection. Claims not traceable to a primary source are marked UNVERIFIED.

## Scope

What codec Resonance should encode captured voice with, given it ships raw mono f32 PCM today ([src/net/protocol.rs:28](../../src/net/protocol.rs)), sends 10 ms frames ([src/tuning.rs:57](../../src/tuning.rs)), decodes *before* spatialisation ([src/net/thread.rs:488](../../src/net/thread.rs)), and wants hi-fi, low-latency voice to up to six peers ([vision.md](../vision.md) pillars 2 and 6, [decisions.md](../decisions.md) §5). Covers: the 2026 interactive-speech codec landscape (Opus incl. libopus 1.5/1.6 ML features, and the honest alternatives — s16 PCM, G.722, Codec2, Lyra/neural, lossless, ADPCM); the Rust binding and pure-Rust ecosystem verified against the live index; fit against 10 ms framing, the 6-peer mesh bitrate budget, MTU, and the deferred jitter/PLC/VAD/encryption rungs ([TODO.md](../../TODO.md)); and what comparable projects use.

Does **not** cover: transport, encryption handshake, NAT traversal, or jitter-buffer design (owned by [2026-07-15_webrtc-transport.md](2026-07-15_webrtc-transport.md), which already surveyed Opus-in-Rust at a shallower depth — this doc supersedes its §4 on the codec question specifically). Does not cover AEC (settled via `sonora`, [decisions.md](../decisions.md) §6).

Deviation from the research skill, at explicit request: this doc ends with a **Comparison** section and a **Recommendation** section. Everything above them stays neutral and fact-finding.

## Summary

- **Opus is the only mainstream codec that is simultaneously fullband (20 kHz), low-latency, royalty-free, and battle-tested for interactive speech.** libopus is at **1.6.1** (tagged 2026-01-13); 1.5 (2024) and 1.6 (2025-12) added ML features — Deep PLC, Deep Redundancy (DRED), low-bitrate speech enhancement, and a wideband→fullband extension — that are exactly the loss-robustness the deferred PLC rung wants ([opus-1.5](https://opus-codec.org/release/stable/2024/03/04/libopus-1_5.html), [opus-1.6](http://opus-codec.org/release/stable/2025/12/15/libopus-1_6.html)).
- **Opus's algorithmic delay is 26.5 ms by default, tunable down to 5 ms.** The default is 20 ms frame + 5 ms SILK look-ahead + 1.5 ms resampling; RESTRICTED_LOWDELAY drops SILK and the 4 ms sync delay for a 2.5 ms look-ahead ([Wikipedia/Opus citing Valin et al. AES135](https://en.wikipedia.org/wiki/Opus_(audio_format))). At the project's 10 ms frame this means the codec adds ~2.5 ms of look-ahead on top of framing the pipeline already pays.
- **The load-bearing tradeoff: in-band FEC and DRED live in SILK, so they are unavailable in CELT-only RESTRICTED_LOWDELAY.** Lowest latency (CELT-only, ~2.5 ms) costs you Opus's best loss-recovery tools; VOIP/hybrid mode keeps them at ~26.5 ms delay ([OPUS encoder ctls docs](https://opus-codec.org/docs/opus_api-1.5/group__opus__encoderctls.html)).
- **The honest zero-codec option is s16 PCM, not f32.** 480 samples × 2 B + 22 B header = **982 B, which fits the 1,500 MTU** and needs no encode/decode; but it is 768 kbps/stream → **~3.9 Mbps upstream for a 6-peer mesh**, six times an Opus budget and well above the vision's stated ~640 kbps ([decisions.md](../decisions.md) §5). f32 today is 1,942 B and fragments.
- **Rust bindings, verified live:** the mainstream `opus` crate (0.3.1, Jan 2026) exposes f32 encode/decode, in-band FEC, PLC-via-decode, DTX, complexity and RESTRICTED_LOWDELAY — but sits on `audiopus_sys` (unmaintained since 2021, **pinned to libopus 1.3**), so it gives you *none* of the 1.5/1.6 ML features. `opusic-sys`/`opusic-c` (DoumanAsh, active, **bundles libopus 1.6.1** via cmake) is the current-libopus route.
- **No mature pure-Rust Opus encoder exists.** `opus-rs` (restsend, 0.1.23) claims a full encoder+decoder ported from libopus 1.6 but the repo is ~5 months old with 33 stars and an unclear licence — adoption UNVERIFIED. `opus-decoder` is decode-only. Pure-Rust is a real option for *removing the C toolchain*, not yet for production confidence.
- **Codec bandwidth bounds spatial fidelity.** BRIR cues (pinna/elevation, ILD) live above 4 kHz; only fullband codecs preserve them. G.722 (7 kHz), Codec2 (narrowband vocoder), and low-bitrate Lyra sacrifice exactly the spectrum the spatial hypothesis depends on. This is a first-order reason to stay fullband.
- **Comparable projects converge on Opus:** WebRTC mandates it (RFC 7874), Mumble and Discord default to it; Zoom is proprietary and undisclosed.

## Findings

### 1. Where the codec sits in Resonance's pipeline

The send path pops captured f32 samples, accumulates them, and emits exactly `AUDIO_FRAME_MS` worth per datagram via `encode_audio`, which writes a 22-byte header then each sample as little-endian f32 ([src/net/thread.rs:353](../../src/net/thread.rs), [src/net/thread.rs:415](../../src/net/thread.rs); [src/net/protocol.rs:28](../../src/net/protocol.rs)). `AUDIO_FRAME_MS` is 10 ([src/tuning.rs:57](../../src/tuning.rs)); `AUDIO_HEADER_LEN` is 22 ([src/net/protocol.rs:4](../../src/net/protocol.rs)); the payload cap is 100 ms ([src/net/protocol.rs:10](../../src/net/protocol.rs)).

On receipt, `Ingress::step` decodes ([src/net/thread.rs:464](../../src/net/thread.rs)), then `accept` resamples to the output rate and immediately convolves the samples through the per-seat BRIR at ingress ([src/net/thread.rs:488](../../src/net/thread.rs), `centre.process` at [src/net/thread.rs:552](../../src/net/thread.rs)), pushing spatialised quintets to playout ([src/net/thread.rs:604](../../src/net/thread.rs)). The convolver is a partitioned FFT convolution over the BRIR impulse response ([src/audio/convolve.rs](../../src/audio/convolve.rs)). **Decode therefore happens before spatialisation**, so any spectral damage a codec does is baked into the signal the HRTF/BRIR sees — codec bandwidth and quality directly bound the achievable spatial fidelity.

Two consequences frame the whole choice:
- Any codec must accept a fixed per-frame sample count. The current "flush only full 10 ms frames, drop the sub-frame EOF remainder" wart ([TODO.md](../../TODO.md), headless bullet) becomes a codec-framing decision (pad-to-frame vs a smaller allowed frame size).
- The header is 22 B per datagram regardless of payload; at 10 ms that is 17.6 kbps of pure overhead per stream, which matters a lot once the payload shrinks from ~1,920 B (PCM) to tens of bytes (Opus).

### 2. Codec landscape for interactive speech (2026)

#### Opus
Hybrid of SILK (LPC, speech) and CELT (MDCT, music/low-delay), switching or combining per frame ([Wikipedia/Opus](https://en.wikipedia.org/wiki/Opus_(audio_format))). Frame sizes 2.5/5/10/20/40/60 ms; bandwidths up to fullband (20 kHz at 48 kHz sample rate); BSD-style royalty-free licence. Transparent for mono speech well below 32 kbps fullband; the 1.5 work makes it "perfectly usable down to 6 kb/s" wideband with NoLACE ([opus-1.5 demo](https://opus-codec.org/demo/opus-1.5/)).

**libopus 1.5 (2024-03)** added: Deep Redundancy (DRED), Deep PLC, low-bitrate speech enhancement (LACE/NoLACE), AVX2/Neon optimisations, 4th/5th-order ambisonics ([release](https://opus-codec.org/release/stable/2024/03/04/libopus-1_5.html)). **libopus 1.6 (2025-12-15), 1.6.1 (2026-01-13)** added: a wideband→fullband bandwidth-extension module, 96 kHz "Opus HD", improved DRED, a 24-bit API, fixed-point improvements ([release](http://opus-codec.org/release/stable/2025/12/15/libopus-1_6.html); tags confirmed via the xiph/opus GitHub tag list).

Loss-recovery ladder, from the primary demo page ([opus-1.5 demo](https://opus-codec.org/demo/opus-1.5/)):
- **Deep PLC** — decoder-side neural concealment, no extra bits, no added latency; needs decoder complexity ≥ 5; ~1% of a laptop core at high loss.
- **In-band FEC (LBRR)** — SILK re-sends each speech frame once at reduced quality inside the *next* packet; the decoder recovers a single lost packet at the cost of one packet of look-ahead in the jitter buffer.
- **DRED** — a rate-distortion-optimised neural redundancy that packs up to ~1 s of history into each packet for ~12–32 kbps overhead; recovers long bursts; still non-standardised as of 1.5 and gated behind `OPUS_SET_DRED_DURATION` (10 ms redundant frames) ([encoder ctls](https://opus-codec.org/docs/opus_api-1.5/group__opus__encoderctls.html)). Adds decoder latency because it front-loads future audio.

Latency (authoritative, [Wikipedia/Opus](https://en.wikipedia.org/wiki/Opus_(audio_format)) citing Valin/Maxwell/Terriberry/Vos, AES135, 2013): default algorithmic delay 26.5 ms = 20 ms frame + 5 ms SILK look-ahead + 1.5 ms resampling. CELT active adds 2.5 ms look-ahead + 4 ms SILK-sync delay. **RESTRICTED_LOWDELAY removes the 4 ms sync delay and disables SILK, giving the 5.0 ms minimum** (2.5 ms look-ahead over a 2.5 ms frame). Crucially, disabling SILK also disables in-band FEC and DRED (see Fit, §4).

#### Raw PCM — the "no codec" baselines
- **f32 (status quo):** 480 samples × 4 B + 22 B = 1,942 B/datagram at 48 kHz/10 ms; **exceeds the 1,500 MTU and fragments** ([src/net/protocol.rs:28](../../src/net/protocol.rs)). 1.55 Mbps/stream. Lossless, zero codec CPU, zero licence risk, no dependency.
- **s16:** 480 × 2 B + 22 B = **982 B — fits the MTU**. 768 kbps of payload/stream. Still lossless-to-16-bit (transparent for voice), still zero codec CPU. The only "compression" is halving the 32-bit capture to 16-bit — a trivial, well-understood conversion. Fails only on the 6-peer bandwidth budget (see §4).

#### G.722
ITU-T wideband sub-band ADPCM, 16 kHz sample rate (≈7 kHz audio band), 48/56/64 kbps, ~1.5 ms algorithmic delay, public domain, decades mature. Tiny CPU. But **wideband only** — it discards everything above ~7 kHz, which is where sibilance, "air", and the pinna cues the BRIR relies on live. Wrong for a hi-fi, spatially-rendered target. Rust: `ezk-g722` 0.1.1, `oxideav-g722` 0.0.7, and `audio-codec` 0.3.40 (all pure Rust; verified on the live index).

#### Codec2
Pure vocoder for 700–3200 bps, built for HF radio and extreme bandwidth scarcity; narrowband, characteristically synthetic timbre. Pure-Rust `codec2` 0.3.1 (updated 2026-07-17, 6 stars). Completely mismatched to a hi-fi goal; listed only for completeness.

#### Lyra v2 and neural codecs (EnCodec)
Lyra v2 (Google) targets 3.2/6/9.2 kbps using a SoundStream-style neural model; EnCodec (Meta) targets ~1.5–24 kbps general-audio neural coding. Both solve *bandwidth scarcity* — a problem Resonance does not have (the vision assumes a decent connection). They cost more CPU and latency than Opus and, at their design bitrates, do not target transparency. Rust presence is thin and immature: `encodec-rs` 0.1.4, `rlx-encodec` 0.2.11 (both recent, low adoption); no mature Lyra binding found (UNVERIFIED that a maintained one exists). Notably, Opus 1.5 already *absorbs* the useful neural ideas (Deep PLC, DRED, NoLACE) at the decoder without abandoning a standard, interoperable bitstream.

#### FLAC / lossless
Block-based lossless (~40–60% of PCM size for speech, so ~300–450 kbps here). Rust: `claxon` (decode), `flacenc` (encode). No PLC/FEC, framing latency from block sizes, and it buys nothing over s16 that Opus-at-high-bitrate doesn't buy more cheaply. Poor fit for lossy UDP.

#### ADPCM (G.726 / IMA)
~4 bits/sample, 4:1 on s16, so ~192 kbps at 48 kHz. Sample-by-sample, near-zero latency, trivial CPU. But audibly lossy, no PLC/FEC, and no standard fullband framing story. A "poor-man's PCM"; strictly dominated by Opus for this use.

### 3. Rust ecosystem, verified against the live index (2026-07-22)

FFI bindings to libopus:

| Crate | Latest | Released | Recent dl | libopus it builds | Build | Notes |
|---|---|---|---|---|---|---|
| `opus` (SpaceManiac) | 0.3.1 | 2026-01-03 | ~326k | **1.3** (via `audiopus_sys`) | cmake bundled / pkg-config | Mainstream, safe API; backend unmaintained since 2021 |
| `audiopus` | 0.3.0-rc.0 | 2021-04 | ~296k | 1.3 | same `audiopus_sys` | Stuck at rc since 2021; max stable 0.2.0 |
| `audiopus_sys` | 0.2.2 | 2021-04 | ~602k | **1.3** (git submodule) | cmake; static on macOS/Win, dynamic on Linux | README: "may not work" with non-1.3 |
| `magnum-opus` | 0.3.2 | 2020-06 | ~185 | via old `opusic-sys ^0.3` | — | Effectively abandoned |
| `opusic-sys` (DoumanAsh) | 0.7.3 | 2026-05-02 | ~238k | **1.6.1** | cmake bundled (default) / `$PATH`/`OPUS_LIB_DIR`; `OPUS_LIB_STATIC` | Actively maintained; current libopus |
| `opusic-c` (DoumanAsh) | 1.6.1 | 2026-04-27 | ~20k | 1.6.1 (via `opusic-sys`) | same | High-level safe layer over `opusic-sys` |
| `shiguredo_opus` | 2026.1.0 | 2026-03-31 | ~1.4k | tracks libopus | — | Apache-2.0, WebRTC-vendor bindings; 2 stars, new |
| `libopus_sys` (cijiugechu) | 0.4.0 | 2026-04-09 | ~81k | recent | — | Alternative sys crate; less adoption than opusic-sys |
| `opus-head-sys` (xnorpx) | 0.3.1 | 2026-07-11 | ~477 | recent | — | New, tiny adoption |

Pure-Rust:

| Crate | Latest | Released | Recent dl | Scope | Signals |
|---|---|---|---|---|---|
| `opus-rs` (restsend) | 0.1.23 | 2026-06-16 | ~63k | Encoder **and** decoder, ported from libopus 1.6 | Repo ~5 months old, 33 stars, licence NOASSERTION; self-claimed parity, no independent adoption evidence (UNVERIFIED) |
| `opus-decoder` (Rusopus) | 0.1.1 | 2026-03-12 | ~64k | **Decode only**, RFC-8251-conformant, no unsafe | New; decode-only rules it out for a symmetric peer |
| `audio-codec` (restsend) | 0.3.40 | 2026-06-30 | ~4.7k | Pure-Rust G.711/G.722/G.729/Opus collection | Opus via `opus-rs`; G.729 via `g729-sys`; 13 stars |

**How the leading FFI crates build libopus** (matters for macOS dev, Linux CI/containers, and static linking):
- `audiopus_sys` (under `opus`/`audiopus`) vendors xiph/opus as a git submodule fixed at a 2021 commit and builds it with cmake; it links **statically on macOS and Windows**, dynamically on Linux unless `musl`/the `static` feature/`OPUS_STATIC`. Falls back to `pkg-config` if present ([build.rs](https://github.com/lakelezz/audiopus_sys)). README states it targets **Opus 1.3** and "using an Opus other than version 1.3 may not work" — so 1.5/1.6 features are effectively out of reach through this crate.
- `opusic-sys` bundles **libopus 1.6.1** by default and builds via cmake (needs `cmake` on the build host); `default-features=false` switches to a `$PATH`/`OPUS_LIB_DIR` system lookup, with `OPUS_LIB_STATIC=true` forcing static linkage ([opusic-sys README](https://github.com/DoumanAsh/opusic-sys)). This is the clean path to a current libopus with a reproducible bundled build.

**API shape of the mainstream `opus` crate** (read from [src/lib.rs](https://github.com/SpaceManiac/opus-rs)): `encode_float`/`decode_float` (and `_vec` variants) — native f32, matching the pipeline; `decode_float(input, output, fec: bool)` where a null/empty packet drives PLC and `fec: true` reconstructs from the next packet's LBRR; `set_inband_fec(bool)`, `set_packet_loss_perc(i32)`, `set_dtx(bool)`, `set_complexity(i32)`, `set_bitrate`, `set_vbr`; `Application::{Voip, Audio, LowDelay}` (LowDelay = RESTRICTED_LOWDELAY); `Bandwidth::Fullband`. It does **not** expose `OPUS_SET_DRED_DURATION` (DRED is 1.5+, absent from its 1.3 backend). `opusic-c` exposes an equivalent surface over 1.6.1, including the newer ctls. Unsafe surface in all cases is the thin FFI shim; the Rust wrappers are safe.

**Dependency pinning convention:** Resonance adds crates with `cargo add` so the manifest pins the latest live-index version, and verifies API claims against resolved source in `~/.cargo/registry`, not memory ([AGENTS.md](../../AGENTS.md), Dependencies). Current manifest has no Opus dependency ([Cargo.toml](../../Cargo.toml)); `sonora` is already pulled via a pinned git rev, so a git/rev-pinned Opus crate would not be a new pattern.

### 4. Fit analysis

#### Frame size
Opus supports 2.5/5/10/20/40/60 ms; the pipeline's 10 ms is **Opus-native**, so adopting Opus needs no reframing — the send path already batches exactly `frame_len` samples ([src/net/thread.rs:353](../../src/net/thread.rs)). The open question is whether to *stay* at 10 ms or move to 20 ms. 20 ms halves packet rate (50/s vs 100/s), halving the 22-byte header tax and the IP/UDP/encryption per-packet overhead, at the cost of 10 ms more buffering delay. 10 ms keeps the current latency and framing.

#### Bitrate budget, 6-peer mesh
Full mesh with no multicast means each peer unicasts its stream to the other five, so **upstream = 5 × per-stream rate**. At 10 ms frames (100 datagrams/s), app-datagram = payload + 22 B header:

| Codec / mode | Payload/frame | Datagram | Fits 1,500 MTU? | Per-stream (app) | 6-mesh upstream (×5) |
|---|---|---|---|---|---|
| Raw f32 PCM (today) | 1,920 B | 1,942 B | **No — fragments** | ~1.55 Mbps | ~7.8 Mbps |
| Raw s16 PCM | 960 B | 982 B | Yes | ~0.79 Mbps | ~3.9 Mbps |
| Opus fullband 24 kbps | 30 B | 52 B | Yes | ~42 kbps | ~0.21 Mbps |
| Opus fullband 32 kbps | 40 B | 62 B | Yes | ~50 kbps | ~0.25 Mbps |
| Opus fullband 64 kbps | 80 B | 102 B | Yes | ~82 kbps | ~0.41 Mbps |
| Opus fullband 128 kbps | 160 B | 182 B | Yes | ~146 kbps | ~0.73 Mbps |

The vision's "~128 kbps to five peers ≈ 640 kbps upload" ([decisions.md](../decisions.md) §5) matches the 128 kbps row once the header is included. For mono speech, 32–64 kbps fullband Opus is already transparent, so the realistic mesh upstream is **0.25–0.4 Mbps** — an order of magnitude under s16 and two under f32. At 10 ms the 22-byte header is 42% overhead at 24 kbps; 20 ms frames or a slimmer header (drop `rate` when fixed at 48 kHz, shrink `epoch`/`sequence`) claw that back — a natural companion change to the framing-wart rework.

#### MTU and encryption headroom
Only s16 and every Opus setting fit the 1,500 MTU. Real wire adds ~28 B IPv4+UDP, and the deferred encryption rung ([TODO.md](../../TODO.md); [2026-07-15_webrtc-transport.md](2026-07-15_webrtc-transport.md) §7) adds an AEAD tag + nonce (~16–24 B). Opus datagrams stay tiny with vast headroom; s16 at 982 B still fits with ~500 B to spare; f32 is already over and fragments before any crypto overhead — fragmentation multiplies loss probability, which is precisely wrong for a lossy UDP call.

#### FEC/PLC/DRED interplay with the deferred jitter/PLC rung
Choosing Opus **folds most of the deferred PLC rung into codec configuration** instead of bespoke DSP:
- The current receiver compacts over sequence gaps with no concealment ([TODO.md](../../TODO.md), PLC bullet; behaviour visible in `forward_sequence_gap_compacts_without_silence` in [src/net/thread.rs](../../src/net/thread.rs)). With Opus, a detected gap becomes a `decode(fec)` / null-packet call — Deep PLC (1.5+) or CELT/SILK PLC (1.3) synthesises the missing frame.
- In-band FEC (LBRR) turns single-packet loss into a one-packet look-ahead in the jitter buffer — which the adaptive jitter buffer rung is building anyway.
- DRED (1.5+) extends that to burst loss for a modest bitrate premium.

The catch — and it is the pivotal knob — **FEC and DRED are SILK features**. The docs are explicit: enabling FEC makes Opus "automatically switch to SILK even at high rates to enable use of that FEC" ([encoder ctls](https://opus-codec.org/docs/opus_api-1.5/group__opus__encoderctls.html)). RESTRICTED_LOWDELAY disables SILK, so **CELT-only low-delay mode gives up in-band FEC and DRED**, keeping only CELT-side PLC. So the codec choice couples to the latency budget: hybrid VOIP (~26.5 ms, full loss toolkit) vs CELT-only low-delay (~2.5 ms, PLC only). Given a 30 ms playout prebuffer already exists ([src/tuning.rs:53](../../src/tuning.rs)) and network + jitter dominate mouth-to-ear latency, the extra ~21 ms of hybrid mode is a small fraction of the end-to-end budget and buys the loss recovery that a P2P internet call actually needs.

#### Complexity / latency knobs
`set_complexity(0..10)` trades encoder CPU for quality; decoder complexity ≥ 5 enables Deep PLC and ≥ 6 enables LACE ([opus-1.5 demo](https://opus-codec.org/demo/opus-1.5/)). On a macOS-first desktop target with five decoders running, complexity is not a constraint — Deep PLC is ~1% of a core, NoLACE ~0.15% ([opus-1.5 demo](https://opus-codec.org/demo/opus-1.5/)).

#### Spectral bandwidth and spatial fidelity
Because decode precedes BRIR convolution ([src/net/thread.rs:488](../../src/net/thread.rs)), the codec's audio bandwidth caps what the spatialiser can encode as localisation cues. Fullband Opus preserves the full 20 kHz; G.722/Codec2/low-bitrate Lyra do not, and would quietly cap the spatial hypothesis the whole project exists to test.

### 5. What comparable projects use (sceptical)

Opus is the default across interactive-voice projects, and the marketing-free evidence is the specs and source rather than the landing pages. **WebRTC** *requires* Opus (plus G.711 PCMA/PCMU) per RFC 7874 ([MDN, Codecs used by WebRTC](https://developer.mozilla.org/en-US/docs/Web/Media/Guides/Formats/WebRTC_codecs)). **Mumble** uses Opus as its voice codec, one Opus frame per UDP packet ([Mumble voice protocol](https://github.com/mumble-voip/mumble/blob/master/docs/dev/network-protocol/voice_data.md), via [2026-07-15_webrtc-transport.md](2026-07-15_webrtc-transport.md) §5). **Discord** publicly documents Opus for voice. **Zoom** is proprietary and does not publish its codec; third-party claims of a SILK-derived or custom codec are unverifiable and should be treated as such (UNVERIFIED). The pattern is real, but "everyone uses Opus" is a reason to look, not a proof it fits — the fit case above is what matters.

## Conventions & notable decisions

- Deps are added with `cargo add` (live-index pin) and API claims verified against resolved source, never memory ([AGENTS.md](../../AGENTS.md)). Git/rev pinning is already in use (`sonora`, [Cargo.toml](../../Cargo.toml)), so pinning an Opus crate by version or rev is idiomatic here.
- The wire protocol is hand-rolled little-endian with a version byte and per-type validation ([src/net/protocol.rs](../../src/net/protocol.rs)); a codec swap is a payload-format change behind the existing `Packet::Audio` boundary, and the version byte gives a clean migration lever.
- Latency is a first-class but non-absolute pillar, weighed case by case ([vision.md](../vision.md) pillar 6) — which is exactly the posture the SILK-vs-CELT tradeoff needs.

## Comparison

| Codec / option | Bandwidth | Transparent-speech bitrate | Algorithmic latency | CPU | Licence | Loss tools | Rust maturity | Fits MTU @10ms | Verdict for Resonance |
|---|---|---|---|---|---|---|---|---|---|
| **Opus (hybrid VOIP)** | Fullband 20 kHz | ~24–64 kbps | ~26.5 ms (tunable) | Low–moderate | BSD, royalty-free | PLC + FEC + DRED | Mature FFI; current-libopus via `opusic-sys` | Yes (huge headroom) | **Best overall** |
| Opus (CELT low-delay) | Fullband 20 kHz | ~32–64 kbps | ~2.5–5 ms | Low–moderate | BSD | PLC only (no FEC/DRED) | same | Yes | Best if latency must be minimal |
| Raw s16 PCM | Full | 768 kbps (lossless) | ~0 (framing only) | ~0 | n/a | none | n/a (built-in) | Yes | Fine interim; fails 6-peer budget |
| Raw f32 PCM (today) | Full | 1.55 Mbps (lossless) | ~0 | ~0 | n/a | none | n/a | **No — fragments** | Status quo; not a destination |
| G.722 | 7 kHz wideband | 48–64 kbps | ~1.5 ms | Very low | Public domain | none | Pure-Rust crates exist | Yes | Kills hi-fi + spatial cues |
| Codec2 | Narrowband | 0.7–3.2 kbps | tens of ms | Low | LGPL | none | `codec2` pure Rust | Yes | Wrong goal entirely |
| Lyra v2 / neural | up to fullband | 3.2–9.2 kbps | ~20 ms+ | High (ML) | mixed | model-dependent | Immature | Yes | Solves a problem we don't have |
| FLAC / lossless | Full | ~300–450 kbps | block-dependent | Moderate | BSD | none | `claxon`/`flacenc` | borderline | No PLC/FEC; no win over Opus-hi |
| ADPCM (G.726/IMA) | rate-dependent | ~192 kbps | ~0 | Very low | free | none | thin | Yes | Audibly lossy; dominated by Opus |

In prose: the field collapses fast against Resonance's actual constraints. **Bandwidth-limited codecs (G.722, Codec2, low-bitrate Lyra) are disqualified by the hi-fi pillar and, more sharply, by the fact that decode feeds a BRIR convolver — narrowband audio cannot carry the high-frequency cues spatialisation depends on.** **Neural codecs (Lyra, EnCodec) optimise for a bandwidth scarcity the project explicitly does not have**, at a latency, CPU, and Rust-maturity cost that buys nothing; and Opus 1.5 already internalises their best decoder-side ideas. **Lossless (FLAC) and ADPCM add nothing over the two lossless PCM baselines or over high-bitrate Opus**, while giving up loss concealment. That leaves the honest two-horse race: **raw PCM vs Opus.**

Raw **s16** PCM is genuinely attractive as a *stepping stone*: it fits the MTU, needs no encode/decode, no new dependency, no C toolchain, and is transparent for voice. Its two failures are decisive at the target: **~3.9 Mbps upstream for a 6-peer mesh** (six times an Opus budget, above the vision's own ~640 kbps figure and hostile to real uplinks) and **nothing to offer the loss-concealment, FEC, DTX, and VAD rungs** — every one of those becomes bespoke DSP that Opus provides off the shelf. f32 today additionally fragments every packet, which is the worst possible property on lossy UDP.

**Opus wins because it is the only option that satisfies hi-fi (fullband), low latency (tunable 2.5–26.5 ms), and the 6-peer bandwidth budget simultaneously, while turning four deferred rungs (PLC, adaptive redundancy, DTX, and — via LBRR look-ahead — part of the jitter buffer) from bespoke DSP into codec configuration.**

## Recommendation

**Adopt Opus. Bind to current libopus (1.6.x) via `opusic-sys` (with `opusic-c` as the safe layer, or a thin local wrapper), not the mainstream `opus` crate.**

Rationale:
1. **Codec: Opus, no serious contender.** It is the only fullband, low-latency, royalty-free, battle-tested interactive-speech codec, and it is what every comparable project ships. It fits the MTU with huge headroom, hits the 6-peer budget at ~0.25–0.4 Mbps upstream, and keeps the pipeline's native 10 ms framing.
2. **Binding: `opusic-sys`/`opusic-c` targeting libopus 1.6.1.** The mainstream `opus` crate is safe and proven and exposes everything the *1.3* API offers, but its `audiopus_sys` backend is unmaintained since 2021 and pinned to libopus 1.3 — so it cannot give Deep PLC or DRED, the exact features that make the deferred PLC/redundancy rungs cheap. `opusic-sys` bundles 1.6.1 via cmake (reproducible, no system dependency by default) and is actively maintained. This matches the "pin the latest from the live index, verify against source" convention ([AGENTS.md](../../AGENTS.md)). Add it with `cargo add opusic-c` and confirm the resolved API in `~/.cargo/registry` before wiring it in.
   - *Fallback:* if the cmake/bundled build proves painful in Linux CI or the extra ctls aren't needed yet, `opus` (SpaceManiac) is the low-risk default and the version byte in the protocol makes a later migration clean. Do **not** adopt a pure-Rust encoder (`opus-rs`) yet — too young, adoption and licence unverified — though it is worth re-checking in a few months if removing the C toolchain becomes valuable.
3. **Configuration: start in hybrid VOIP mode, fullband, VBR, ~32–48 kbps, in-band FEC on, complexity ~7–10, decoder complexity ≥ 5 for Deep PLC.** Accept the ~26.5 ms algorithmic delay: it is dwarfed by network + the existing 30 ms prebuffer, and it is the price of FEC/DRED, which a real P2P internet call needs more than it needs the last 20 ms. Expose the application mode as a tuning knob so the low-latency experiment can flip to RESTRICTED_LOWDELAY (CELT-only, ~2.5 ms) and measure the tradeoff directly — a natural fit for the vision's toggle-and-measure methodology ([decisions.md](../decisions.md) §11).
4. **Sequence the framing rework with the codec.** The codec rung is where the sub-frame-EOF wart and the fat 22-byte header get revisited ([TODO.md](../../TODO.md)). Feed the encoder fixed frames (pad the trailing remainder with silence, or use a shorter allowed frame size for the tail), and slim the header once the payload is tens of bytes. Consider 20 ms frames for the 6-peer mesh to cut per-packet overhead, gated on a latency measurement.
5. **Defer DRED.** Turn it on later if measured loss on real networks warrants it; it is a config flag on the same 1.6 binding, so choosing this binding now keeps that door open at zero extra integration cost.

## Key references

- [src/net/protocol.rs:4](../../src/net/protocol.rs), [:28](../../src/net/protocol.rs) — 22-byte header, f32 LE payload, 100 ms cap; the codec swap boundary.
- [src/net/thread.rs:353](../../src/net/thread.rs), [:415](../../src/net/thread.rs), [:488](../../src/net/thread.rs), [:552](../../src/net/thread.rs) — send-path framing and decode-then-convolve ingress; why codec bandwidth bounds spatial fidelity.
- [src/tuning.rs:57](../../src/tuning.rs), [:53](../../src/tuning.rs) — 10 ms frame, 30 ms prebuffer.
- [src/audio/convolve.rs](../../src/audio/convolve.rs) — the BRIR convolver the decoded audio feeds.
- [vision.md](../vision.md) pillars 2/6, [decisions.md](../decisions.md) §5/§11, [TODO.md](../../TODO.md) — hi-fi, latency, mesh budget, deferred PLC/jitter/VAD/encryption rungs.
- [2026-07-15_webrtc-transport.md](2026-07-15_webrtc-transport.md) — transport decisions and the shallower Opus-in-Rust survey this doc extends.
- [libopus 1.5 release](https://opus-codec.org/release/stable/2024/03/04/libopus-1_5.html) and [demo](https://opus-codec.org/demo/opus-1.5/), [libopus 1.6 release](http://opus-codec.org/release/stable/2025/12/15/libopus-1_6.html) — DRED, Deep PLC, NoLACE, BWE; verified 2026-07-22.
- [Opus encoder ctls (1.5 API docs)](https://opus-codec.org/docs/opus_api-1.5/group__opus__encoderctls.html) — FEC-needs-SILK, DRED_DURATION, application modes.
- [Wikipedia: Opus](https://en.wikipedia.org/wiki/Opus_(audio_format)) (citing Valin et al. AES135) — 26.5 ms default / 5 ms minimum latency breakdown.
- [MDN: Codecs used by WebRTC](https://developer.mozilla.org/en-US/docs/Web/Media/Guides/Formats/WebRTC_codecs) — RFC 7874 mandates Opus.
- Crates (crates.io/GitHub, verified 2026-07-22): [`opus`](https://github.com/SpaceManiac/opus-rs) 0.3.1, [`audiopus_sys`](https://github.com/lakelezz/audiopus_sys) 0.2.2 (libopus 1.3), [`opusic-sys`](https://github.com/DoumanAsh/opusic-sys) 0.7.3 / [`opusic-c`](https://github.com/DoumanAsh/opusic-c) 1.6.1 (libopus 1.6.1), [`opus-rs` (restsend)](https://github.com/restsend/opus-rs) 0.1.23, `opus-decoder` 0.1.1, [`audio-codec`](https://github.com/restsend/audio-codec) 0.3.40, `codec2` 0.3.1.
