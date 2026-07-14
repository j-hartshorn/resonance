# Plan: Spatial perceptual test — Phase 2: BRIR spatialisation and render toggle

## Source

- Spec: `docs/2026-07-13_spatial-perceptual-test/spec.md`, Phase 2.
- Builds on the merged Phase 1 (`phase-1_plan.md`): repeatable `--input-file`, voice-mix loading, dry-sum playback, voices in the participants panel.

## Acceptance criteria

- Over wired stereo headphones, `resonance --input-file alice.wav --input-file bob.wav --input-file carol.wav` plays the voices from distinct frontal directions (seats −30°, +30°, −60° in CLI order); spatial is the default mode.
- `[s]` in settings cycles spatial → centred → dry → spatial mid-playback with no click and no loudness jump; the three mode buffers are RMS-matched offline per the spec's Calibration section.
- A mode switch crossfades linearly over ~10 ms; requests during an active fade never interrupt it — they coalesce to the latest and take effect when the fade completes. Mode changes while not playing simply select the buffer the next playback reads.
- Playback reaches `Ended` at the shared buffer end — longest voice plus the BRIR tail — in every mode, so the room tail plays out before `[p] replay` reappears.
- Each voice's participants line carries its seat label; the settings panel shows `[s] render: <mode>` on the voice-mix path only. In mic-only and lone-stereo runs the line is absent, `s` does nothing, and the lone-stereo output stays bit-for-bit unchanged (regression-tested).
- `assets/brir/` holds five vendored stereo IR WAVs plus a NOTICE with the CC BY-SA attribution, source URL/size/SHA-256, upstream commit, speaker→seat mapping as found in the file, and per-WAV SHA-256s. The extraction script re-runs reproducibly, verifies the source hash, and refuses a mismatch.
- The audio callbacks gain no locks, allocation, or logging — mode buffers are pre-rendered before the stream starts; the crossfade is arithmetic over pre-allocated buffers.

## Overall validation

- `cargo test` — full suite green, including regenerated layout snapshots.
- `uv run scripts/extract_brirs.py` (with the cached SOFA present) — regenerates byte-identical WAVs and NOTICE.
- Manual, on wired headphones: the spec's Demonstration section — three voices converse from distinct directions; `s` mid-overlap flips to centred (voices collapse to one frontal point, same room) and dry (flat), no loudness jump, no click; panel shows names with seat labels; replay after the tail.
- Manual regression: `cargo run -- --input-file music-stereo.wav` — the AEC music demo behaves exactly as today, no `[s]` line.

## Planning context

- Phase 1 landed: `audio::mix` (dry sum + `PEAK_CEILING` in `src/tuning.rs`), multi-voice loading in `src/audio/playback.rs` with `voices` on the handle, `○ <stem>` participant lines. Exact seams referenced below are as of phase 1's merge; the implementer re-checks line numbers.
- `PreparedClip::from_reader` decodes and resamples any WAV from a `Read + Seek` source (`src/audio/clip.rs:52`) — embedded IR bytes via `Cursor` reuse the whole decode/resample path; stereo is accepted.
- The `Renderer` owns the sample buffer and playhead; `render_at` handles state transitions, `render_playing` walks frames and feeds the visual and stereo reference taps (`src/audio/playback.rs:268-374`); device-channel fan-out in `write_frame` (`src/audio/playback.rs:376`). The `State` atomic in `Shared` demonstrates the u8-repr atomic pattern to copy for the mode selector (`src/audio/playback.rs:66-105`).
- `test_playback` constructs handle + renderer without cpal (`src/audio/playback.rs:481`); phase 2 extends it (or adds a sibling) to build mode-buffer renderers.
- Settings toggles: `[v]`/`[e]` in `App::on_key` gated on `View::Settings` and `!error_observable()` (`src/app.rs:178`, `:193`, `:136`); settings lines render as `[x] name: value` (`src/ui/settings.rs:43`). Convention: UI reads per-frame snapshots, never live atomics (`docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md`) — the app owns the displayed mode and writes it through to the renderer's atomic.
- The participants panel renders `○ <stem>` voice lines (phase 1); seat labels append to those lines. At the 100×30 wide layout the panel has 16 content cells: `○ alice R30°` fits at 12; long stems truncate as today. The settings panel at 100×30 has 16 content cells too, so `[s] render: spatial` truncates there (as `[v] visual: spectrum` already does); the full line fits at the existing 125-column fixture size.
- BRIR provenance, selection, and verification rules are pinned in the spec's "BRIR data" section — source URL, 674,116,862 bytes, SHA-256 `42fcadd1...9cd53f`, upstream commit, positions read from `EmitterPosition` metadata rather than trusted from labels, ± mirror check, WAV channel 1 = left ear. The cached file sits at `~/.cache/resonance/bbcrdlr_all_speakers.sofa`.
- The SOFA file is HDF5 (MultiSpeakerBRIR, `Data.IR` shaped [M, R, E, N]). No pure-Rust HDF5 reader is proven against this convention (`sofar` targets SimpleFreeFieldHRIR-style files, unverified for emitter-dimensioned data; the `hdf5`/`netcdf` crates are FFI needing system libraries — the toolchain tax this project avoids). The emitter metadata was already verified with h5py.
- `rustfft` is already a dependency (`Cargo.toml`); offline convolution needs no new crates. IRs: 16,384 samples @ 48 kHz (341 ms), five stereo pairs ≈ 640 KB as 32-bit float WAVs.
- Decisions at plan level (within the spec's contract):
  - **Extraction script is Python**: `scripts/extract_brirs.py` with PEP 723 inline metadata (h5py, numpy, soundfile), run via `uv run`, with the script lockfile from `uv lock --script` committed. Dev-time only — nothing at build or run time touches Python. Rust alternatives rejected: FFI HDF5 crates re-impose the toolchain tax on anyone re-running the script; `sofar`'s MultiSpeakerBRIR support is unverified. (Confirmed with a second opinion; the counter-argument — a second ecosystem in the repo — is bounded by the lockfile and the script's one-off nature.)
  - **Vendored IR WAVs are 32-bit float stereo @ 48 kHz**, full 16,384 frames, no trimming — lossless from the SOFA data; `PreparedClip` decodes float32 natively. Filenames follow the upstream BS.2051 speaker names: `assets/brir/M+000.wav`, `M+030.wav`, `M-030.wav`, `M+060.wav`, `M-060.wav` — the script's outputs, the NOTICE's hash list, and `include_bytes!` paths all use these.
  - **Toggle semantics are defer-and-coalesce**: one atomic holds the requested mode (written by the app, displayed by the UI); the callback never interrupts an active fade and starts a new one on completion if requested ≠ current. Audio converges to the display within ≤ 2 fades. (Spec wording updated to match, 2026-07-14.)
  - **Energy normalisation target is unit energy** (sum of squares over both channels = 1 per seat pair, after resampling); absolute level is fixed later by RMS matching, so the target value only needs to be common.
  - **Mode buffers are interleaved stereo `Vec<f32>`**, dry stored with L = R, all three exactly `longest_voice_frames + ir_frames − 1` long, one shared playhead in frames.
  - **Seat labels**: SOFA positive azimuth = listener's left (spec), so the fill order −30, +30, −60, +60, 0 labels as `R30°`, `L30°`, `R60°`, `L60°`, `0°`, appended to the participant line as `○ <stem> <label>`.
  - **Crossfade contract**: a `src/tuning.rs` constant of 10 ms, converted at construction to `N = max(1, round(rate × 0.010))` frames. Over a fade the new buffer's weight at 0-based fade frame `i` is `(i+1)/N` (old weight `1 − (i+1)/N`): the frame before the fade is 100% old, the final fade frame is 100% new, steps are equal — no discontinuity sample. A fade truncated by buffer end just ends with playback; `Ended` timing is unchanged. `[p]` start/replay clears any fade state and latches current = requested at frame zero — replay never fades.
  - **Phase 1's ceiling-on-dry rule is superseded** on the voice-mix path by the spec's three-buffer calibration (shared final peak factor); the pure sum and ceiling helpers from `audio::mix` are reused by the calibration step.
  - New modules: `src/audio/brir.rs` (embedded IR decode, resample, normalise, seat mapping and labels) and `src/audio/spatial.rs` (offline convolution, three-mode pre-render, calibration).
  - RMS is computed over all samples of both channels of the full buffer (spec); "all-silent dry buffer" means exactly zero RMS — skip matching, leave all scales at 1.

## Tasks

### Task 1: Extraction script and vendored BRIR assets

**Changes** — `scripts/extract_brirs.py` (PEP 723 metadata + committed `scripts/extract_brirs.py.lock` from `uv lock --script`). Interface: `uv run scripts/extract_brirs.py [sofa-path]`, defaulting to `~/.cache/resonance/bbcrdlr_all_speakers.sofa`; a missing file aborts with the pinned source URL and an exact `curl -o` fetch command (no auto-download — 674 MB). Behaviour, in order, aborting non-zero without writing anything on any failure:

- Verify the file's byte size and SHA-256 against the spec's pinned values.
- Assert `EmitterPosition` metadata declares spherical degrees; select emitters whose azimuth is within ±0.5° of each of {−30, +30, −60, +60, 0} at elevation within ±0.5° of 0 — exactly one emitter per target, else abort.
- Select the measurement at head orientation 0° from the listener orientation metadata — exactly one, else abort — and extract each emitter's stereo IR pair (receiver order taken from the file's metadata; output channel 1 = left ear).
- Mirror check per ± pair, with onset defined as the first sample whose |value| ≥ 10% of that channel's peak: a left-seat IR must have a strictly earlier left-ear onset and strictly greater left-ear energy (sum of squares) than its right ear, and the mirrored seat the converse; any tie fails.
- Write five 32-bit float stereo WAVs to `assets/brir/` plus the NOTICE (attribution, source URL/size/hash, upstream commit, emitter→seat mapping actually found, per-WAV SHA-256s).

Committed outputs: the five WAVs and NOTICE.

**Tests** — the script is its own test harness (hash gate, metadata assertions, mirror check — it fails loudly rather than writing bad assets); no cargo tests this task. Reproducibility is the check: a second run produces byte-identical files.

**Files** — Create: `scripts/extract_brirs.py`, `scripts/extract_brirs.py.lock`, `assets/brir/*.wav` (5), `assets/brir/NOTICE`.

**Verification** — `uv run scripts/extract_brirs.py` — writes the five WAVs and NOTICE, prints the verified hashes and the emitter→seat mapping; a second run leaves `git status` clean. `cp ~/.cache/resonance/bbcrdlr_all_speakers.sofa /tmp/corrupt.sofa && truncate -s 1000000 /tmp/corrupt.sofa && uv run scripts/extract_brirs.py /tmp/corrupt.sofa` — exits non-zero (size gate), writes nothing.

### Task 2: Embedded IRs load, resample, and normalise

**Changes** — `src/audio/brir.rs`: the five WAVs embedded with `include_bytes!`; each decodes through `PreparedClip::from_reader` at the device rate (resampling when it differs from 48 kHz), then is energy-normalised to unit energy over both channels — resample first, then normalise, per the spec's Calibration order. Seat assignment: a function mapping N voices (1–5) to the fill order −30°, +30°, −60°, +60°, 0° with each seat's IR and label (`R30°`, `L30°`, `R60°`, `L60°`, `0°`).

**Tests** (`src/audio/brir.rs`, unit) — red first: all five embedded IRs decode as stereo with 16,384 frames at 48 kHz; after preparation at 48 kHz every seat pair has unit energy (within float tolerance); preparation at 44.1 kHz resamples (frame count changes) and still yields unit energy — pinning normalise-after-resample; seat assignment for 1, 2, and 5 voices yields the spec's prefix of the fill order with the right labels *and the matching seat's IR data* — the pair returned for `R30°` is the −30° seat's prepared IR, not merely any IR with the right label (two voices → `R30°`, `L30°`).

**Files** — Create: `src/audio/brir.rs`; Modify: `src/audio/mod.rs`.

**Verification** — `cargo test` — green.

### Task 3: Offline three-mode pre-render with calibration

**Changes** — `src/audio/spatial.rs`: FFT convolution via `rustfft` (offline, allocation unconstrained), and a pre-render function taking the decoded voices, their prepared seat IRs, and the 0° seat's prepared IR (needed for centred whether or not the 0° seat is filled) and returning three interleaved-stereo buffers of identical length (`longest + ir − 1`): dry (mono sum, L = R), spatial (Σ voice ⊛ seat IR), centred (mono sum ⊛ 0° IR). Calibration per the spec: spatial and centred each RMS-matched to dry (skip when dry RMS is zero; a zero-RMS spatial or centred buffer keeps a factor of 1 — no division by zero, no NaN), then one shared factor bringing the peak across all three to the ceiling when exceeded.

**Tests** (`src/audio/spatial.rs`, unit) — red first: convolving with a unit impulse IR reproduces the input; a delayed impulse shifts content by the delay; all three buffers have the exact expected length; **seat routing**: with distinct per-seat IRs (unit impulses at distinct delays, distinct L/R weights) and voices that are single impulses at distinct positions, the spatial buffer equals the interleaved sum of each voice convolved with *its assigned* seat IR — a build that routes every voice through 0° or swaps the ± seats fails on delay or channel weighting; centred equals the sum of per-voice convolutions at the 0° seat within tolerance (linearity, the spec's identical-pipeline claim); after calibration the three buffers' RMS values are equal within tolerance; when the joint peak exceeds the ceiling all three scale by the same factor (cross-mode sample ratios preserved) and the peak lands on the ceiling; below-ceiling content is untouched by the final factor; all-silent voices produce silent buffers with no NaN; a silent spatial/centred buffer alongside a non-silent dry one (synthetic zero IR) stays finite.

**Files** — Create: `src/audio/spatial.rs`; Modify: `src/audio/mod.rs`.

**Verification** — `cargo test` — green.

### Task 4: Renderer plays mode buffers with a click-free toggle

**Changes** — The voice-mix path's renderer holds the three mode buffers, one shared frame playhead, and a requested-mode `AtomicU8` (default spatial, u8-repr pattern as `State`); the lone-stereo legacy path keeps the existing single-buffer code untouched. `Playback::start` builds the buffers via tasks 2–3 before the stream starts. Frames read from the current mode's buffer; when requested ≠ current and no fade is active, a linear crossfade runs between the two sample-aligned buffers per the pinned crossfade contract (the `src/tuning.rs` constant is the duration; the frame count `N` derives at construction); an active fade is never interrupted, and on completion a new fade starts if requested moved again. While not playing, mode changes take effect silently for the next play. Mono devices get the L/R average; wider devices get L/R in the first two channels; visual and reference taps carry the frames actually rendered, crossfades included. `Ended` fires at the shared buffer end. `PlaybackHandle` gains a way to request a mode; the test seam gains construction of mode-buffer renderers.

This task owns the supersession of phase 1's voice-mix behavioural pins: the loader-to-renderer test re-points to dry mode with `Ended` at `longest + ir − 1` (its exact-sum assertion survives — a below-joint-ceiling dry buffer is the untouched sum); the lone-mono-above-ceiling test re-points to the calibration's shared factor (observable as the dry buffer's peak landing on the ceiling); the loading path stops applying phase 1's ceiling-on-dry rule, and `audio::mix`'s ceiling helper is either reused by the calibration step or deleted with its direct tests — no dead code left.

**Tests** (`src/audio/playback.rs`, unit via the test seam) — red first: a fresh voice-mix renderer with no request plays the spatial buffer (the default is renderer-side, not just displayed); each mode renders its own buffer's samples; a switch mid-play produces exactly the pinned lerp sequence (`(i+1)/N` weights) over `N` frames, then the target buffer — no discontinuity sample; a switch requested fewer than `N` frames before buffer end fades until the end and `Ended` fires at the unchanged frame; a second request during the fade does not alter the in-flight fade and is honoured immediately after it completes (coalesced: only the latest wins after two quick requests); a request while `Ready`/`Ended` renders the new mode from frame zero on the next play with no fade; `Ended` at `longest + ir − 1` frames in every mode; replay restarts at frame zero with current latched to requested and no fade; the reference tap carries the crossfaded stereo frames and the visual tap their mono average; mono-device output is the L/R average; existing legacy-path renderer tests stay green unmodified.

**Files** — Modify: `src/audio/playback.rs`, `src/tuning.rs`.

**Verification** — `cargo test` — green. Manual: a two-voice run on headphones sounds spatialised by default and survives rapid `s`-mashing without clicks (wired through in task 5; until then exercised by tests only).

### Task 5: `[s]` toggle and seat labels in the UI

**Changes** — `App` owns the displayed render mode (default spatial); `s` in settings, on the voice-mix path only, with no observable error, cycles spatial → centred → dry and writes through to the handle; all other conditions leave the key inert, matching `[v]`/`[e]`. `PlaybackView` gains the mode and per-voice seat labels; `Settings` renders `[s] render: <mode>` after the `[e]` line only when voices exist; `Participants` renders `○ <stem> <label>`. Snapshots regenerate for voiceful fixtures.

**Tests** — red first at each layer:

- `src/app.rs` (unit): `s` in settings cycles through all three modes and wraps; `s` in controls view is inert; `s` under each observable error is inert — a latched mic error, a pre-frame mic error (`OnceLock` set, not yet latched), and a playback `Error` state (mirroring the existing `[v]` inertness tests) — with neither the displayed mode nor the handle's requested mode changing; `s` on mic-only and on an empty-voices (lone-stereo) handle is inert and shows no mode; repeat/release inert; the accepted mode is written through to the handle (observable via the seam) and survives independently of playback state.
- `src/ui/settings.rs` (unit): voice-mix view shows `[s] render: spatial` (and `centred`/`dry` when cycled); lone-stereo and mic-only views have no `[s]` line.
- `src/ui/participants.rs` (unit): voices render `○ alice R30°` / `○ bob L30°` in order; a long stem still truncates on one line.
- `src/ui/layout.rs` (unit + snapshots): a voiceful `ui::render` at the 125-column fixture size shows the seat labels and the full `[s] render: spatial` line (at 100×30 it truncates like `[v] visual: spectrum` already does); regenerate snapshots via `INSTA_UPDATE=always cargo test`, diff limited to voiceful fixtures.

**Files** — Modify: `src/app.rs`, `src/ui/settings.rs`, `src/ui/participants.rs`, `src/ui/layout.rs`, `src/audio/playback.rs` (view data threading), `src/ui/snapshots/*` (regenerated).

**Verification** — `cargo test` — green. Manual: the full Demonstration run from Overall validation, plus the lone-stereo regression run.
