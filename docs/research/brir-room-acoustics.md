# Research: room acoustics for binaural rendering - BRIR datasets, synthetic alternatives, evidence

Researched 2026-07-13 against live dataset pages, crate sources, and literature for the spatial perceptual test spec. Headline: for static seats + speech + separability-first, per-seat BRIR convolution beats HRTF-plus-synthetic-room - simpler code, measured realism, and you *choose* a dry room instead of designing one. The real decision-making is licensing and azimuth-grid fit.

## 1. BRIR datasets

| Dataset | URL | Format | Azimuth grid | Room / RT60 | Licence | Size |
|---|---|---|---|---|---|---|
| **ASH Listening Set** | [github.com/ShanonPearce/ASH-Listening-Set](https://github.com/ShanonPearce/ASH-Listening-Set) | 2-ch WAV (24-bit, 44.1 kHz) per azimuth | Mostly exact multiples of 30° or finer (verified below) | 35 rooms, RT60 **0.235-0.54 s** ([wiki table](https://github.com/ShanonPearce/ASH-Listening-Set/wiki/Room-and-Measurement-Summary)) | **CC BY-NC-SA 4.0** - non-commercial only | Repo ≈1.93 GB; a single room is a few MB |
| **SADIE II** (BRIR part) | [york.ac.uk/sadie-project](https://www.york.ac.uk/sadie-project/database.html) | SOFA + WAV, 44.1/48/96 kHz | 50-point Lebedev grid - not aligned to round azimuths | RT60 not stated on database page (needs [Armstrong et al. 2018](https://www.mdpi.com/2076-3417/8/11/2029)) | **Apache 2.0** | BRIR zips on Zenodo |
| **BBC/Salford `bbcrd-brirs`** | [github.com/bbc/bbcrd-brirs](https://github.com/bbc/bbcrd-brirs) | SOFA (MultiSpeakerBRIR); README also mentions static/dynamic WAVs but the data server no longer lists them (verified 2026-07-13 - only `sofa/` remains) | **32 loudspeaker azimuths matching ITU-R BS.2051** (0°, ±30°, ±60°, ±90°, ±110°, ±135°, 180°, ...), fixed listener | BBC R&D listening room, Salford, **ITU-R BS.1116-compliant** (dry by construction); Neumann KU100 dummy head; speakers level-aligned ±0.1 dB and pre-equalised/time-aligned at 2 m reference; IRs truncated to **2¹⁴ = 16384 samples @ 48 kHz = 341 ms** ([README](https://github.com/bbc/bbcrd-brirs)) | **CC BY-SA 4.0** - commercial OK, share-alike | Repo 862 MB; SOFA fetched via `get_sofa_files.sh` from data.bbcarp.org.uk |
| **BBC/Salford `SBSBRIR`** | [bbc.co.uk/rd/publications/sbsbrir](https://www.bbc.co.uk/rd/publications/sbsbrir) | SOFA | Samples **listener position** for a fixed layout - wrong axis for fixed-listener/varying-source | Salford BS.1116 room | Unconfirmed | ~900 MB per SOFA file - impractical |
| **AIR (Aachen, RWTH IKS)** | [iks.rwth-aachen.de](https://www.iks.rwth-aachen.de/en/research/tools-downloads/databases/aachen-impulse-response-database/) | MATLAB `.mat` + WAV | Azimuth-varying BRIRs from v1.1 | Office/meeting/lecture rooms + one very reverberant church (avoid) | **MIT** per bundled licence | 175 MB zip ([OpenSLR mirror](https://openslr.org/20/)) |
| **TU Ilmenau (rooms)** | [sofacoustics.org](https://sofacoustics.org/data/database/tu-ilmenau%20(rooms)/) | SOFA | Listener (x,y) position sampling - wrong axis | Not stated | Not stated | 22-23 MB per listener-position file |
| **BBC Maida Vale** | [sofacoustics.org](https://sofacoustics.org/data/database/bbc%20maida%20vale/) | SOFA, 3rd-order Ambisonic captures | N/A - not per-azimuth stereo BRIRs | Studio | Not checked | 33 MB-1.2 GB per file - wrong data shape |

Note: ASH's rooms are themselves sourced from TU Berlin, WDR, Salford, Rostock, TU Ilmenau, Surrey, and RWTH Aachen, plus synthetic rooms (R18-R35) - several primary-source leads are already folded into ASH in convolution-ready WAV form.

### Verified: ASH azimuth grid

File listing for Room R01 ("Room Calypso", TU Berlin, RT60 0.306 s) via the GitHub contents API:

```
BRIR_R01_C1_E0_A0.wav, A25, A30, A35, A40, A45, A60, A90,
A110, A120, A135, A150, A180  (+ mirrored negative azimuths)
```

Round 30°/60°/90° points are present natively.

### Verified: ASH BRIR length (parsed an actual WAV header)

```
RIFF: PCM, 2 ch, 44100 Hz, 24-bit, data = 132300 bytes
→ 132300 / (2 × 3) = 22050 samples = 500.0 ms exactly
```

Deliberately truncated "just enough room" IRs, not full-decay captures.

### Verified: SADIE II anechoic HRIRs vs BRIRs are distinct products

The sofacoustics.org SADIE mirror is 256-tap FIR (5.3 ms at 48 kHz - anechoic); the database page separately states "BRIRs were measured for each subject for a 50pt Lebedev Grid Configuration". Both Apache-licensed.

## 2. IR length and real-time cost

`sofar`'s `render::Renderer` implements uniformly-partitioned convolution (Wefers 2015, cited in [the crate docs](https://docs.rs/sofar/latest/sofar/render/index.html)). Reading [`render.rs`](https://github.com/andreiltd/sofar/blob/main/src/render.rs) confirms: all buffers allocated once in `build()`; `process_block` touches only pre-allocated slices. [`filter.rs`](https://github.com/andreiltd/sofar/blob/main/src/filter.rs): `Filter` is a plain struct (`left: Box<[f32]>, right: Box<[f32]>, ldelay, rdelay`) - **buildable directly from a hound-loaded WAV**, no SOFA file required.

Back-of-envelope, 6 sources × 500 ms stereo BRIR @ 48 kHz, partition 64:

```
N = 24000 samples, B = 64, P = ceil(24000/64) = 375
FFT size 2B = 128 → ~448 complex-mult-equivalent ops/FFT
Per source per block: 448 + 2 × (375×65 + 448) ≈ 50,894 ops
Blocks/sec = 750 → per source ≈ 38.2 M ops/s → 6 sources ≈ 229 M ops/s
≈ 1.4 GFLOP/s
```

Comfortably real-time on any modern laptop (arithmetic, not a measurement).

## 3. Synthetic alternative A - image-source / shoebox crates

Searched crates.io (`image source`, `room acoustics`, `shoebox`, `ism`, `raytracing audio`):

- **`goonj`** - description promises image-source/ray-tracing/DWM/FDTD, GPL-3.0. Disqualifying on reading the README: the implementation was ported to a bespoke language ("Cyrius"); the Rust crate is a frozen "parity oracle" shell.
- **`autoeq-roomsim`** - part of `sotf`, GPL-3.0-or-later, 60 downloads, Jan 2026. Real Rust but young, copyleft, real-time suitability unconfirmed.
- **`oximedia-spatial`** - enormous scope claims, 5 months old, unproven (see crate research doc).
- **`rconvolve`** - convolution utility, not a room model.

**No maintained pure-Rust image-source crate exists worth trusting.** Hand-rolling is the realistic synthetic path: mirror-image method for first/second-order reflections (closed-form geometry), each reflection re-spatialised through the HRTF pipeline as a delayed/attenuated copy - 18-36 extra short convolutions for 6 sources, cheap by the maths above.

## 4. Synthetic alternative B - algorithmic reverb send

| Crate | Version | Updated | Downloads | Licence | Notes |
|---|---|---|---|---|---|
| [`freeverb`](https://crates.io/crates/freeverb) | 0.2.0 | 2025-10-29 | 4,472 | MIT | Tiny classic Schroeder/Moorer freeverb. |
| [`fundsp`](https://crates.io/crates/fundsp) | 0.23.0 | 2026-01-07 | 176,768 | MIT/Apache-2.0 | Confirmed via [`prelude.rs`](https://github.com/SamiPerttu/fundsp/blob/master/src/prelude.rs): four stereo reverbs (`reverb_stereo` 32-ch FDN, `reverb2_stereo`, `reverb3_stereo` allpass-loop, `reverb4_stereo`), all parameterised by RT60 directly. |

### Is a shared reverb send acceptable for externalisation? Evidence:

- **Schneiderwind, De Sena & Neidhardt, Acta Acustica 2026** ([full text](https://acta-acustica.edpsciences.org/articles/aacus/full_html/2026/01/aacus250056/aacus250056.html)): an "Orig_early" condition (original early reflections, **no late tail at all**) showed *no significant externalisation difference* from full BRIRs; externalisation robust for RT60 deviations 50-200% of the original room (~0.2-0.8 s around a 0.4 s room). Early reflections do the externalisation work; the tail needn't be accurate.
- **Catic et al., JASA 2015** ([abstract](https://pubs.aip.org/asa/jasa/article/138/2/1154/916197/)): monaural reverb cues sufficed to externalise a *lateral* source, but a *frontal* source needed genuinely binaural reverberation cues. Caveat for seats near 0°.
- **Engel, IntechOpen 2022** ([chapter](https://www.intechopen.com/chapters/80155)): review of binaural reverberation rendering trade-offs - cited from abstract only.

Practical read: per-source spatialised early reflections carry externalisation; a single shared FDN tail on top is acceptable practice.

## 5. Speech intelligibility vs reverb

- **ANSI/ASA S12.60** mandates RT60 ≤ 0.6 s for classrooms under 10,000 ft³, specifically for speech intelligibility ([Armstrong summary](https://www.armstrong.com/en-us/articles/classroom-acoustics-ansi-standard.html), [Larson Davis](https://www.larsondavis.com/learn/building-acoustics/ansi-standards-for-classroom-acoustics)).
- **Bronkhorst 2015**, the standard cocktail-party review ([PMC](https://pmc.ncbi.nlm.nih.gov/articles/PMC4469089/)), cites **Lavandier et al., JASA 2012** ([DOI](https://doi.org/10.1121/1.3662075)) for quantitative reverberation-vs-multi-talker-intelligibility curves (not fetched).
- Combined with Schneiderwind 2026: the sweet spot for "externalised but separable" is roughly **RT60 0.25-0.5 s**. All candidate rooms sit inside it.

## 6. Ranked recommendation (static seats, speech, separability-first, pure Rust)

1. **Per-seat BRIR convolution, ASH rooms** - driest verified rooms (R04 Salford 0.256 s; R01 0.306 s; R24 0.332 s; R32 0.35 s), native round azimuths, plain WAVs. Caveat: **CC BY-NC-SA** - non-commercial only.
2. **If commercial-safe licensing required: `bbcrd-brirs` (CC BY-SA) or SADIE II BRIRs (Apache-2.0)** - bbcrd gives fixed-listener ~30°-spaced azimuths in a purpose-built dry room, IRs pre-truncated to 341 ms; SADIE II has the most permissive licence but a Lebedev grid not aligned to round azimuths and undocumented room RT60.
3. **Hand-rolled image-source early reflections + `fundsp` FDN tail** - licence-clean, fully tunable, more code; evidence says early reflections are where the payoff is.

Not recommended: SBSBRIR / TU Ilmenau room sets (wrong axis of variation), BBC Maida Vale (ambisonic captures), AIR (no clean per-azimuth documentation, headline room is a church).

### Gaps flagged, not guessed

- SADIE II BRIR room RT60 - needs the Armstrong et al. 2018 paper.
- Lavandier et al. 2012 - seen as citation only.
- Catic 2015 and Engel 2022 - abstract-level only.
- No hardware benchmark of 500 ms-filter convolution was run - the 1.4 GFLOP/s figure is arithmetic.
