# Spec: Local WAV playback and overlay

## Context

Resonance currently opens the default microphone, pushes its first channel through a lock-free ring, analyses it as either a spectrum or scrolling amplitude history, and renders that single trace in the TUI (`src/audio/capture.rs:48-87`, `src/app.rs:107-150`). It has no audio-output path.

The project’s tracer-bullet ladder names local audio output as the next rung before any loopback networking (`docs/testing.md:60-62`). This slice proves that rung with a local WAV file: the user supplies one file at startup, opens the existing TUI, and presses `p` to hear it through the default output device.

Playback mode keeps the microphone live and turns the existing visual panel into a diagnostic overlay. Input and output are analysed independently, then drawn as two bottom-anchored bars in the same cells; shared cells use a third “combined” colour. This makes the new output path both audible and immediately inspectable without introducing spatialisation, mixing or networking.

## Goals

- `resonance --input-file FILE` validates and preloads one local mono or stereo WAV, opens the existing TUI, and leaves the current no-argument mic-only mode unchanged.
- Pressing `p` starts the file from the beginning when ready, is inert while playing, and replays from the beginning after EOF; playback is correctly paced by the output device and remains stoppable with `q`.
- Common uncompressed WAV data - integer PCM at 8/16/24/32 bits and 32-bit IEEE float - is normalised and resampled to the default output device’s rate before playback.
- Spectrum and amplitude modes independently analyse live microphone input and the audible file output, rendering input, output and combined cells in one overlaid panel with the fixed `tide` palette.
- Startup failures are reported before terminal initialisation; runtime mic and output failures latch independently so the healthy trace continues.
- Deterministic tests cover argument parsing, decoding/resampling, replay and EOF behaviour, channel routing, output tapping, app state, overlay cells and TUI snapshots without requiring audio hardware.

## Non-goals

- No spatialisation, centred/spatial toggle, participant mixing, networking, codec or encryption.
- No microphone sidetone: input and output combine visually only.
- No pause, seek, progress bar, looping, gain/volume control, playlist or file picker.
- No streaming decoder or support for compressed audio; whole-file startup memory and latency are accepted for short test clips.
- No input/output device selection, device recovery or hot switching.
- No headless mode, event log, WAV sink or general client-core `AudioSource`/`AudioSink` ports.
- No theme switcher or persistence. This slice defines the five supplied palettes in a small theme module, uses `tide`, and leaves selection UI to a separate spec.

## Key discoveries

- Startup currently has one hard-wired path: it opens microphone capture before terminal initialisation, then passes that concrete `Capture` into the app (`src/main.rs:7-19`). Playback mode therefore needs argument dispatch and file/output validation at the composition root, before Ratatui takes over the terminal.
- `Capture` already establishes the project’s hardware-audio conventions: default-device discovery, explicit sample-format dispatch, a retained CPAL stream, a lock-free visual ring and a latched runtime error (`src/audio/capture.rs:14-94`, `src/audio/capture.rs:104-143`).
- Audio data callbacks are deliberately push-only: no allocation, locks, logging or other blocking work (`docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md:5-10`). WAV I/O, decoding and resampling must therefore complete before the output stream starts; the output data callback may only inspect atomic state, copy/convert prepared frames, write silence and tap rendered samples. Its error callback likewise only sets an atomic failed state.
- `App` currently owns exactly one consumer, one `Visualiser`, one levels vector and one freeze latch (`src/app.rs:35-59`, `src/app.rs:107-123`). Independent input/output traces require paired analysis state and per-source failure state, while retaining one shared `VisualMode`.
- Both existing analysers already conform to the same push/tick interface (`src/dsp/mod.rs:4-14`). The dual-source change can compose two existing adapters rather than adding source-specific branches inside DSP.
- The visual widget currently accepts one level slice and paints every glyph with `Style::default()` (`src/ui/visual.rs:11-76`). Overlay classification and RGB styling belong in this widget; analysis remains colour-agnostic.
- Ratatui 0.30.2 supports a styled `Line` as a bottom block title, so the requested coloured `input / output` legend needs no custom border rendering.
- The earlier testing note anticipated interchangeable source/sink traits at this rung (`docs/testing.md:7-11`), but the approved behaviour runs callback-pushed mic capture and output-callback-pulled playback concurrently. A sibling `Playback` module with a hardware-free internal rendering seam is narrower than forcing those timing models through one public trait; `docs/testing.md` needs updating to move general file source/sink ports to the later client-core/headless rung.
- The project currently has CPAL but no WAV or resampling dependency (`Cargo.toml:6-16`). Current upstream APIs were checked for Hound 3.5.1, Rubato 4.0.0 and CPAL 0.18.1; implementation must still add crates with `cargo add` and verify against the resolved registry source.

## Proposed approach

### Invocation and preparation

Accept exactly two launch forms:

- `resonance` - unchanged mic-only visualiser.
- `resonance --input-file FILE` - playback/overlay mode.

Missing values, duplicate `--input-file` flags, positional arguments and unknown flags print a short usage error before terminal initialisation. Parsing, opening and error context retain native `PathBuf` values rather than forcing them through UTF-8. Settings alone renders the final basename with lossy conversion, so display cannot make a valid native path unopenable.

Playback mode opens the default output configuration, decodes the entire WAV and prepares it at that device’s sample rate before opening the TUI. Accept mono/stereo uncompressed PCM at 8/16/24/32 bits and 32-bit IEEE float, including Hound-supported extensible headers. Reject unreadable, malformed, empty, non-finite, zero-channel and greater-than-stereo files with a path-specific message. Match capture’s hardware-format scope: default output formats `f32`, `i16` and `u16` are supported; any other CPAL default format fails before terminal setup with an explanatory `UnsupportedFormat` error.

Normalise decoded samples to finite `f32`. Skip resampling when rates match; otherwise use Rubato’s offline fixed-ratio FFT resampler and trim its algorithmic delay through its whole-buffer interface. Preserve stereo for playback and average left/right only for the output visual trace. Mono is duplicated across device channels; stereo maps to the first two output channels, with any additional channels silent. A mono output device receives an equal stereo downmix.

### Startup diagnostics

CLI failures print one exact reason followed by `Usage: resonance [--input-file FILE]`, then exit with status 2:

- `Missing value for --input-file.`
- `--input-file may be specified only once.`
- `Unexpected argument '<lossy argument>'.`

File and preparation failures use one stable category sentence. `<path>` is the lossy-rendered native path and `{err}` is the underlying I/O, decoder or resampler detail:

- `Could not read input file '<path>': {err}.`
- `Could not decode input file '<path>': {err}.`
- `Input file '<path>' is unsupported: {reason}.`
- `Input file '<path>' contains no audio frames.`
- `Could not prepare input file '<path>' for output: {err}.`

Output startup failures mirror the existing capture vocabulary. `{err}` and `{format}` are the only dynamic parts:

- `No default output device found. Check that headphones or another output device is connected and enabled.`
- `Could not read the default output device's configuration: {err}. The device may be unavailable or not support output.`
- `The default output device uses an unsupported sample format ({format}). Only f32, i16 and u16 are supported.`
- `Could not open the output stream: {err}.`
- `Could not start the output stream: {err}.`

### Playback module

Add a sibling `audio::playback` module rather than refactoring working capture code or introducing general source/sink traits.

The module creates the prepared clip, CPAL output stream, device metadata, replay state, output visual ring and runtime error state. Startup yields a stream guard retained by `app::run` for the TUI lifetime plus an app-owned handle. That handle has the crate-private playback interface: request play; observe ready/playing/ended/error; read output rate, output device label and lossy display basename; and drain the private visual ring. App tests construct the handle around the hardware-free renderer without a CPAL stream.

The output stream runs silently while ready or ended. `p` requests playback from frame zero only in those states; requests while already playing are inert. At EOF the remainder of that callback buffer and all later buffers are silence, state becomes ended, and another `p` can replay.

The CPAL data callback owns the playhead. It performs only atomic command/state checks, indexed reads from immutable prepared samples, channel routing, sample-format conversion, writes to CPAL’s supplied buffer, silence filling and non-blocking writes to the visual tap. It performs no allocation, locking, file I/O, resampling, logging or FFT work. The CPAL error callback only sets an atomic failed state; the app supplies the generic diagnostic. Audible output never depends on the best-effort visual ring remaining caught up.

### App and failure state

Playback mode owns two independent visual adapters and level vectors under one shared `VisualMode`:

- microphone samples use the input adapter;
- the mono-folded, rendered file samples use the output adapter.

Each frame drains both rings completely, pushes each source into its adapter, and ticks both at the same panel width. The input adapter is constructed with the microphone rate and the output adapter with the post-resampling output-device rate; the rates must never be shared implicitly. Output silence continues through the tap while stopped or ended, allowing spectrum decay and amplitude history to return naturally to zero.

A runtime mic error freezes only input levels and stops draining/ticking that source. A runtime output error stops playback, freezes only output levels and makes `p` inert. The healthy source continues. Exact visual-title suffixes are `(mic error)`, `(output error)` and `(mic error, output error)`. To preserve the meaning of frozen levels, `v` is inert after either runtime error; otherwise it switches both adapters together and retains the existing cold-start behaviour.

In playback mode, Press events for `p` work from Controls or Settings. Repeat/Release events, `p` in mic-only mode and `p` while playing are inert. The dynamic Controls line is exactly `[p] play` when ready, `playing` while active, `[p] replay` after EOF and `output error` after output failure. Settings shows the input device, output device, lossy-rendered file basename and current visual mode. Existing comma, Escape, `v` and `q` behaviour remains otherwise unchanged.

### Overlay and themes

The visual widget receives separate input/output level slices. For every column it quantises both levels to the existing eighth-cell resolution and renders the taller extent:

- input-only cells use the theme’s input colour;
- output-only cells use the output colour;
- any cell touched by both bars uses the combined colour.

A terminal cell cannot show two foreground colours within one eighth-block glyph, so combined wins the single transition cell where one source continues above the other.

Keep the Spectrum/Amplitude title at the top. Add a bottom-border `input / output` legend with those two words styled in their source colours; the combined colour is deliberately inferred rather than labelled.

Add a small `ui::theme` module containing these five named palettes:

| Theme | Input | Output | Combined |
|---|---|---|---|
| tide | `#3e9b8e` | `#c69a58` | `#8d9c77` |
| dusk | `#6d86b6` | `#c37f5d` | `#9b858d` |
| fern | `#7d9d63` | `#bf87a1` | `#a09484` |
| ion | `#8b87c6` | `#b3a05a` | `#9e9697` |
| halo | `#4f9db2` | `#cd8172` | `#999294` |

The renderer uses `tide` directly. There is no selected-theme state, key binding or popup in this slice.

### Verification shape

Keep hardware-specific CPAL setup thin and test the callback policy through the same internal buffer-rendering seam used by the real output adapter. Functional tests do not prove real-time safety: task and final review must inspect the output callback call graph and confirm it reaches only immutable prepared samples, preallocated output, scalar playhead state, atomics and non-blocking ring writes. Decode, resample, formatting and allocation paths must remain structurally outside both output callbacks.

Automated coverage includes:

- argument parsing, exit status, native paths and exact stable diagnostic text with permitted dynamic fields;
- every accepted WAV sample representation and an extensible header, plus malformed, empty, non-finite, zero-channel, unsupported-codec/bit-depth and unsupported-channel inputs;
- exact same-rate preservation, exact resampled frame count `ceil(target_rate / source_rate × input_frames)`, and a 1 kHz resampled sine whose estimated frequency remains within 1%;
- rejection of CPAL output formats outside `f32`, `i16` and `u16`;
- mono/stereo device routing and `f32`/`i16`/`u16` output conversion;
- initial silence, play, arbitrary callback boundaries, EOF padding, inert play while active and replay after EOF;
- proof that visual-ring overflow cannot alter audible buffers;
- paired app draining, shared mode switching and independent failures;
- exact eighth-cell input/output/combined styling, transition-cell policy and clipping;
- Controls, Settings, both visual modes and error-state snapshots.

Manual acceptance uses wired headphones: launch representative mono and stereo WAVs at matching and mismatched rates, verify silence before `p`, correct-rate stereo playback, dynamic status, live mic/output/combined colours, replay after EOF, both visual modes, clean `q`, and explanatory startup failure for a bad file. Update `docs/testing.md` to record the timing-specific seam and defer general file source/sink ports to the future client-core/headless rung.

## Key decisions & tradeoffs

- **`--input-file FILE` is an optional mode** - no arguments preserve today’s app; rejected positional paths and a `play` subcommand.
- **Mic and file output run together** - the overlay is the feature; rejected replacing the mic with the file source.
- **`p` starts or replays only** - enough transport to demonstrate output repeatedly; rejected pause, seek and auto-loop.
- **Preload and offline-resample common WAVs** - broader acceptance with a real quality resampler; rejected callback I/O, streaming machinery, linear interpolation and a 48 kHz-only contract.
- **The output callback owns pacing and the playhead** - CoreAudio remains the clock; rejected feeding audio from the 120 Hz TUI tick.
- **A sibling `Playback` module is the seam** - preserves working capture and hides output complexity behind a small interface; rejected an aggregate audio refactor and premature general source/sink traits.
- **The visual tap is best-effort and downstream of audible rendering** - a slow TUI may lose display samples but can never interrupt sound.
- **Stereo is preserved audibly and averaged only for display** - one output trace fits the existing panel; accepted that anti-phase material can cancel visually.
- **Failures are source-local** - healthy audio remains observable; output runtime failure crosses the callback seam as a generic atomic state, and mode switching becomes inert after either latch so frozen bars retain their original meaning.
- **Combined colour wins an indivisible transition cell** - deterministic at terminal-cell resolution; rejected custom border/cell tricks that still cannot represent two foreground colours in one glyph.
- **`tide` is fixed for this slice, with all five palettes defined** - the supplied theme vocabulary is retained without pulling popup navigation into an audio PR.
- **The bottom legend names input and output only** - combined is understood as overlap, per the chosen UI.
- **Only `f32`, `i16` and `u16` default output formats are supported** - this matches current capture and bounds the conversion matrix; rejected speculative support for CPAL’s exotic PCM and DSD formats.
- **No CLI framework for one option** - a small parser preserves native paths and explicit usage errors; revisit when host/join makes the command surface real.

## Risks / unknowns

- Whole-file decode and resampling make startup time and memory proportional to clip length. This slice deliberately targets short test clips.
- Playback mode runs two analysers. Spectrum mode therefore doubles FFT work on top of the existing 120 fps redraw cost, which is already flagged for measurement (`docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md:29-37`).
- Input and output devices may use independent clocks. Their bars share a render tick but are not sample-synchronised, so this overlay is diagnostic and cannot measure mouth-to-ear latency.
- The mono output trace can under-report anti-phase stereo content. Audible stereo remains intact.
- CPAL device discovery, actual callback scheduling, system channel layouts and mid-session device loss cannot be fully verified without macOS audio hardware.
- Best-effort visual rings may briefly show dropped or stale display data after a long TUI stall; audible output remains authoritative.
- True-colour rendering depends on terminal support and theme background. Snapshot tests prove emitted RGB styles, not identical perceived colour everywhere.
- “Common WAV” still excludes compressed WAV codecs, more than two file channels and non-finite float content.
- Runtime recovery remains absent; a failed source stays latched until restart.

## Dependencies

- Product direction: `docs/vision.md`, `docs/decisions.md`
- E2E strategy to amend: `docs/testing.md`
- Existing capture/callback constraints: `docs/2026-07-10_tui-mic-spectrum/spec.md`, `docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md`
- Existing visual modes: `docs/2026-07-12_scrolling-amplitude-view/spec.md`
- Existing modules: CPAL capture/ring, `Visualiser`, Ratatui layout/snapshots and Crossterm/Tokio event loop
- New crates, added during implementation with `cargo add`: Hound for WAV decoding and Rubato for offline resampling
- Verified current APIs: CPAL 0.18.1, Ratatui 0.30.2, Hound 3.5.1 and Rubato 4.0.0; resolved source remains authoritative during implementation.

## Plan

### Acceptance criteria

- `resonance` behaves as it does today. `resonance --input-file FILE` validates one WAV, opens both default devices, enters the TUI and remains silent until `p`.
- `p` starts once, is inert during playback, and replays after EOF. The file plays at the correct rate with stereo preserved; `q` stops cleanly and restores the terminal.
- Accepted mono/stereo PCM and float WAVs decode consistently; mismatched sample rates are resampled before the callback starts.
- Playback mode shows dynamic state and input/output/file metadata.
- Spectrum and amplitude both display tide-coloured input, output and combined cells with a coloured bottom-border `input / output` legend.
- Mic and output runtime failures freeze only their own trace; the other remains live.
- The output data callback remains allocation-, lock-, logging-, I/O-, resampling- and FFT-free; the output error callback only sets atomic failure state.
- All automated verification runs without audio hardware; representative playback is accepted manually with wired headphones.

### Overall validation

```bash
cargo fmt --check
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
git diff --check
```

Manual:

```bash
cargo run -- --input-file /path/to/mono-44100.wav
cargo run -- --input-file /path/to/stereo-48000.wav
cargo run -- --input-file /path/to/not-a-wav
```

For each valid file: confirm silence before `p`; correct-rate playback; stereo orientation; `p` inert while active; `[p] replay` after EOF; replay works; mic/output/combined cells react; `v` switches both modes from Settings; Settings labels are accurate; `q` restores the terminal. Confirm the invalid file fails before alternate-screen entry with an explanatory path-specific error.

### Planning context

- Baseline after merging the amplitude branch: 84 tests pass and Clippy is warning-free.
- `main` currently binds startup directly to `Capture::start()` (`src/main.rs:7-19`).
- The app’s source-specific state is concentrated in `App`, `frame()` and `run()` (`src/app.rs:35-59`, `src/app.rs:107-159`).
- Capture’s CPAL setup, format dispatch, stream lifetime and error latch are the local conventions for playback to match (`src/audio/capture.rs:14-143`).
- UI integration flows through one `ui::render()` call and mode-agnostic visual geometry (`src/ui/layout.rs:81-111`).
- Existing visual tests assert exact glyphs; layout tests provide TestBackend/insta coverage (`src/ui/visual.rs:78-201`, `src/ui/layout.rs:113-250`).
- Add dependencies with `cargo add`; verify the resulting Hound and Rubato APIs in `~/.cargo/registry` before coding.

### Tasks

#### Task 1: Prepare WAV clips for device playback

**Changes** — Add Hound and Rubato using `cargo add`. Introduce a private audio clip module that reads native paths or `Read + Seek`, validates the approved WAV contract, normalises samples, preserves mono/stereo layout, skips same-rate resampling and batch-resamples mismatched rates with startup delay removed. Expose only prepared interleaved `f32` frames plus channel/rate metadata and contextual preparation errors.

**Tests** (`src/audio/clip.rs`, module/adapter) — Write failing tests first for PCM 8/16/24/32 and float32 decoding, a Hound-supported extensible header, mono/stereo interleaving, malformed/empty/non-finite/zero-channel/unsupported-codec-or-bit-depth/greater-than-stereo rejection, exact stable file/preparation messages with lossy path and dynamic detail, exact same-rate preservation, exact mismatched-rate frame count `ceil(target_rate / source_rate × input_frames)`, and a resampled 1 kHz sine estimated within 1%. Build WAV bytes in memory; do not add binary fixtures.

**Files** — Create: `src/audio/clip.rs`. Modify: `src/audio/mod.rs`, `Cargo.toml`, `Cargo.lock`.

**Verification** — `cargo test audio::clip` then the Overall validation commands; all clip cases and the existing 84 tests pass.

#### Task 2: Play prepared clips through default output

**Changes** — Add the deep sibling `Playback` module. It negotiates the default output configuration, rejects formats outside `f32`/`i16`/`u16`, and prepares the clip for the output rate. Startup returns a stream guard for `app::run` to retain and an app-owned handle exposing play requests, ready/playing/ended/error state, output rate, labels and visual-ring draining. The callback core owns the playhead, routes mono/stereo across the device layout, converts supported formats, fills idle/EOF space with silence and writes a mono-folded best-effort visual tap without allowing tap overflow to affect audible data. Startup errors are explanatory; the output error callback only sets a generic atomic failed state. Amend `docs/testing.md` and the superseded next-rung note in `docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md` to move general client-core file source/sink ports to the later headless rung.

**Tests** (`src/audio/playback.rs`, module/adapter) — Write failing buffer-level tests first for initial silence, play, inert play while active, arbitrary callback boundaries, EOF padding/state, replay, mono/stereo routing to mono/stereo/wider devices, `f32`/`i16`/`u16` conversion, unsupported-format rejection, visual mono fold-down, overflow independence, atomic runtime-failure transition and the exact stable output error messages with permitted dynamic fields. CPAL discovery itself remains manual.

**Files** — Create: `src/audio/playback.rs`. Modify: `src/audio/mod.rs`, `docs/testing.md`, `docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md`.

**Verification** — `cargo test audio::playback` then Overall validation; callback-policy tests pass without opening hardware. Task review traces both output callback call graphs and confirms that only immutable prepared samples, preallocated output, scalar playhead state, atomics and non-blocking ring writes are reachable; no decode, resample, formatting or allocation path is reachable.

#### Task 3: Expose audible playback through the TUI

**Changes** — Parse exactly the approved no-argument and `--input-file FILE` forms while preserving native paths and returning usage errors before terminal setup. In playback mode, start `Playback` and `Capture`, retain both streams, and wire global Press-only `p` handling. Add ready/playing/ended/error Controls text and playback-mode Settings labels for input device, output device, file basename and visual mode. Keep mic-only rendering and existing controls unchanged.

**Tests** (`src/cli.rs`, parser; `src/app.rs`, application; `src/ui/controls.rs`, `src/ui/settings.rs`, widgets; `src/ui/layout.rs`, snapshots) — Write failing tests first for valid/native paths, exact missing/duplicate/unexpected-argument text plus usage and exit status 2, a non-UTF-8 native path that opens unchanged but renders a lossy basename, `p` in both views, Repeat/Release, no-file and already-playing cases, the exact ready/playing/replay/output-error text, basename clipping, playback Settings and unchanged mic-only snapshots. App tests construct the playback handle around its hardware-free renderer, not CPAL.

**Files** — Create: `src/cli.rs`. Modify: `src/main.rs`, `src/app.rs`, `src/ui/controls.rs`, `src/ui/settings.rs`, `src/ui/layout.rs`, affected `src/ui/snapshots/*.snap`.

**Verification** — `cargo test cli::tests`, `cargo test app::tests`, `cargo test ui::` and Overall validation; manual launch reaches silent ready state and `p` produces audible output.

#### Task 4: Render themed input/output overlays

**Changes** — Define the five approved palettes and fixed `tide` selection in a small theme module. Extend the visual widget to accept optional output levels, quantise both traces at eighth-cell resolution, apply input/output/combined RGB styles with combined winning a shared transition cell, and add the coloured bottom `input / output` title only when an output trace exists. Mic-only rendering remains byte-for-byte and style-for-style unchanged.

**Tests** (`src/ui/theme.rs`, module; `src/ui/visual.rs`, widget) — Write failing direct-buffer tests first for every palette value, input-only/output-only/combined cells, unequal heights, fractional transition cells, clamping, missing/short traces, RGB styles, legend labels/colours, narrow clipping and unchanged mic-only output.

**Files** — Create: `src/ui/theme.rs`. Modify: `src/ui/mod.rs`, `src/ui/visual.rs`, `src/ui/layout.rs`.

**Verification** — `cargo test ui::theme`, `cargo test ui::visual` and Overall validation; all glyph and style assertions pass.

#### Task 5: Drive dual-source analysis and independent failures

**Changes** — In playback mode, give input and output separate consumers, visual adapters, level vectors and error latches under the shared visual mode. Construct the input adapter with `Capture.sample_rate` and the output adapter with the playback handle’s output rate. Drain/tick each healthy source independently, feed rendered output (including silence) from Playback’s tap, pass both traces and exact error labels to the overlay, and switch both adapters together with `v` until either source fails. Add playback overlay snapshots for both visual modes and each error combination.

**Tests** (`src/app.rs`, application; `src/ui/layout.rs`, integration/snapshots; `src/ui/visual.rs`, widget) — Write failing tests first for complete dual-ring draining, stopped/ended output returning to zero, separate mic/output rates placing the same output tone in the correct spectrum bucket, shared mode switching, cold adapters, mic-only compatibility, mic failure with live output, output failure with live mic, both failures, post-error inert `v`, exact error-title grammar, and wide/stacked Spectrum/Amplitude overlay snapshots containing input-only, output-only and combined cells.

**Files** — Modify: `src/app.rs`, `src/ui/layout.rs`, `src/ui/visual.rs`, affected `src/ui/snapshots/*.snap`.

**Verification** — Run Overall validation, then complete the full wired-headphone manual acceptance. Expected: all automated checks pass, both traces behave independently, and no callback-path regression is observed.
