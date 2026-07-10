# Research: Terminal Audio Visualisation

## Scope
Factual reference guide exploring prior art in real-time terminal audio spectrum visualisation. This document examines the architecture, DSP pipelines, smoothing algorithms, and terminal rendering strategies of `scope-tui` and `cava`, and surveys the macOS audio capture ecosystem. It serves as a technical foundation for implementing real-time frequency-domain bar meters in the "resonance" voice chat client.

## Summary
- **Audio Capture Decoupling**: Real-time terminal visualisers run audio capture on a dedicated high-priority callback thread and push raw samples immediately into a lock-free queue or cross-thread channel. Heavy operations (like FFT, smoothing, and terminal rendering) are completely decoupled from this callback.
- **Dynamic OS Buffer Sizes**: Audio backends (specifically macOS CoreAudio, WASAPI, and Android) routinely disregard requests for fixed hardware buffer sizes (`cpal::BufferSize::Fixed`). A sliding ring buffer is required on the consumer side to guarantee consistent chunk sizes for FFT windowing.
- **Logarithmic Spacing**: Visualisers map FFT frequency bins to terminal bar buckets using natural logarithmic (`ln()`) or base-10 logarithmic (`log10()`) scaling to match human hearing. Minimum bandwidth constraints are needed to prevent low-frequency buckets from clumping together.
- **Equalisation (EQ) Balancing**: Higher frequencies naturally carry lower acoustic energy. CAVA balances this by multiplying raw FFT magnitudes by a frequency-dependent equalization factor of `frequency^0.85` and normalising bucket widths by dividing by the number of bins.
- **Dual Temporal-Spatial Smoothing**: CAVA's highly-regarded visual smoothness relies on three combined filters:
  - A quadratic fall-off (gravity-style) filter that slows decaying peaks over time.
  - A temporal infinite impulse response (IIR) integral filter to smooth out fast amplitude jitter.
  - A spatial exponential decay filter (Monstercat-style) that blends peak values into adjacent bars.
- **Sub-cell Resolution**: Standard vertical characters only provide row-level terminal height resolution. Both projects use Unicode block sub-characters (`\u2581` to `\u2588`) to increase vertical resolution by 8x per row.

---

## 1. scope-tui (Oscilloscope/Vectorscope/Spectroscope)
[`scope-tui`](https://github.com/alemidev/scope-tui) is a cross-platform oscilloscope, vectorscope, and spectroscope built in Rust using the `ratatui` crate.

### Overall Architecture
`scope-tui` is structured as a standard Rust binary crate with a library backend:
- `src/lib.rs` exports its primary modules: `display`, `input`, `music`, `cfg`, and `app`.
- `src/main.rs` is the binary entry point.
- It leverages a decoupled, push-driven architecture where audio streams push data blocks to a central coordinator.

### Audio Capture Backend
The audio capture system is abstraction-driven via the `DataSource<T>` trait defined in [`src/input/mod.rs`](https://github.com/alemidev/scope-tui/blob/dev/src/input/mod.rs):
- **Cross-platform**: Uses the [`cpal`](https://github.com/rustaudio/cpal) crate (v0.15) for generic audio input capture on macOS, Windows, and Linux.
- **Linux**: Includes an optional native PulseAudio driver backed by [`libpulse-binding`](https://crates.io/crates/libpulse-binding) (v2.30) and [`libpulse-simple-binding`](https://crates.io/crates/libpulse-simple-binding) (v2.29).
- **macOS Behaviour**: Under macOS, `cpal` binds to the CoreAudio system backend. It is limited to capturing active input devices (e.g. microphones) and does not natively support system loopback capture unless a virtual driver (like BlackHole) is installed.
- **Cross-thread Transfer**: In [`src/input/cpal.rs`](https://github.com/alemidev/scope-tui/blob/dev/src/input/cpal.rs), CPAL's input callback converts interleaved samples into a channel-separated 2D vector (`Matrix<f64>`) using the `stream_to_matrix` helper. It transfers this matrix using a standard `std::sync::mpsc::channel()` to the consumer thread. The visualizer thread blocks on this channel using `recv_timeout()`.

### DSP Pipeline (Spectroscope Mode)
The spectroscope implementation resides in [`src/display/spectroscope.rs`](https://github.com/alemidev/scope-tui/blob/dev/src/display/spectroscope.rs):
- **FFT Library**: Uses [`rustfft`](https://github.com/ejmahler/RustFFT) (v6.3) to calculate forward FFTs on `f64` complex numbers.
- **Window Size**: The FFT size (`sample_len`) is defined by `buffer_size * average`, where `buffer_size` is the default input capture block size (configured in options) and `average` is a user-adjustable running average of consecutive blocks (default is `1`).
- **Hop/Overlap**: There is no overlap/hop configuration. It processes non-overlapping, sequential blocks as they arrive from the audio channel. The hop size is exactly equal to the buffer size (0% overlap).
- **Windowing**: Optionally applies a Hann window to samples before processing. The Hann window is implemented manually:
  ```rust
  let multiplier = 0.5 * (1.0 - (2.0 * std::f64::consts::PI * i as f64 / samples_len).cos());
  ```
- **Normalisation**: Divides incoming samples by the maximum absolute amplitude value in the current chunk (`max_val`) to prevent signal clipping or out-of-scale values.
- **Logarithmic Mapping**: Maps complex frequency bins to coordinates:
  - **X Axis (Log-spaced frequency)**: Takes the natural log of the frequency bin: `(i as f64 * resolution).ln()`, where `resolution = sample_rate / sample_len`.
  - **Y Axis (Amplitude level)**: Depending on user preference, either the raw magnitude `(re*re + im*im).sqrt()` or its natural logarithm `magnitude.ln()`.

### Rendering, Event Loop, and Frame Pacing
- **Pacing**: Paced entirely by the data source's capture rate (push-driven). The loop in [`src/app.rs`](https://github.com/alemidev/scope-tui/blob/dev/src/app.rs) blocks on `source.recv()`. For a buffer size of 1024 frames at 44.1 kHz, the redraw cycle runs every `1024 / 44100` seconds (~23.2ms or ~43fps).
- **Rendering Widget**: Draws on a `ratatui::widgets::Chart` widget, which wraps a coordinate-based `Canvas`.
- **Sub-cell Markers**: Renders with `ratatui::symbols::Marker::Braille` by default (giving 2x4 sub-pixel resolution per character block) or falls back to `Marker::Dot`.
- **Input Polling**: Keyboard and terminal resize events are polled in a non-blocking loop right after drawing:
  ```rust
  while event::poll(Duration::from_millis(0))? {
      let event = event::read()?;
      ...
  }
  ```

---

## 2. cava (Console-based Audio Visualiser)
[`cava`](https://github.com/karlstav/cava) is the canonical terminal spectrum analyser, written in C. It is highly optimized and widely celebrated for its organic, smooth visual output.

### FFT and Buffer Pipeline
- **Pacing**: Frame rate defaults to `60` fps (`framerate = 60` in configuration).
- **Dual-FFT Architecture**: In [`cavacore.c`](https://github.com/karlstav/cava/blob/master/cavacore.c), CAVA uses two distinct FFT plans (leveraging `fftw3`) to achieve high resolution in the low end without sacrificing response latency in high frequencies:
  - **Bass FFT**: Buffer size is `FFTbassbufferSize = fft_buffer_size * 2` (e.g. 8192 samples at 44.1 kHz). This calculates frequencies below `100` Hz.
  - **Mid/Treble FFT**: Buffer size is `FFTbufferSize = fft_buffer_size` (e.g. 4096 samples at 44.1 kHz). This calculates frequencies above `100` Hz.
  - *Note*: `fft_buffer_size` scales with sample rate. For 44.1 kHz, it is initialized to 512 and multiplied by 8, yielding 4096.
- **Windowing**: Pre-calculates Hann window multiplier tables during initialization and applies them to both left and right buffers before execution:
  ```c
  multiplier[i] = 0.5 * (1 - cos(2 * M_PI * i / (FFTbufferSize - 1)));
  ```

### Bin-to-Bar Mapping & EQ Balancing
- **Logarithmic Spacing**: Spreads the frequency spectrum across `number_of_bars` logarithmically, bounded by `lower_cutoff_freq` (default `50` Hz) and `higher_cutoff_freq` (default `10000` Hz):
  ```c
  double frequency_constant = log10((float)lower_cut_off / (float)upper_cut_off) / (1.0 / ((float)number_of_bars + 1.0) - 1.0);
  double bar_distribution_coefficient = frequency_constant * (-1.0) + ((float)n + 1.0) / ((float)number_of_bars + 1.0) * frequency_constant;
  cut_off_frequency[n] = upper_cut_off * pow(10, bar_distribution_coefficient);
  ```
- **Minimum Bandwidth Constraint**: Prevents adjacent bins from overlapping or collapsing onto the same index. If bars are too close, they are pushed apart by `min_bandwidth = rate / FFTbassbufferSize` (5.38 Hz at 44.1 kHz).
- **Equalisation (EQ) Balancing**:
  - Raw high-frequency amplitudes are lower due to natural sound roll-off. CAVA compensates by applying a frequency power-scaling factor:
    ```c
    eq[n] = (1.0 / pow(2, 28)) * pow(cut_off_frequency[n + 1], 0.85);
    ```
  - Normalises by the FFT buffer size: divided by `log2(FFTbufferSize)` (or `log2(FFTbassbufferSize)` for bass).
  - Normalises by the bar's frequency bandwidth (dividing by the number of bins in that bar: `upper_bin - lower_bin + 1`), converting a raw sum of magnitudes into an average energy density.

### Smoothing Recipe (The "Secret Sauce")
CAVA combines three different smoothing models inside [`cavacore.c`](https://github.com/karlstav/cava/blob/master/cavacore.c):

#### 1. Temporal Smoothing: Quadratic Gravity Fall-Off
When the current amplitude `cava_out[n]` is lower than the previous frame, a physical "gravity" model simulates a falling bar:
```c
double framerate_mod = 66.0 / p->framerate;
double gravity_mod = pow(framerate_mod, 2.5) * 2.0 / p->noise_reduction;

if (cava_out[n] < p->prev_cava_out[n] && p->noise_reduction > 0.1) {
    cava_out[n] = p->cava_peak[n] * (1.0 - (p->cava_fall[n] * p->cava_fall[n] * gravity_mod));
    if (cava_out[n] < 0.0) cava_out[n] = 0.0;
    p->cava_fall[n] += 0.028;  // Time step increments
} else {
    p->cava_peak[n] = cava_out[n];
    p->cava_fall[n] = 0.0;
}
p->prev_cava_out[n] = cava_out[n];
```

#### 2. Temporal Smoothing: Infinite Impulse Response (IIR) Integral Filter
To smooth out high-frequency noise and jitter, a low-pass integrator is applied:
```c
double integral_mod = pow(framerate_mod, 0.1);
cava_out[n] = p->cava_mem[n] * p->noise_reduction / integral_mod + cava_out[n];
p->cava_mem[n] = cava_out[n];
```
- `noise_reduction` defaults to `77` (passed as `0.77` into core calculations).
- Values exceeding `1.0` (peak limits) trigger `autosens` (automatic sensitivity adjustment) to scale down inputs dynamically.

#### 3. Spatial Smoothing: Monstercat-Style Adjacent Blending
To prevent narrow spikes and create a unified, wave-like aesthetic, CAVA spreads peaks across adjacent bars:
- **Monstercat Filter** (exponential decay, default `monstercat = 0` (off) in config, but typically set to `1.5` if enabled):
  For each bar `z` and adjacent bars `m_y` at distance `de = |z - m_y|`:
  ```c
  bars[m_y] = max(bars[z] / pow(monstercat * 1.5, de), bars[m_y]);
  ```
- **Waves Filter** (parabolic decay):
  Scales down peak heights by a divisor of `1.25` and spreads them quadratically:
  ```c
  bars[m_y] = max(bars[z] - height_normalizer * pow(de, 2), bars[m_y]);
  ```

### Terminal Rendering
In [`output/terminal_noncurses.c`](https://github.com/karlstav/cava/blob/master/output/terminal_noncurses.c), CAVA uses UTF-8 sub-cell block characters to draw vertical bars bottom-up. This achieves 8 steps of fractional height per terminal row, dramatically increasing vertical resolution:

| Height Fraction | Character | Hex Code | UTF-8 Name |
| :--- | :---: | :--- | :--- |
| **0/8** | *(Space)* | `\u0020` | Space |
| **1/8** | ` ` | `\u2581` | Lower One Eighth Block |
| **2/8** | `▂` | `\u2582` | Lower One Quarter Block |
| **3/8** | `▃` | `\u2583` | Lower Three Eighths Block |
| **4/8** | `▄` | `\u2584` | Lower Half Block |
| **5/8** | `▅` | `\u2585` | Lower Five Eighths Block |
| **6/8** | `▆` | `\u2586` | Lower Three Quarters Block |
| **7/8** | `▇` | `\u2587` | Lower Seven Eighths Block |
| **8/8** | `█` | `\u2588` | Full Block |

---

## 3. macOS Input Capture & Audio Ecosystem
Capturing real-time system output and input on macOS poses several unique backend constraints that must be handled gracefully in "resonance".

### The CoreAudio CPal Backend
- **CoreAudio Pull Model**: CoreAudio operates on a pull-based stream architecture. It executes the input/output callback on a dedicated, high-priority real-time kernel thread.
- **Dynamic Buffer Sizes**: On macOS, `cpal` wraps CoreAudio. If a stream is opened with `cpal::BufferSize::Fixed(N)`, CoreAudio may ignore this constraint depending on the active hardware configuration. In many cases, it feeds buffers of variable sizes (e.g., slices of 128, 256, or 512 frames) depending on CPU pressure and system routing.
- **Latency & Callback Constraints**: Any locking or heavy DSP calculations inside the CoreAudio callback will block the kernel audio thread, immediately resulting in dropped buffers (manifesting as crackling or pops in system output) or deadlocks. 

### macOS System Audio Loopback
Unlike Windows (WASAPI Loopback) and Linux (PulseAudio/PipeWire Monitors), macOS has no native, built-in system-wide loopback capture mechanism.
- **Virtual Audio Drivers**: Capturing speaker output on macOS historically required third-party kernel extensions or virtual audio drivers like:
  - **BlackHole** (Open-source virtual audio driver, 2ch, 16ch, or 64ch configurations).
  - **Loopback** (Proprietary virtual cable system by Rogue Amoeba).
- **CoreAudio Taps (macOS 14.2+)**: Modern macOS versions include a system tap API (built into ScreenCaptureKit). This allows capturing a stereo system audio mix natively without third-party virtual drivers. CAVA supports this under its CoreAudio backend via the `tap` and `tap_mono` source options.

---

## 4. Lessons for Resonance
To build a high-performance, visually spectacular frequency-domain bar meter in "resonance", the following architectural patterns are directly derived from the analysed prior art:

### Recommended DSP Parameters

| Parameter | Recommended Value | Source / Justification |
| :--- | :--- | :--- |
| **Frame Rate** | **30 fps** | Balanced trade-off between terminal drawing overhead and responsive animations. |
| **FFT Window Size** | **1024 or 2048 samples** | `scope-tui` and `cava` use 1024/4096 bins for detailed frequency resolution. 1024 bins at 48 kHz yields a frequency resolution of 46.8 Hz per bin. |
| **FFT Hop Size** | **512 samples** | Running a 1024 FFT with a 512-sample hop (50% overlap) at 48 kHz guarantees the visualiser updates every 10.6ms, ensuring smooth transitions. |
| **Frequency Spacing** | **Mel or Logarithmic** | Distribute frequencies logarithmically (like Mel scale or CAVA's base-10 log spacing) to match the human auditory system's resolution. |
| **Minimum Bandwidth** | **~5 Hz** | Essential for preventing multiple low-frequency bars from mapping to the same FFT bin index. |
| **Equalisation (EQ)** | **Pink Noise / `f^0.85` Scaling** | Amplify high frequencies by `f^0.85` to offset the physical decrease in high-end acoustic energy. Normalise bar energy by dividing by the bin count. |

### Decoupled Sliding Ring Buffer Architecture
To address dynamic buffer sizes and maintain real-time performance on macOS CoreAudio:
1. **Real-time Audio Thread**: Implement a lock-free ring buffer (e.g. using the `ringbuf` crate). In the CPAL input callback, immediately push incoming raw `f32` audio samples to the ring buffer and return. No processing, no allocation, no locks.
2. **Visualisation Thread**: Run a dedicated render loop at 30 fps (using `tokio` or a standard thread). On each frame, pull the last 1024 samples from the ring buffer, apply the Hann window, and execute the FFT. This guarantees a consistent FFT window size regardless of the buffer size delivered by CoreAudio.

### Recommended Smoothing Architecture
To achieve organic, rhythmic decay animations with fast attack and slow exponential decay:
- **Fast Attack**: Immediately apply a rising value if the new FFT energy exceeds the current bar's height.
- **Slow Decay (300-500ms)**: Implement CAVA's **quadratic gravity model** or a **decaying IIR filter**. For an IIR filter:
  $$\text{bar\_height}_n = \alpha \times \text{bar\_height}_{n-1} + (1 - \alpha) \times \text{fft\_energy}_n$$
  - At 30 fps, an $\alpha \approx 0.75 - 0.85$ matches a decay time-constant of 300-500ms.
- **Monstercat Spreading (Optional)**: If group bars are rendered together, blending peaks to adjacent bins using the CAVA formula:
  $$\text{bars}[m] = \max(\text{bars}[z] / 1.5^{|z-m|}, \text{bars}[m])$$
  prevents sparse, jittery columns and creates a solid, unified landscape.

### Sub-cell Block Character Rendering
Instead of using Ratatui's heavy canvas/chart coordinate systems (which carry high rendering and layout calculation overhead), we should implement a custom lightweight widget that draws bars directly to the terminal buffer:
- For vertical bars, use the **Lower Block** characters (`\u2581` to `\u2588`).
- Map each bar height into character cells:
  - Integer part determines how many **Full Blocks** (`█`) are drawn vertically.
  - Fractional remainder (value in $[0..7]$) determines the exact fractional **Lower Block** character that caps the column.
- This results in a highly compact, low-overhead monochrome visualiser running at a stable 30 fps.

---

## Key References
- **`scope-tui/src/input/cpal.rs`** — CPAL cross-platform capture loop.
- **`scope-tui/src/display/spectroscope.rs`** — RustFFT spectroscope, windowing, and logarithmic scaling.
- **`cava/cavacore.c`** — Dual-FFT architecture, log frequency constants, EQ models, gravity, and integral smoothing formulas.
- **`cava/output/terminal_noncurses.c`** — 1/8 Unicode sub-cell terminal block rendering values.
