# Plan: Spatial perceptual test — Phase 1: Synced multi-voice mix

## Source

- Spec: `docs/2026-07-13_spatial-perceptual-test/spec.md`, Phase 1.

## Acceptance criteria

- `resonance --input-file alice.wav --input-file bob.wav` (2–5 mono WAVs) plays all voices in sample-aligned sync as one equal-weight sum, identical in both ears, through the existing `[p]` play / `playing` / `[p] replay` lifecycle. Playback ends when the longest voice ends.
- The dry sum is scaled by one global factor to the −1 dBFS peak ceiling only when its peak exceeds the ceiling; otherwise samples pass through untouched.
- A single mono WAV takes the same voice-mix path (a one-voice mix).
- A single stereo WAV keeps today's passthrough bit-for-bit, including no ceiling scaling (regression-tested at the loading function — the ceiling is applied at load, not in the renderer).
- A sixth `--input-file` is a parse-time usage error: exit 2, message plus usage line, before any audio startup.
- A stereo file among multiple files is a start-up playback error naming that file: exit 1, before the TUI.
- Decode failures surface in CLI order — the first failing file is the one reported (exit 1).
- The participants panel lists each voice's file stem in CLI order under `◉ you`; mic-only and lone-stereo runs list none. No seat labels yet (spec Phase outline).
- The audio callbacks gain no locks, allocation, or logging — the mix is fully computed before the stream starts.

## Overall validation

- `cargo test` — full suite green, including regenerated layout snapshots.
- Manual: `cargo run -- --input-file a.wav --input-file b.wav` — both voices audible together in sync, panel lists both stems, `[p] replay` after the longer ends. `cargo run -- --input-file music-stereo.wav` — the AEC music demo behaves exactly as today. `cargo run -- --input-file a.wav --input-file a.wav --input-file a.wav --input-file a.wav --input-file a.wav --input-file a.wav` — usage error, exit 2.

## Planning context

- `Launch::Playback` carries one `PathBuf` (`src/cli.rs:38`); the duplicate-flag rejection to remove is `src/cli.rs:12-22`, the usage string `src/cli.rs:4` (also duplicated in the test module, `src/cli.rs:68`). `main` matches the variant and calls `Playback::start` (`src/main.rs:23`), exiting 1 on `PlaybackError` before the TUI.
- `Playback::start` opens the device first (rate needed for resampling), then decodes the clip (`src/audio/playback.rs:132-186`); clip errors wrap path context via `PlaybackError::Clip` (`src/audio/playback.rs:21`, message at `:32`). Multi-file decode keeps this order: device errors still precede file errors.
- `PreparedClip::from_path` decodes and offline-resamples one WAV to the device rate (`src/audio/clip.rs:47`), rejecting >2 channels (`src/audio/clip.rs:58`) and empty files; `channels()`, `frames()`, `into_samples()` expose the decoded buffer (`src/audio/clip.rs:104-118`). Stereo is accepted per-file, so the voices-must-be-mono rule is a new check above `PreparedClip`, applied only when more than one file is given.
- The `Renderer` walks one interleaved buffer; a mono buffer duplicates across device channels, taps `[s, s]` stereo reference frames and a mono visual feed (`src/audio/playback.rs:376-399`) — exactly the spec's "identical in both ears" dry rendering. Phase 1 therefore feeds the mixed mono buffer through the untouched renderer; no renderer changes.
- `test_playback` constructs a `Renderer` from raw samples without cpal (`src/audio/playback.rs:481`); renderer-level regression tests drive it directly.
- `PlaybackHandle` carries `file_name` for the settings panel (`src/audio/playback.rs:194`, rendered at `src/ui/settings.rs:43`); `basename` at `src/audio/playback.rs:473`.
- `PlaybackView` is the per-frame view struct (`src/ui/layout.rs:16-22`), built in `App::playback_view` (`src/app.rs:124`), threaded through `ui::render` (`src/ui/layout.rs:107`) into `Settings`; `Participants` today takes only `LatencyView` (`src/ui/layout.rs:129`, `src/ui/participants.rs:13-16`) — task 4 adds the voices threading.
- The participants panel renders `◉ you` plus two dimmed latency lines (`src/ui/participants.rs:24-28`); it spans the full column height in both layouts, so up to five extra lines need no layout maths. Settings sanitises metadata to one line via `single_line` (`src/ui/settings.rs:61`); voice stems reuse that treatment.
- 18 insta snapshots (`src/ui/snapshots/`); regenerate with `INSTA_UPDATE=always cargo test`, then review the diff by hand (per `docs/2026-07-13_aec-and-latency/phase-1_plan.md`).
- Tuning constants live in `src/tuning.rs` as documented `pub const`s; the peak ceiling joins them.
- The binary-level integration test (`tests/cli.rs`) covers parse-time errors only — decode-path errors need an output device, absent on CI, so they're covered at the extracted-function level instead.
- Decisions at plan level (within the spec's contract):
  - `Launch::Playback` carries `Vec<PathBuf>` in CLI order (1–5 entries). Repeated paths are allowed — deduplication is the material author's business, same stance as duplicate stems.
  - A literal `--input-file` where a value is expected remains "Missing value for --input-file." (today it's misreported as a duplicate); the sixth file reports "At most five --input-file arguments are allowed." (capitalised with trailing period, matching the existing message style); the usage line becomes `Usage: resonance [--input-file FILE]...`.
  - Loading is one per-file pass in CLI order: each file decodes, then (when more than one file was given) is checked for the mono rule. The first file to fail either check is the one reported, whatever the failure kind.
  - `PlaybackHandle::file_name` holds the first path's basename on every path (its only UI use with multiple voices disappears in task 4 when settings switches to `files: N`).
  - Task 1's mix function and `PlaybackHandle::voices` are read only by tests until later tasks wire them; transient dead-code warnings on `cargo build` mid-branch are expected and acceptable.
  - Voice names are file stems (`Path::file_stem`, lossy), carried on `PlaybackHandle` as `voices: Vec<String>` in CLI order — non-empty exactly on the voice-mix path, empty on lone-stereo. The single-voice case keeps `file_name` for the settings `file:` line.
  - With multiple voices the settings `file:` line becomes `files: N` — the participants panel is the answer key for names, and the narrow settings panel can't list five stems.
  - Participants voice lines render as `○ <stem>` after the two latency lines, undimmed (they're content, not diagnostics); `◉` stays reserved for the local participant.
  - Voices shorter than the longest are zero-padded — by summing only while they last; the mix length is the longest voice's frame count.

## Tasks

### Task 1: Dry-sum mix with peak-ceiling protection

**Changes** — A new `audio::mix` module: a pure function summing N mono voice buffers (equal weight, per-sample from index 0, output length = longest input) and applying the ceiling rule — one global scale factor to bring the peak to the ceiling when it exceeds it, no change otherwise. `PEAK_CEILING` (−1 dBFS as linear amplitude) documented in `src/tuning.rs`.

**Tests** (`src/audio/mix.rs`, unit) — red first: two voices sum per-sample; a shorter voice contributes zeros past its end and the output has the longest length; one voice passes through identically; a sum peaking above the ceiling is scaled so its peak equals the ceiling and relative sample ratios are preserved; a sum at or below the ceiling is bit-identical (no scaling); an all-silent sum stays silent; opposite-phase voices cancel to zero.

**Files** — Create: `src/audio/mix.rs`; Modify: `src/audio/mod.rs`, `src/tuning.rs`.

**Verification** — `cargo test` — green.

### Task 2: Playback loads multiple voices into the mix

**Changes** — `Playback::start` takes an ordered slice of paths. Each decodes via `PreparedClip` in CLI order, first failure reported through the existing `PlaybackError::Clip` path. One stereo file alone keeps today's construction unchanged — same buffer, no mix step, no scaling. Otherwise every file must be mono: a stereo file among multiple yields a new `PlaybackError` variant naming that file (exit-1 path, message in the style of the existing errors). The mono voices are mixed (task 1) and the renderer is constructed over the mixed mono buffer exactly as it is for a mono clip today (`PreparedClip`'s fields are private — the renderer needs a small construction seam for a raw mono buffer, as `test_playback` already demonstrates). `PlaybackHandle` gains `voices: Vec<String>` (stems, CLI order; empty on the lone-stereo path). The loading-and-validation step is an extracted function testable without cpal (paths + target rate in, prepared buffers or error out). `main.rs` wraps its single path in a slice for now.

**Tests** — red first at the extracted function (temp-dir WAVs written with hound):

- `src/audio/playback.rs` (unit): two mono files at different lengths load into a mix of the longest length; a lone stereo file returns the legacy passthrough shape (stereo buffer, no voices); a lone stereo file whose peak exceeds the ceiling loads bit-identically — no scaling on the legacy path; a stereo file among two names that file in the error; the first failing file in CLI order is the one reported, for a decode failure and for a mixed case (stereo at position one, undecodable at position two reports the stereo error); a lone mono file is a one-voice mix with its stem as the single voice; a lone mono file whose peak exceeds the ceiling loads scaled — the voice-mix path, not legacy passthrough; two differently named files yield both stems in CLI order and `file_name` = the first path's basename.
- Loader-to-renderer (`src/audio/playback.rs`, loading function + renderer over its output buffer): two voices of different lengths whose sum stays below the ceiling load and render the exact per-sample sum on a stereo device — duplicated L/R frames, zero-padding audible as silence after the shorter voice ends, `Ended` at the longest voice's frame count, replay restarting from the summed frame zero. This pins the wiring end to end; task 1's tests pin only the pure mixer.
- Renderer-level regression (`src/audio/playback.rs`, via `test_playback`): a stereo buffer renders bit-for-bit as today (existing tests already pin this — they must stay green unmodified).

**Files** — Modify: `src/audio/playback.rs`, `src/main.rs`.

**Verification** — `cargo test` — green, existing renderer and AEC-reference tests untouched.

### Task 3: Repeatable `--input-file` end to end

**Changes** — `cli::parse` accepts up to five `--input-file` occurrences, accumulating paths in CLI order into `Launch::Playback(Vec<PathBuf>)`; a sixth is a usage error ("At most five --input-file arguments are allowed."); a missing value or a literal `--input-file` value stays "Missing value for --input-file."; the usage string gains `...`. `main.rs` passes the vector straight to `Playback::start`.

**Tests** — red first:

- `src/cli.rs` (unit): two and five files parse in CLI order; six files error with exit code 2 and the exact message-plus-usage report; one file still parses; the duplicate-flag tests are replaced by the new accumulation and missing-value behaviours (adjacent `--input-file --input-file` now reports a missing value); non-UTF-8 and dash-prefixed path tests stay green.
- `tests/cli.rs` (integration, binary): six files exit 2 with the usage error before audio startup; the existing adjacent-flag test updates to the missing-value message.

**Files** — Modify: `src/cli.rs`, `src/main.rs`, `tests/cli.rs`.

**Verification** — `cargo test` — green. Manual: the three Overall-validation runs behave as described (voices audible, legacy demo intact, six-file usage error).

### Task 4: Voices listed in the participants panel

**Changes** — `PlaybackView` gains `voices: &[String]`; `App::playback_view` fills it from the handle. `Participants` renders one `○ <stem>` line per voice after the latency lines, sanitised to a single line (`single_line` moves from `src/ui/settings.rs` to a crate-visible helper in `src/ui/mod.rs`, used by both widgets). `Settings` shows `files: N` instead of the `file:` line when there is more than one voice. Layout snapshots regenerate.

**Tests** — red first at the widgets:

- `src/ui/participants.rs` (unit, buffer render): two voices render as `○ alice` / `○ bob` in order after the latency lines; no voices renders exactly today's three lines; five voices all render; a stem with control characters renders sanitised on one line; voice lines are not dimmed.
- `src/ui/settings.rs` (unit): a single-voice view keeps `file: alice.wav`; a three-voice view shows `files: 3`; the lone-stereo view (empty voices) keeps `file:` unchanged.
- `src/app.rs` (unit): the view carries the handle's stems in order; mic-only builds no playback view (existing).
- `src/ui/layout.rs` (unit): `ui::render` with a two-voice `PlaybackView` shows `○ alice` / `○ bob` in order in the participants panel and `files: 2` (no `file:` line) in settings — pinning the render-to-widget bridge, which direct widget tests can't; one snapshot fixture gains voices so the voiceful layout is blessed.
- Snapshots (`src/ui/layout.rs`): regenerate via `INSTA_UPDATE=always cargo test`; existing fixtures carry empty voices so their snapshots should not change — only the fixture gaining voices produces a diff.

**Files** — Modify: `src/ui/participants.rs`, `src/ui/settings.rs`, `src/ui/layout.rs`, `src/ui/mod.rs`, `src/app.rs`, `src/audio/playback.rs` (the `test_playback` seam must construct handles with arbitrary voice lists so `src/app.rs` tests can build voiceful views; helper shape is implementation detail), `src/ui/snapshots/*` (regenerated).

**Verification** — `cargo test` — green. Manual: two-voice run lists both stems under `◉ you`; mic-only and lone-stereo runs show today's panel.

## Implementation notes (post-landing, for phase 2)

- The extracted loader is `load_source(&[PathBuf], u32) -> Result<Source, PlaybackError>` in `src/audio/playback.rs`; `Source` carries `samples`, `channels`, `voices`, `file_name`. The stereo-among-multiple error is `PlaybackError::StereoVoice(PathBuf)`.
- `audio::mix::mix` accumulates and applies the ceiling scale in f64, narrowing to f32 once — finite f32 sums can otherwise overflow to infinity, and f32 scaling can round the peak one ULP above `PEAK_CEILING`.
- `Renderer::new` takes raw `(samples, file_channels, ...)`; `PreparedClip::sample_rate()`/`frames()` and the `sample_rate` field lost their production callers and are gated `#[cfg(test)]` — un-gate them if phase 2's IR decode needs them.
- The voice-capable test seam is `test_playback_with_voices` (a sibling; `test_playback` delegates with empty voices).
