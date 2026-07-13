# Spec: Opt-in AEC and latency readout

## Context

Resonance captures the default mic and visualises it, and can optionally play a WAV file to the default output (`--input-file`). The operating envelope assumes wired headphones; on speakers, played audio re-enters the mic. Today that pollutes the mic visualisation - once network audio exists it becomes echo into the room. `docs/decisions.md` §6 settles the design: AEC is per-user, opt-in, applied to your own capture, never in the default path.

There is no network audio yet, so the local WAV playback is the far-end reference - cancelling it from the mic capture proves the whole AEC pipeline with what exists today.

Separately, we have no visibility of pipeline latency. Latency awareness matters twice over: it is a first-class vision constraint with a mouth-to-ear measurement on the experiment checklist, and echo-path delay is the thing AEC has to absorb.

## Goals

- Live latency readout under `◉ you`: two dimmed lines, `in 8 ms` / `out 12 ms` (one line clips at common terminal widths - the participants panel offers as few as 16 content cells).
- `in` = capture-to-consumption: device/OS input latency plus app-side ring sit time. `out` = device/OS output latency. Both designed to extend toward network hops later.
- Opt-in AEC on the mic capture, default off, toggled with `e` in the settings view, state visible there (`aec: on/off`).
- With AEC on and a WAV playing over speakers, the mic visualiser shows the playback echo cancelled; toggling off brings it back.
- Pure-Rust engine (`sonora`, AEC3 port) - no new system toolchain dependencies.

## Non-goals

- Automatic echo detection or prompting the offender (post-proof, `docs/decisions.md` §6).
- Noise suppression, AGC, or any other processing stage - echo cancellation only.
- Network/peer latency measurement - nothing to measure yet; the metric just mustn't paint us into a corner.
- Acoustic round-trip probing (chirp/correlation).
- Persisting the AEC toggle across runs.
- Device selection or any other settings work.

## Key discoveries

- cpal's macOS backend computes per-callback latency from device buffer + device latency + safety offset: input `capture = callback − delay` (`cpal-0.18.1/src/host/coreaudio/macos/device.rs:782-786`), output `playback = callback + delay` (`cpal-0.18.1/src/host/coreaudio/macos/device.rs:894-897`). Both streams share the `mach_absolute_time` clock (`cpal-0.18.1/src/timestamp.rs:22-31`).
- Our callbacks currently ignore these timestamps: `src/audio/capture.rs:134`, `src/audio/playback.rs:368`.
- Mic-only launch opens no output stream at all (`src/main.rs:22-29`), so `out` has nothing to measure without `--input-file`.
- Mic samples sit in a ring drained once per frame tick (`src/app.rs:169-181`) at 120 FPS (`src/tuning.rs:35`). Steady-state sit time is under ~8 ms, but the ring holds 16,384 samples - ~341 ms at 48 kHz - and a stalled frame loop builds real backlog (`docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md:11`). A latency number must be attached to the samples actually consumed, not to the latest callback.
- The capture callback is push-only by contract: no locks, no allocation, no logging (`docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md:7`). Sonora allocates `Vec`s inside both capture and render processing (`sonora-0.1.0/src/echo_canceller3.rs:564-571,682-689`), so APM cannot run on the audio callbacks.
- cpal does expose a current stream instant to the app loop (`StreamTrait::now()`, `cpal-0.18.1/src/traits.rs:471-480`, same time base as callback instants), but using it would couple the drain path to live `Stream` handles that the existing tests deliberately construct without (`src/app.rs` tests build `App` from bare rings). We bridge with `std::time::Instant` instead and never subtract across clocks; only durations formed within one clock are combined.
- The playback renderer synthesises samples directly in the output callback with no upstream app buffering (`src/audio/playback.rs:246-283`) and already taps a mono copy per frame for visuals (`src/audio/playback.rs:273`). That tap downmixes `0.5 × (L + R)` (`src/audio/playback.rs:272`) - unusable as an AEC reference for stereo content (anti-phase downmixes to zero; L/R travel different acoustic paths), so the reference tap must carry the channels as rendered.
- Sonora supports multichannel render streams but processes one render channel regardless of the render config unless `Config.pipeline.multi_channel_render = true`, which defaults to `false` (`sonora-0.1.0/src/config.rs:78-100`, `sonora-0.1.0/src/audio_processing_impl.rs:1193-1200`) - a silent mono downgrade if unset.
- The participants panel is a static one-line paragraph (`src/ui/participants.rs:13`); the settings view renders labelled lines with a `[v] visual:` toggle pattern to follow (`src/ui/settings.rs:35-46`).
- `sonora` 0.1.0 (pure-Rust port of WebRTC's AudioProcessing) exposes echo cancellation as an independently enabled submodule (`sonora-0.1.0/src/config.rs:44`), separate capture/render stream configs with internal rate conversion (`sonora-0.1.0/src/audio_processing.rs:342-353`), and f32 process calls (`sonora-0.1.0/src/audio_processing.rs:615-667`). Verified empirically: builds in ~4 s with zero system dependencies.
- `set_stream_delay_ms` **must** be called when echo cancellation is enabled, is defined at the APM call sites as `(t_render − t_analyze) + (t_process − t_capture)`, and clamps to [0, 500] ms (`sonora-0.1.0/src/audio_processing.rs:564-580`). AEC3's internal delay estimation refines from there.
- `EchoCanceller::default()` sets `enforce_high_pass_filtering: true` (`sonora-0.1.0/src/config.rs:176-191`); echo-cancellation-only requires overriding it to `false`.
- `Pipeline::default()` caps `maximum_internal_processing_rate` at 32 kHz (`sonora-0.1.0/src/config.rs:96-103`) - a silent band-limit to 16 kHz audio bandwidth. Fullband requires explicitly setting `Rate48kHz`.
- Sonora's f32 process calls take *deinterleaved* channel slices sized to exactly 10 ms (`rate / 100` frames) per call (`sonora-0.1.0/src/audio_processing.rs:611-667`, `sonora-0.1.0/src/stream_config.rs:35-37`).

## Proposed approach

**Latency measurement.** Each latency figure is a sum of single-clock durations, never a cross-clock difference. The capture callback computes the device/OS latency as a duration on cpal's clock (`callback − capture`, both from `InputCallbackInfo`), records `std::time::Instant::now()` as an app-monotonic batch timestamp, and pushes both plus the sample count into a small metadata side ring alongside the sample ring. The pairing contract: the metadata records the number of samples actually admitted to the sample ring (the push can be partial when full), and a partial or rejected push marks a discontinuity. At drain time the app pairs consumed samples with their batches, tracking the sample offset into a partially consumed batch: a sample's timestamp is its batch `Instant` + offset at the stream's rate, since 10 ms frames and drains regularly split callback batches. `in` = the batch's device-latency duration + (app-monotonic now − the offset-adjusted timestamp of the oldest sample drained that frame), so a backlog or stall shows up honestly instead of being masked by the newest callback's timestamp. The output callback computes `playback − callback` on cpal's clock and publishes it as `out` through a shared slot. Numbers are rounded to whole milliseconds and update live each frame. After a discontinuity, `in` renders `—` until drain re-establishes a contiguous sample/metadata boundary - a plausible-but-wrong number is worse than a gap.

**Latency display.** The participants widget gains two dimmed lines under `◉ you`: `in 8 ms` and `out 12 ms`. A side with no stream (mic-only launch) or a stream that fails at runtime renders `—` (e.g. `out —`); a stale frozen number would be misleading. Start-up failures keep their existing behaviour - error and exit before the TUI initialises (`src/main.rs:14-30`).

**AEC.** One `sonora` `AudioProcessing` instance owned by the app loop - it cannot live on the audio callbacks (allocation, single mutable owner). Only the echo canceller is enabled, with `enforce_high_pass_filtering: false` - no NS, AGC, or high-pass - and `maximum_internal_processing_rate: Rate48kHz`, since sonora's default silently band-limits to 32 kHz. Capture config at the mic rate; render config at the output rate with the reference's channel count, and `multi_channel_render` enabled whenever that count exceeds one - without it sonora silently processes mono; APM converts internally. Since AEC state never survives a reference-source change, each processor is built for its source: mono silence at the capture rate when there is no playback, the rendered channel layout when there is. The playback renderer feeds a second tap as the render reference, carrying what the device actually renders on its first two channels - interleaved stereo, or one channel on a mono device (`min(device_channels, 2)`, matching `write_frame`, `src/audio/playback.rs:295-322`) - with per-batch timestamp metadata under exactly the same contract as the capture side: admitted-count pairing, app-monotonic batch instants, output device latency as a cpal-clock duration, discontinuity marking on partial pushes, and remainders retained with their metadata when frames span batches. Each app-loop frame assembles drained mic samples into 10 ms capture frames, buffering remainders between frames. The invariant: immediately before every `process_capture_f32` call, exactly one 10 ms render frame is fed to `process_render_f32`, consumed FIFO from the buffered reference when playback exists, zeros otherwise. Pacing mismatches between the independently clocked streams have two safety valves: a reference shortfall is zero-filled for that frame (synthetic samples carry a zero render term, as in mic-only mode), and a reference backlog beyond a small fixed bound (a few frames; exact value a phase 2 plan decision) is treated as a reference discontinuity - oldest frames dropped and the processor reset - rather than silently cancelling against stale audio. Within the bound, AEC3's own delay estimation absorbs the jitter.

**AEC lifecycle.** AEC state never survives a transition. Toggling off discards everything immediately - processor, capture/reference remainders, FIFO contents; capture bypasses from the next sample. Toggling on builds a fresh processor that reconverges from cold (AEC3 converges within seconds; acceptable for an opt-in toggle and it makes repeated demo toggles reproducible). An output-stream failure observed while AEC is on is a reference-source change: the processor resets, buffered pre-failure reference is discarded unconsumed, and the reference becomes synthetic silence exactly as in mic-only mode. `set_stream_delay_ms` is called per capture frame with sonora's definition (`(t_render − t_analyze) + (t_process − t_capture)`) assembled from single-clock durations: the render term = the render frame's *first* sample's output device latency (cpal-clock duration) − that sample's app-clock age at the `process_render_f32` call, or zero when the frame starts with synthetic silence (nothing to cancel, accuracy irrelevant); the capture term is evaluated at the `process_capture_f32` call, not at drain: the device-latency duration plus app-clock age of the frame's *first* sample. Both first-sample timestamps are offset-adjusted within their batch at that stream's rate - a remainder that starts the next frame is ~10 ms younger than its batch's first sample, and using the batch instant unadjusted would bias the delay by that much every frame. The displayed `in` keeps its phase 1 drain-time semantic - same metadata, two consumption points. Sonora clamps the result to [0, 500] ms and the clamp signal is ignored. If either ring overflows or a side's metadata goes discontinuous, the processor is reset and the mic path bypasses AEC for that frame rather than cancelling against a broken reference. The post-AEC signal is what reaches the mic visualiser.

**Toggle.** `e` in the settings view flips AEC on/off; the settings panel shows `[e] aec: off` following the `[v] visual:` pattern. Default off. Inert under any observable error, exactly matching `v` (`src/app.rs:113-120,144`). With no playback stream the toggle still works: the render config uses the capture rate and the app loop feeds 10 ms silent frames as the reference - no device rate needs inventing, and behaviour stays uniform. When off, capture samples bypass the processor entirely, preserving the untouched default path.

**Demonstration.** `resonance --input-file track.wav` on speakers; open settings, `e` to enable AEC, `p` to play. Acceptance is comparative, not absolute: with nobody speaking and playback at conversational volume, toggling AEC on produces a clearly visible drop in playback-correlated mic energy (amplitude view) versus off, repeatable across toggles of the same passage. Deterministic tests cover the non-acoustic behaviour: 10 ms framing across frame boundaries, a frame split across callback batches yielding offset-adjusted delay terms, distinct left/right reference channels surviving to the processor (no silent mono downgrade), bypass-when-off sample fidelity, delay computation from batch metadata, reset-on-discontinuity, and the lifecycle transitions (toggle off/on, output failure while enabled).

## Key decisions & tradeoffs

- WAV playback is the far-end reference - the only output that exists; network audio slots into the same seam later.
- The reference is stereo, carrying the channels as rendered - rejected the mono downmix (zero for anti-phase content, structurally wrong for stereo WAVs today and the spatialised mix later).
- Engine: `sonora` (pure-Rust AEC3; its repo claims CI validation against the upstream WebRTC test suite - taken from the README, not independently verified). Rejected: `webrtc-audio-processing` (same algorithm but a permanent meson/ninja/objcopy toolchain tax), `aec-rs`/speexdsp (no delay estimation at all - structurally wrong for cpal's independently clocked streams; dormant 15 months), `aec3` by RubyBit (author self-describes as still validating; licence needs manual reading), macOS VoiceProcessingIO (unreachable through cpal, ducks all other system audio, bundled non-disableable AGC).
- Two latency numbers (`in`/`out`) rather than a sum - `in` is what our process adds and can influence; rejected input-only (half the story) and acoustic probing (intrusive, speaker-dependent).
- `in` includes app-side ring sit time - the metric is capture-to-consumption, so network hops extend it naturally later.
- Toggle lives in settings only, default off (`docs/decisions.md` §6); rejected a global hotkey and a participant badge as unearned surface.
- Mic visualiser shows the post-AEC signal when enabled - that is the observable proof of cancellation.
- APM runs on the app loop, not the audio callbacks - sonora allocates during processing and the callback contract forbids it; the cost is drain-paced (~8 ms) feeding, within AEC3's buffering tolerance to be verified early in phase 2.
- AEC state never survives a toggle or reference-source change - cold restart over clever state carrying; reconvergence takes seconds and keeps transitions reproducible.
- Errored/missing streams show `—`, not a frozen stale number.

## Risks / unknowns

- `sonora` is ~5 months old with no third-party field reports found. Fallback: `webrtc-audio-processing` 2.1.0 wraps the same upstream algorithm; its API is similar in shape (10 ms frames, capture/render calls) but a swap is not free. Maturity and comparison claims come from web research (crate READMEs, issue trackers), not local verification.
- Cancellation quality depends on feeding render and capture contemporaneously; whether our frame-loop pacing (120 FPS drain) stays within AEC3's jitter tolerance is unproven - phase 2 must verify convergence empirically before polishing.
- cpal latency figures are device-reported estimates, not acoustic measurements; some devices (notably Bluetooth) under-report.
- The AEC path costs some fidelity on the mic signal (band splitting, 10 ms framing) - accepted because it is opt-in (`docs/decisions.md` §6).
- Mic and output devices may run at different rates (e.g. 44.1 k vs 48 k); sonora's internal conversion claims to handle it but we have not exercised it. Same for stereo render processing - supported per source, defaults to mono, unexercised by us.
- A second participants line touches layout maths; 18 layout snapshots exist and churn is expected.

## Dependencies

- `sonora` crate (pure Rust, added with `cargo add`). Requires Rust 1.91+ (`sonora-0.1.0/Cargo.toml`); local toolchain is 1.92 and the project declares no `rust-version`, so this becomes our effective floor.
- cpal 0.18.1 callback timestamps (existing dependency).
- `docs/decisions.md` §6 (AEC opt-in), §7 (polish not transformation); `docs/vision.md` low-latency pillar and experiment checklist.
- Engine comparison research is summarised in Key decisions; no separate research doc exists.

## Phase outline

1. **Latency readout** - measure `in` (device/OS + ring sit time) and `out` (device/OS) from cpal timestamps and render the dimmed line under `◉ you`, with `—` for missing or failed sides. Demonstrable: run with and without `--input-file` and watch live numbers.
2. **Opt-in AEC** - `sonora` AEC3 behind the `[e] aec` settings toggle, WAV playback as the render reference, post-AEC mic visualisation. Demonstrable: WAV over speakers, mic view quietens with AEC on, echo returns when off.
