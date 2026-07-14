# Spec: Spatial perceptual test - overlapping voices around the hexagon

## Context

Everything to date renders one audio source: the mic feeds the visualiser, and a single `--input-file` WAV plays through the default output (`src/cli.rs:13` rejects a second file). The vision's staged experiment path starts with a *perceptual test* - spatialised overlapping voices on the local machine, no network - and nothing in the codebase can yet play two voices at once, let alone place them.

This spec adds that rung: up to five mono WAV voices (the listener takes the sixth seat), authored together as one conversation (turn-taking, then deliberate overlap), playing in sample-aligned sync. Each voice is convolved with a measured binaural room impulse response (BRIR) for its hexagon seat, so voices arrive from distinct directions in a real, dry listening room - externalised, natural, and separable. A live 3-way toggle switches between spatial, centred-in-room (all voices at the 0° seat through the identical pipeline - placement is the only variable, per `docs/decisions.md` §11), and dry sum (the Zoom-flat control).

The seats never move, which is what makes BRIRs viable: one fixed convolution per voice replaces HRTF plus synthetic room modelling entirely. Sitting the listener at a hexagon vertex facing the centre puts the other five seats at 0°, ±30°, ±60° - all natively measured positions in the BBC/Salford `bbcrd-brirs` dataset.

## Goals

- Play one to five mono WAV voices in sample-aligned sync through the default output, mixed into one stereo stream.
- Spatialise each voice at its hexagon seat via per-seat BRIR convolution - real-room externalisation with overlapping speech kept separable.
- A live 3-way rendering toggle - spatial / centred-in-room / dry sum - flippable mid-playback from settings. Spatial versus centred is the controlled experiment on the identical pipeline (placement the only variable); dry sum is a separate status-quo diagnostic control.
- Show each voice in the participants panel with its file name and seat direction, as the experiment's "who's speaking" answer key.
- Keep the existing mic, visualiser, and AEC paths working unchanged - the mix replaces the single clip as the playback source and AEC reference.

## Non-goals

- No network, no real participants - voices are local files (vision stage 1 only).
- No moving sources, no seat reassignment mid-session - seats are fixed at launch.
- No per-voice controls (volume, mute, solo) - one `[p]` starts everything in sync.
- No looping - playback ends when the mix ends (longest voice, plus the room tail once spatialisation exists).
- No mic self-monitoring - your own voice is still not rendered to your ears.
- No hexagon seat diagram in the UI - the participants list carries the seat information.
- No HRTF personalisation or dataset selection - one vendored BRIR set.

## Key discoveries

- The CLI accepts at most one `--input-file`; a second is rejected with a dedicated error (`src/cli.rs:13`, `src/cli.rs:19`).
- `PreparedClip::from_path` decodes WAV via hound and offline-resamples with rubato to the device rate before playback starts (`src/audio/clip.rs:47`, `src/audio/clip.rs:90`); more than 2 channels are rejected (`src/audio/clip.rs:58`).
- `Renderer::render_playing` walks one clip's interleaved samples per output callback, tapping a mono visual feed and pushing stereo `[f32; 2]` reference frames per frame (`src/audio/playback.rs:333-353`). Mono clips duplicate across device channels; stereo maps L/R (`src/audio/playback.rs:376`).
- A hardware-free playback seam exists: `test_playback` builds a `PlaybackHandle` plus a manual `Renderer` so tests drive the callback path without cpal (`src/audio/playback.rs:481`).
- The AEC reference was deliberately kept stereo "the channels as rendered ... the spatialised mix later" (`docs/2026-07-13_aec-and-latency/spec.md`, Key decisions); the app drains it on the app loop (`src/app.rs:262`). A spatial stereo mix slots into this seam unchanged.
- Settings toggles follow one pattern: `[v]`/`[e]` handled in `on_key` (`src/app.rs:178`, `src/app.rs:193`), inert under any observable error, rendered as `[x] name: value` lines (`src/ui/settings.rs:43`).
- The participants panel renders `◉ you` plus dimmed `in`/`out` latency lines (`src/ui/participants.rs:25-28`). No hexagon UI exists - the seat diagram was removed in the layout revision (`docs/2026-07-11_tui-layout-revision/spec.md`).
- Audio callbacks forbid locks, allocation, and logging (`docs/2026-07-10_tui-mic-spectrum/post-implementation-notes.md`); the AEC processor already runs on the app loop for this reason.
- 18 insta layout snapshots exist (`src/ui/snapshots/`); participants-panel changes will churn some of them.
- `rustfft`, `rubato`, and `hound` are already dependencies - offline convolution needs no new crates.
- Geometry: a listener at a hexagon vertex facing the centre sees the other five seats at relative azimuths 0°, ±30°, ±60° - all frontal, no front-back mirror pairs.
- `bbcrd-brirs`: BBC R&D's BS.1116-compliant listening room, Neumann KU100 dummy head, IRs truncated to 2¹⁴ samples @ 48 kHz (341 ms), all ITU-R BS.2051 speaker positions including `M+000`/`M±030`/`M±060`, CC BY-SA 4.0. Loudspeakers were level-aligned at the listening position to ±0.1 dB and pre-equalised/time-aligned to a 2 m reference distance (upstream README).
- The IR data lives on `data.bbcarp.org.uk`, not in the git repo; the server currently hosts only the SOFA files - the static per-speaker WAVs the upstream README mentions are no longer listed. Extraction therefore reads from SOFA (verified 2026-07-13).
- Externalisation is carried by early reflections, not the late tail, and is robust to RT60 mismatch; RT60 ≈ 0.25-0.5 s keeps overlapping speech separable (`docs/research/brir-room-acoustics.md` §4-5).

## Proposed approach

**CLI and loading.** `--input-file` becomes repeatable, up to five (the listener occupies the sixth hexagon seat). One to five mono WAVs take the voice-mix path (a single mono file is a one-voice mix); a single stereo WAV keeps today's passthrough exactly (the AEC music demo stays intact). More than five files is a parse-time usage error (exit 2, like other argument errors). Channel counts are unknowable at parse time, so channel validation happens at start-up decode through the existing playback-error path (exit 1): files decode in CLI order with the first failure reported, and a stereo file among multiple files is an error naming that file. Each voice is decoded and offline-resampled to the device rate with the existing `PreparedClip` machinery.

**Seats.** Voices fill seats in CLI order through the fixed sequence -30°, +30°, -60°, +60°, 0° - two voices sit symmetrically 60° apart, and the 0° seat (the centred-mode position) fills last.

**Pre-rendered modes.** At startup, after loading, the app renders three equal-length stereo buffers offline:

- *dry* - equal-weight sample sum of all voices, identical in both ears.
- *spatial* - sum over voices of (voice ⊛ its seat's BRIR), FFT convolution via `rustfft`.
- *centred* - the dry mono sum convolved once with the 0° BRIR (linearity makes per-voice convolution at the same seat redundant).

All buffers are zero-padded to the same length (longest voice + IR tail) so one shared playhead addresses all three; playback reaches `Ended` at buffer end, so the room tail plays out before `[p] replay` reappears. In phase 1 (dry sum only) the buffer ends at the longest voice.

**Calibration** is exact because it happens offline, in this order:

- Each seat's BRIR pair is first resampled to the device rate (when it differs from 48 kHz), *then* energy-normalised (sum of squares over both channels scaled to a common value) - the equal-energy invariant holds for the filters actually convolved, so dataset level differences between azimuths can't masquerade as placement cues.
- The dry buffer's long-term RMS is the reference: spatial and centred are each scaled to match it, RMS measured over all samples of both channels of the full buffer (identical timelines make silence comparable across modes). An all-silent dry buffer skips matching.
- All three buffers then share one final factor so no sample exceeds the headroom ceiling (-1 dBFS) - toggling never changes loudness.

Phase 1, before modes exist, applies just the last rule: the dry sum is scaled down to the ceiling if any sample exceeds it, otherwise left alone. Constants live in `src/tuning.rs` per the existing convention.

Nothing moves and nothing is live, so real-time convolution buys nothing on this rung - the callback stays trivial (read frames from the selected buffer), and the real-time spatialiser arrives with the rung that has live sources. Memory cost: 48 kHz stereo f32 is ~23 MB per minute per mode, ~69 MB/minute for all three - acceptable for test material, and it caps conversation length in practice rather than in code.

**BRIR data.** The five needed IR pairs are extracted once from `bbcrd-brirs` and vendored in the repo as stereo WAVs (~100 KB each) under `assets/brir/`, compiled into the binary with `include_bytes!` so the app runs from any directory. The extraction is pinned:

- Source: `http://data.bbcarp.org.uk/bbcrd-brirs/sofa/bbcrdlr_all_speakers.sofa`, 674,116,862 bytes, SHA-256 `42fcadd1c322d352556cc92b61a5c5339d7b52c9ac63ac96c2dfec06a19cd53f` (downloaded and hashed 2026-07-13), MultiSpeakerBRIR convention; upstream repo at commit `c88a293ed81f4aa820bcbc4138f951552819e001` for documentation and LICENSE. The extraction script verifies this hash and refuses a mismatch.
- Selection: emitters at spherical azimuths 0°, ±30°, ±60°, elevation 0°, at head orientation 0°. Verified 2026-07-13 against the file's `EmitterPosition` metadata: all five exist at elevation 0° in spherical degrees, positive azimuth = listener's left (SOFA and ITU-R BS.2051 convention), so +30° → the left 30° seat. Positions are read from that metadata, not trusted from labels. Per-emitter distances vary (1.99-2.71 m); upstream pre-equalised and time-aligned all speakers to a 2 m reference, so no distance compensation is applied.
- Verification before vendoring: each ± pair must mirror - a left-seat IR shows earlier, stronger left-ear onset - checked by onset time and channel energy; WAV channel 1 = left ear.
- The extraction script is kept in the repo for reproducibility, and a NOTICE file under `assets/brir/` carries the CC BY-SA 4.0 attribution, the source URL, byte size and SHA-256, the upstream commit, the speaker→seat mapping actually found, and the SHA-256 of each vendored WAV.

At startup the IRs are resampled to the device rate with rubato when it differs from 48 kHz, before energy normalisation (see Calibration).

**Renderer.** The playback `Renderer` swaps its single sample vector for the three mode buffers plus an atomic mode selector (same pattern as the existing playback `State` atomic). Frames are read from the selected buffer; on mode change the callback runs a short linear crossfade (~10 ms) between old and new buffers - both share the playhead, so content stays sample-aligned and the switch is click-free. A toggle arriving during an active crossfade never interrupts it — requests are deferred, coalescing to the latest, and a new fade starts when the active one completes (deterministic, and 10 ms is faster than a human can cycle). Device-channel behaviour is unchanged: a one-channel device gets the L/R average (a non-spatial fallback - the experiment's operating envelope is wired stereo headphones anyway), wider devices get L/R in the first two channels, and the visual (mono average) and stereo reference taps reflect the frames actually rendered, so the visualiser and AEC consume the spatialised mix with no changes.

**UI.** Each voice appears in the participants panel under `◉ you` as its file stem plus seat label (exact label format decided in the plan; stems are sanitised to a single line like the settings metadata, and duplicate stems display as-is - disambiguating them is the material author's job). The settings panel gains `[s] render: spatial | centred | dry`, cycling in that order, default `spatial`, inert under observable errors exactly like `[v]`/`[e]`, and independent of playback state - before play or after `Ended` it simply selects the buffer the next playback reads. The `[s]` line and key exist only on the voice-mix path: in mic-only mode and on the lone-stereo legacy path the setting is absent and the key does nothing, and the legacy path's output stays bit-for-bit unchanged (regression-tested). Phase 1 lists voices without seat labels; labels arrive with spatialisation.

**Demonstration.** `resonance --input-file alice.wav --input-file bob.wav --input-file carol.wav` on wired headphones; `p` to play. Voices converse from distinct frontal directions; opening settings and pressing `s` mid-overlap flips to centred (same room, voices collapse to one point) and again to dry (Zoom-flat), with no loudness jump and no click. The participants panel names each voice and its direction.

## Key decisions & tradeoffs

- **Per-seat BRIRs over HRTF + synthetic room** - fixed seats make one measured room+head convolution per voice sufficient; rejected hand-rolled image-source reflections + reverb send (more code, hand-tuning, no maintained pure-Rust room crate exists) and dry HRTF (in-head risk undermines the experiment).
- **`bbcrd-brirs` over ASH and SADIE II** - exact azimuth fit, purpose-built dry room, CC BY-SA; ASH's rooms are marginally drier but CC BY-NC-SA plants a non-commercial fence; SADIE II's Lebedev grid doesn't align to round azimuths and its room RT60 is undocumented.
- **Pre-render all three modes at load, over real-time convolution** - static sources make offline rendering equivalent and simpler; it keeps the callback allocation-free by construction and makes exact cross-mode loudness matching possible. Costs ~69 MB/min of material and defers the real-time engine to the live-sources rung. Rejected `sofar`/`hrtf` crates for this rung - offline convolution with the existing `rustfft` needs no new dependency (`docs/research/rust-spatial-audio-crates.md` stands for when live sources arrive).
- **Centred = dry sum through the 0° BRIR** - identical pipeline, placement the only variable (decisions.md §11); computed as one convolution of the sum by linearity.
- **3-way toggle over 2-way** - both controls earn their keep: centred-in-room isolates placement scientifically; dry sum shows the product-vs-status-quo contrast.
- **Seat fill centre-out (-30, +30, -60, +60, 0), CLI order** - two voices sit symmetric ±30°; plain left-to-right would put both on one side.
- **Mono files are voices; a lone stereo file keeps legacy passthrough** - preserves the AEC demo and existing behaviour; spatialising stereo content is ill-defined. A single mono file becomes a one-voice mix (behaviour change: spatialised at -30° by default instead of centre-duplicated).
- **Playback ends after the room tail** - the tail is audible content; truncating it would clip the room. `Ended` fires at buffer end, extending playback by up to 341 ms over the last voice.
- **Per-seat IR energy normalisation at load** - a deterministic guard against dataset level differences confounding placement; rejected by-ear per-seat trims as drift-prone (listening remains the acceptance check).
- **IRs embedded via `include_bytes!`** - the binary runs from any directory; rejected runtime asset paths (a moving part) for 0.5 MB of data.
- **Vendor five extracted IR WAVs + NOTICE over a fetch script** - ~0.5 MB committed beats a network moving part; attribution satisfied in-repo. Extraction reads the hosted SOFA file - the upstream README's static WAVs are no longer on the data server.
- **`[s]` exists only on the voice-mix path** - a render toggle on the legacy stereo passthrough would be a lie (there is nothing to spatialise); absence beats an inert-but-visible control.
- **Crossfade on mode switch over accepting clicks** - a click mid-listening would contaminate exactly the perception being tested; 10 ms linear fade between sample-aligned buffers is cheap and allocation-free.
- **Loudness matched by long-term RMS with shared peak headroom** - exact and offline; rejected a runtime limiter (transformation, pillar 2) and per-mode manual gains (drift-prone).
- **Default mode: spatial** - the headline behaviour; the toggle exists to leave it.

## Risks / unknowns

- **RMS match may not equal perceived loudness match** for speech-weighted content across modes; verify by ear during phase 2 and adjust the matching statistic if needed.
- **Energy normalisation may not fully equalise perceived seat levels** - spectral differences between azimuths survive it, though upstream's ±0.1 dB level alignment means normalisation is belt-and-braces; listening during phase 2 is the acceptance check.
- **The extraction's azimuth sign convention could silently mirror the room** - the onset/energy verification step exists precisely for this; if upstream metadata doesn't match BS.2051 expectations, the NOTICE records what was actually found.
- **The 674 MB SOFA download is a one-off dev-time cost** - the extraction script needs it locally once; nothing at build or run time depends on the network.
- **Startup pre-render time is unmeasured** - FFT convolution of five voices should be well under a second per minute of material, but it happens before the TUI appears; if it's noticeable, it needs a loading indication (out of scope until proven needed).
- **Generic dummy-head BRIRs localise differently per listener** - a named vision risk; the experiment exists to measure it, not this spec to fix it.
- **Centred-in-room places voices *in front*, not "in your head"** - whether that's the right control is an experiment-design question; the 3-way toggle keeps both comparisons available.
- **Memory scales with material length** (~69 MB/min across modes) - fine for test conversations, unbounded in code; documented rather than enforced.
- **CC BY-SA share-alike obligations** attach to the redistributed IR data; the NOTICE covers attribution, and SA applies to the data, not the app code. Worth a re-read before any wider distribution.

## Dependencies

- `docs/research/rust-spatial-audio-crates.md` - crate landscape (none adopted this rung).
- `docs/research/brir-room-acoustics.md` - dataset selection, cost maths, externalisation/intelligibility evidence.
- `bbcrd-brirs` dataset (BBC R&D, CC BY-SA 4.0) - one-off extraction source.
- Existing crates only: `hound`, `rubato`, `rustfft`.
- `docs/decisions.md` §5 (hexagon seats), §7 (polish, not transformation), §11 (toggle experiment); `docs/vision.md` pillars 1-3 and the staged experiment path.

## Phase outline

1. **Synced multi-voice mix** - repeatable `--input-file` (one to five mono WAVs; parse-time error above five, decode-time error for stereo-with-others), sample-aligned dry-sum playback with peak-ceiling protection through the existing `[p]` lifecycle, voices listed by name in the participants panel; a lone stereo file keeps the legacy path bit-for-bit. Demonstrable: two voice WAVs play in sync through one output stream; replay works; the panel lists both.
2. **BRIR spatialisation and render toggle** - extraction script plus vendored BBC IRs with NOTICE, offline three-mode pre-render with loudness matching, `[s]` render toggle (voice-mix path only) with click-free crossfade, seat labels in the participants panel; lone-stereo output regression-tested unchanged. Demonstrable: over headphones the voices converse from distinct frontal directions; `[s]` flips spatial → centred → dry mid-playback with no loudness jump.
