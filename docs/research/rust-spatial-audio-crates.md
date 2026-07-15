# Research: Rust HRTF / binaural spatialisation crates

Researched 2026-07-13 against live crates.io/docs.rs/GitHub pages for the spatial perceptual test spec. Conclusion in brief: `sofar` (pure-Rust SOFA loader + partitioned convolution, rewritten FFI-free in March 2026) and the older `hrtf` crate are the credible real-time options; everything else is FFI, abandoned, or unverifiable. The spec ultimately needed neither - pre-rendering made offline convolution with the existing `rustfft` sufficient - but this survey stands for the rung that introduces live sources.

## 1. The `hrtf` crate (mrDIMAS / Fyrox)

- **Version**: 0.8.1, published 2023-10-17 - no release since, but 9 versions total and it's the most-downloaded crate in this space by a mile: **597,519 all-time downloads** ([crates.io](https://crates.io/crates/hrtf)).
- **Maintenance signal**: no direct commits since the 0.8.1 bump (repo: [github.com/mrDIMAS/hrtf](https://github.com/mrDIMAS/hrtf), last commit Oct 2023, 97 stars). But it's not abandoned in practice - `fyrox-sound` (the Fyrox game engine's audio crate, 76K downloads, **updated March 2026**) depends on it, and a brand-new crate, `firewheel-ircam-hrtf` (0.4.0, Jan 2026), is a thin wrapper putting the same crate's IRCAM data into the [Firewheel](https://github.com/BillyDM/Firewheel) audio-graph engine. So the code is still being exercised in production in 2026, just not itself iterated on.
- **Pure Rust, no FFI.** Dependencies: `byteorder`, `rubato` (resampling), `rustfft` ([docs.rs](https://docs.rs/hrtf/latest/hrtf/)).
- **Licence**: MIT (crate). HRIR data is IRCAM's LISTEN database - see §6 for the licence text, which permits commercial use.
- **API shape**: not a single "HrtfProcessor::process(mono) -> stereo" call - it's a stateful, frame-history-aware design.
  - `HrirSphere::from_file(path, sample_rate)` loads a **custom binary sphere format** (a triangulated mesh of measurement points, each carrying left/right IRs), auto-resampling to your target rate.
  - `HrtfProcessor::new(hrir_sphere, interpolation_steps, block_len)` - built once, holds the whole sphere.
  - Per block: `processor.process_samples(HrtfContext { source, output, new_sample_vector: Vec3, prev_sample_vector: Vec3, prev_left_samples, prev_right_samples, new_distance_gain, prev_distance_gain })`. It **sums into** `output` (mix-in design) and needs the *previous* frame's direction vector and left/right sample history to interpolate smoothly - so per-voice state has to be carried across callbacks ([HrtfProcessor docs](https://docs.rs/hrtf/latest/hrtf/struct.HrtfProcessor.html)).
- **Block processing model**: overlap-save convolution in the frequency domain via `rustfft` ([module docs](https://docs.rs/hrtf/latest/hrtf/)).
- **HRIR data source**: [mrDIMAS/hrir_sphere_builder](https://github.com/mrDIMAS/hrir_sphere_builder) - a C++ tool (last touched Nov 2021) that converts the **IRCAM LISTEN HRTF database** into the crate's `.bin` sphere format. Usefully, the repo ships **pre-converted `.bin` files** in `hrtf_base/IRCAM/`, so you don't need to run the C++ builder yourself - just pick a subject's `.bin`. Format is documented (header + triangle indices + per-vertex XYZ + left/right IR floats), 15° azimuthal resolution.
- **Known quality complaint, documented by the author**: audible "buzzing"/clicks on *fast-moving* sound sources, from phase discontinuities between blocks when direction changes rapidly (reproducible with a 440 Hz sine sweeping around the listener). Crossfade is the suggested fix, not yet built in ([README](https://github.com/mrDIMAS/hrtf#known-problems)). Irrelevant to fixed seats - it only bites on continuous movement.

## 2. `audionimbus` (Steam Audio Rust bindings)

- **Version**: 0.15.0, 2026-07-04, tracks Steam Audio 4.8.1. 29 versions published, roughly monthly cadence since it first appeared (0.10 → 0.15 across Oct 2025-Jul 2026) - **actively, seriously maintained** ([crates.io](https://crates.io/crates/audionimbus)).
- **Licence**: dual MIT/Apache-2.0 for the Rust crate. The underlying Steam Audio SDK was open-sourced by Valve under **Apache-2.0 in Feb 2024** ([Phoronix](https://www.phoronix.com/news/Steam-Audio-SDK-Fully-Open), [Valve's LICENSE.md](https://github.com/ValveSoftware/steam-audio/blob/master/LICENSE.md)).
- **FFI burden**: real FFI (`audionimbus-sys` binds Steam Audio's C API, needs Clang), but the pain is smaller than webrtc-audio-processing's meson/ninja tax because the `auto-install` feature **downloads a prebuilt `libphonon.dylib`** (~180MB) rather than compiling C++ from source ([README](https://crates.io/crates/audionimbus)). Still an opaque native binary blob at runtime, which cuts against the pure-Rust preference.
- **API sketch** (from the crate's own example): `Context::default()` → `Hrtf::try_new(&context, &audio_settings, &HrtfSettings::default())` → `BinauralEffect::try_new(...)` → build an `AudioBuffer` over your mono `&[f32]` slice → `BinauralEffectParams { direction, interpolation, spatial_blend, hrtf, peak_delays }` → `binaural_effect.apply(...)`, writing **deinterleaved** stereo. No SOFA file needed - Steam Audio ships a built-in generic HRTF.
- **Ecosystem signal**: already the substrate for `bevy_steam_audio` and `petalsonic`. The older `steam-audio` wrapper by aceeri (untouched since Jan 2025) looks superseded.
- **Verdict**: solid, well-maintained, low-tax FFI - but still FFI, and Steam Audio's scene/occlusion/reverb machinery is overkill for 6 static azimuths.

## 3. `ambisonic` crate

- **Version**: 0.4.1, last released **2021-02-17**, last commit 2021-02-18 - **abandoned for 5+ years** ([crates.io](https://crates.io/crates/ambisonic), [GitHub](https://github.com/mbillingr/ambisonic)).
- Its README advertises an "HRTF" renderer alongside a plain "Stereo" (ambisonic-panning) renderer, but its `Cargo.toml` has **no FFT or HRIR-data dependency at all** - only `cpal >=0.12,<=0.13`, `rodio >=0.12,<=0.13`, `rand`, `rand_distr` ([Cargo.toml](https://github.com/mbillingr/ambisonic/blob/master/Cargo.toml)). Whatever its "HRTF" renderer does, it's not backed by the `hrtf` crate, SOFA, or any measured dataset found.
- **Architecture mismatch**: it's a *push*-model library - `AmbisonicBuilder::default().build()` spawns and owns its own rodio/cpal output stream. Bolting it onto an app that owns a cpal callback means two output pipelines, plus a pin to cpal/rodio versions from ~2020.
- **Not recommended.**

## 4. Newer pure-Rust crates

### `sofar` - pure-Rust SOFA reader + HRTF renderer (top real-time pick)

- **v0.3.0**, released 2026-03-14, dependency bumps through 2026-05-31; commits as recent as 2026-06-22 ([crates.io](https://crates.io/crates/sofar), [GitHub](https://github.com/andreiltd/sofar), 19 stars).
- Started as a `libmysofa` FFI wrapper, but 0.3.0 is a **breaking rewrite** - commit "`feat!: rewrite libmysofa in Rust (#5)`". Confirmed via `Cargo.toml`: dependencies are `arrayvec`, `bitflags`, `log`, `miniz_oxide`, `realfft`, `rubato`, `thiserror`, `winnow` - **zero C/FFI**. `libmysofa-sys` is kept only for regression tests comparing output against the original C implementation.
- **Licence**: dual MIT/Apache-2.0.
- **API sketch** ([docs.rs](https://docs.rs/sofar/0.3.0/sofar/)):
  ```rust
  let sofa = sofar::reader::OpenOptions::new()
      .sample_rate(44100.0)
      .open("my.sofa")?;
  let mut filter = sofar::filter::Filter::new(sofa.filter_len());
  sofa.filter(1.0, 0.0, 0.0, &mut filter);   // cartesian metres, interpolated
  let mut render = sofar::render::Renderer::builder(sofa.filter_len())
      .with_sample_rate(44100.0)
      .with_partition_len(64)
      .build()?;
  render.set_filter(&filter)?;
  render.process_block(&input, &mut left, &mut right)?;
  ```
  `Filter` exposes `left`/`right` IRs and `ldelay`/`rdelay` (ITD in seconds) as plain fields, and is buildable by hand - the SOFA reader is bypassable. `Renderer` uses uniformly-partitioned convolution (`realfft`), pre-allocated in the builder; reading `render.rs` shows no allocation in `process_block`'s hot path. Block length must be a multiple of `partition_len`. A cpal example ships in the repo (`cpal ^0.17` is dev-dependency only).
- **Caveats**: young rewrite (~4 months), thin docs (33% documented), small community. The maintainer runs SOFA-compatibility integration tests against the reference C output.

### `sofa-reader` (from `sotf`)

- **v0.1.6**, 2026-05-14 ([crates.io](https://crates.io/crates/sofa-reader)). Split from [`pierreaubert/sotf`](https://github.com/pierreaubert/sotf) (GPL-3.0). Nearest-neighbour lookup only, no interpolation, **no convolution engine**. Less turnkey than `sofar`.

### `firewheel-ircam-hrtf`

- **v0.4.0**, Jan 2026 ([crates.io](https://crates.io/crates/firewheel-ircam-hrtf)). Thin adapter wrapping the `hrtf` crate's IRCAM data as a Firewheel node. Only useful if adopting the whole Firewheel graph engine.

### `petalsonic`

- **v0.5.0**, 2026-06-06 ([crates.io](https://crates.io/crates/petalsonic)). Nice real-time-safe three-thread architecture (explicitly no allocations/locks in the callback path) - worth reading as a reference design - but its spatialisation is `audionimbus`/Steam Audio underneath, so it inherits the FFI + 180MB download. 1 star, single developer, `TODO.md` in repo.

### `voirs-spatial` and `oximedia-spatial` - flagged, not recommended

- `voirs-spatial` 0.1.0-rc.1: "production-ready, enterprise-grade" claims (32+ sources, CUDA/Metal, neural HRTF, console optimisation) on a first RC with ~1,300 downloads; README installs a version that doesn't match crates.io's max published - docs and releases out of sync.
- `oximedia-spatial` 0.1.8: binaural renderer uses a **self-generated "synthetic HRTF database (120 measurements)"** - not measured data - and its licence is stated as "All rights reserved", not open source despite being on crates.io.

### Ruled out by name (false positives in search)

- **`bs2b`** - Bauer stereo-to-binaural crossfeed; no azimuth positioning.
- **`vbap`** - loudspeaker amplitude panning, not binaural.
- **`rsofa`** / **`sofars`** - Standards Of Fundamental Astronomy (astronomy), same acronym, unrelated.

## 5. Hand-rolled ITD+ILD panning - credibility

For lateral discrimination in the horizontal plane, credible with a caveat. Rayleigh duplex theory (ITD below ~1.5 kHz, ILD above) holds; azimuth localisation is far more robust than elevation across the literature ([Carlini et al. 2024](https://www.frontiersin.org/journals/psychology/articles/10.3389/fpsyg.2024.1408073/full); [Majdak, DAFx10 tutorial](https://dafx10.iem.at/proceedings/papers/Majdak_DAFx10_Tutorial4.pdf)). The catch is **front-back confusion**: an ITD/ILD pair is ambiguous across the interaural axis (cone of confusion), and only pinna spectral cues - present in measured HRTFs/BRIRs - resolve it ([Zhang & Hartmann 2009, JASA](https://pmc.ncbi.nlm.nih.gov/articles/PMC2814998/)). If seat azimuths avoid mirror pairs, hand-rolled panning is a legitimate dependency-free fallback; don't expect it to resolve true front/back ambiguity.

## 6. HRIR datasets

| Dataset | Licence | Format | Size | Notes |
|---|---|---|---|---|
| **MIT KEMAR** (1994) | Attribution-only, commercial fine ([sound.media.mit.edu](https://sound.media.mit.edu/resources/KEMAR.html)) | Own format; SOFA mirror at [sofacoustics.org](http://sofacoustics.org/data/database/mit) | ~200 KB-1.4 MB compressed | Smallest by far; 710 positions, 44.1 kHz. |
| **SADIE II** (York, v2-2 2024) | **Apache-2.0** ([york.ac.uk/sadie-project](https://www.york.ac.uk/sadie-project/database.html)) | WAV + SOFA, 44.1/48/96 kHz | Per-subject zips | Two dummy heads at 1° resolution (8,802 points), 18 humans at 5-10°. Best licence/quality trade-off. |
| **HUTUBS** (TU Berlin, 2019) | CC BY 4.0 ([depositonce](https://depositonce.tu-berlin.de/items/dc2a3076-a291-417e-97f0-7697e332c960)) | SOFA | HRIRs.zip 1.27 GB (96 subjects) | Too large to ship whole; cherry-pick one subject. |

For the `hrtf` crate specifically, its own pre-converted **IRCAM LISTEN** `.bin` spheres in [hrir_sphere_builder/hrtf_base/IRCAM](https://github.com/mrDIMAS/hrir_sphere_builder/tree/master/hrtf_base/IRCAM) are the path of least resistance. IRCAM's licence on the SOFA re-release: "permission to use materials ... for any purpose - educational, research or commercial", credit requested ([sofacoustics mirror metadata](http://bili2.ircam.fr/SimpleFreeFieldSOS/LISTEN/COMPENSATED_INTERPOLATED/88200/IRC_1009_I_SOS12_88200.sofa.info)).

## Ranked recommendation (for real-time use)

1. **`sofar` + a SADIE II subject's SOFA (or MIT-KEMAR SOFA mirror)** - pure Rust, MIT/Apache-2.0, pre-allocate-once API matching a no-alloc callback. Risk: young rewrite, thin docs; budget an allocation-guard test around `process_block`.
2. **`hrtf` crate + pre-converted IRCAM `.bin`** - battle-tested (597K downloads), MIT, pure Rust; its known moving-source artefact is irrelevant to fixed seats. More manual per-voice state.
3. **`audionimbus`** - only if requirements grow beyond fixed-azimuth binaural enough to justify FFI.
4. **Hand-rolled ITD+ILD** - fast dependency-free v0 if seats avoid front-back mirror pairs.
5. **`ambisonic`** - not recommended (abandoned, unverified HRTF, wrong architecture).

Avoid: `petalsonic`, `voirs-spatial`, `oximedia-spatial`, `bs2b`, `vbap`.
