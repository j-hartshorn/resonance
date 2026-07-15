# Resonance - E2E Testing Approach

How we verify the app end to end. This sits on top of, not instead of, unit tests and tests at the seams of deep modules - those cover the internals; this doc covers the outside.

Testability here is an architecture decision: three seams - each arriving when a rung needs it, not necessarily the first rung that touches it - make every slice verifiable from the outside.

## The three seams

1. **Audio source/sink as traits.** The pipeline reads from an `AudioSource` (live mic, or a WAV file paced in real time by the sample clock) and writes to an `AudioSink` (output device, or a WAV file capturing exactly what would have hit the headphones). Tests inject known audio and capture real output; CI needs no audio hardware.

   The local WAV-playback rung deliberately does *not* adopt these general traits yet. Live mic capture is callback-pushed while file playback is output-callback-pulled, and forcing both timing models through one public trait is premature. Instead it verifies the output path through a timing-specific, hardware-free renderer seam in `audio::playback`: the exact callback core, driven directly by tests with no CPAL stream. General `AudioSource`/`AudioSink` ports move to the later client-core/headless/network rung that actually needs interchangeable sources and sinks.

   The spatial rung adopted the *sink half* concretely: `resonance --input-file ... --render-to out.wav` drives the exact production renderer offline at 48 kHz, faster than real time with no device, and writes the stereo WAV the headphones would have received. `tests/cli.rs` uses it for binary-level E2E: time-separated noise voices rendered through the real BRIRs must come out right-dominant then left-dominant (per-window L/R energy, ~5x measured ratios against 2x margins), inside the peak ceiling, at the exact padded length. The echo path is composed in-process instead: an app-level test feeds rendered playback back as a delayed mic echo through `App::frame` and asserts the canceller attenuates it. The mic-side file source still waits for the rung that needs it.
2. **Headless mode.** The client runs without the TUI, driven by CLI flags, emitting the join link on stdout. The TUI is just one frontend over the same core.
3. **Structured event log.** JSON-lines (`peer_connected`, `seat_assigned`, `link_minted`, latency/underrun stats). Tests assert on events, never scrape the TUI.

## The first E2E test: two clients, one audio file

```bash
resonance host --headless --source alice.wav --sink /dev/null --events a.jsonl
# harness reads the join link from stdout
resonance join <link> --headless --source silence.wav --sink received.wav --events b.jsonl
```

Run for a fixed duration, shut down, assert:

- **Connection**: `peer_connected` in both event logs; clean exits. Identical on loopback (CI) and across two machines on the LAN.
- **Latency**: align `received.wav` against `alice.wav` by cross-correlation (prepend a chirp for sharp alignment); the offset is pipeline+network latency; assert under budget. Caveat: file injection bypasses mic/speaker device latency - this measures the pipeline, not true mouth-to-ear.
- **Dropouts**: scan aligned energy envelopes for gaps; assert none over threshold.
- **Fidelity**: start with spectral distance / SNR on aligned signals; graduate to ViSQOL (open-source perceptual metric, MOS-like score, fullband) wrapped as an external binary when a human-correlated number is worth having.

This one test exercises capture → encode → encrypt → network → decrypt → decode → render.

## The four layers

1. **In-process simulation** - multiple client cores in one test process, in-memory transport, mock clock. No sockets, no realtime, no flake. Home of session logic tests: seat assignment, link minting, host-leaves-session-continues, bad-link rejection. Milliseconds per test.
2. **Process-level E2E** - the two-client test above, scaled to N clients. Real UDP, real codec, real timing, on loopback or LAN.
3. **Degraded networks** - same tests through simulated latency/jitter/loss. macOS: `dnctl`/`pfctl` (dummynet). Industrial option: Linux containers with `tc netem` per client, which also enables NAT-ish topologies for join-flow tests. Deferred until the happy path is solid.
4. **Humans** - the spatial/centred toggle experiment from the vision. No harness replaces ears.

## Mapping concerns to tests

### Spatial audio

Stereo output is measurable - the single-client version of this already runs in CI via `--render-to` (see above). For N clients: give each a distinct tone/band, then in client X's stereo sink measure per-source ILD (left/right energy ratio) and ITD (GCC-PHAT):

- Each source's measured azimuth matches its seat.
- **Consistency**: A's measured azimuth for B ≈ −(B's for A).
- **Sticky seats**: churn clients in and out; a surviving source's ILD/ITD never moves.
- **Toggle**: in centred mode, ILD ≈ 0 for every source.

### Mix protection

N overlapping sources at full level: output peak stays below 0 dBFS (limiter works) and each source remains spectrally detectable (nobody squashed out).

### Session lifecycle

Layer 1 primarily, re-run key paths at layer 2: host leaves → remaining peers still exchange audio; any member mints a fresh link → newcomer joins; wrong secret → rejected with the right event.

### Soak

One long-running layer 2 test (hours): no underruns, no drift-induced latency creep in the event log stats. Catches real-time audio's classic slow failures (sound-card clock drift, buffer creep).

## Implication for the tracer bullets

The two-client test above is a milestone, not the first slice - per AGENTS.md, we climb to it in fine-grained rungs (binary runs → local audio in → local audio out → loopback pair). The seams matter early though: `--headless`, file source/sink, and the event log are the product's spine, and each rung should adopt the ones it touches so every slice stays verifiable from the outside. Local WAV playback is the exception noted above - it proves the output path with a hardware-free renderer seam and leaves the general file source/sink ports to the later client-core/headless/network rung.
