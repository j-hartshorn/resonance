# Post-implementation notes: TUI shell with live mic spectrum

Lessons and load-bearing facts from implementing this spec (branch `tui-mic-spectrum`), for future rungs. Grouped by how likely they are to bite.

## Contracts the code relies on (violate = subtle breakage)

- **The capture callback is push-only.** No locks, no allocation, no logging - ever. The error path is *set a OnceLock, nothing else*. This is the spec's CoreAudio constraint, not a style choice.
- **Freeze semantics are latch-based**: one observation per tick drives both the Input title and the freeze. Don't read the error slot "live" in render code - that reintroduces a race where the error title appears alongside levels updated in the same tick.
- **`ui::panels` / `ui::visual_content` are the single source of truth for geometry.** The app's visual-width query and the widget's render both go through them; don't duplicate the border maths anywhere.
- **Superseded by the scrolling-amplitude slice:** resize once happened before drain because rebuilds zero-filled the analyser window. Resize now lives in `Visualiser::tick(width)` after drain, and the spectrum adapter preserves its sample window across rebuilds.
- **Ring drains even below the minimum terminal size** (only the tick idles). Stopping the drain leaves the ring full during a long resize, so the first frame back analyses ~340 ms-stale audio.
- **Periodic Hann, not symmetric.** The test derivations (peak bin compensates to A², adjacent bins to A²/4, exactly zero beyond) are only exact for the periodic form (`2πi/N`).
- **Tests derive from `tuning.rs`.** The decay tick budget comes from `FPS × DECAY_S`, energy expectations include `GAIN`/`GAMMA`. Turning knobs shouldn't break tests - if the sine test's mid-range guard trips, lower its test amplitude, don't loosen the guard.

## Dependency landmines

- **cpal 0.18 is newer than most model training data.** Unified `cpal::Error`/`ErrorKind`, fallible `default_input_config()` (hence five capture error stages, not the spec's original four), `device.description()` not `name()`, and `Display for Device` *panics* if the description query fails (guarded with a placeholder fallback). Verify claims against the vendored source in `~/.cargo/registry`, not memory.
- **insta 1.48**: bless with `INSTA_UPDATE=always`, refresh stale snapshot metadata with `INSTA_UPDATE=force`; `accept` is not a valid env value (it is only a cargo-insta subcommand).
- **ringbuf 0.5**: `push_iter`/`push_slice` are drop-on-full and keep the oldest contents - matches the spec's staleness decision.
- `cargo add` first so dependencies pin the latest index version - don't hand-write version numbers.

## Process lessons that earned their keep

- **Reviews didn't catch the biggest bug; measurement did.** GAIN 0.3 rendered literally nothing for real speech - found by running the binary in a Python PTY (fork + `TIOCSWINSZ` + count block glyphs in the output) and replicating the DSP pipeline in numpy over live mic captures. That harness pattern is reusable until headless mode exists.
- **Beware fixed-point test fixtures**: the freeze test originally passed vacuously because its analyser window was a fixed point of `tick()` (`max(mapped, α·prev) = prev`). Ask "what regression would this still pass under?" - freeze tests should start from a mid-decay state.
- **Real-world calibration**: speech through a laptop mic yields raw bucket powers around 1e-4 to 1e-3. Full-scale test sines are nothing like reality; tune display mapping against measured signals.
- **Don't hardcode derived values in tests** (the original "10% within 13 ticks" assumed 30 fps × 0.4 s); derive them from the constants they depend on.

## Outstanding

- **TCC denial behaviour is still unverified** - the spec wants the observed mode (sync error / async error / silent zeros) documented in the PR. Panic-restore and mid-session-unplug checks also outstanding.
- **120 fps quadrupled redraw frequency** relative to the spec's ~30 fps; watch CPU before building more on top.

## Next rungs

- Adopt seams on arrival per `docs/testing.md`, but not before a rung needs them. The local WAV-playback rung superseded the original plan here: instead of an `AudioSource` trait it verifies output through a hardware-free renderer seam in `audio::playback`, and general file source/sink ports are deferred to the later client-core/headless rung. Headless mode and the event log still arrive with theirs.
- Consecutive frames overlap heavily at high FPS (window 21 ms vs 8.3 ms ticks), which is where the visual smoothness comes from - a future FPS reduction will also change the feel, not just the cost.
