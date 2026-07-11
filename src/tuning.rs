/// FFT size in samples; larger = finer frequency detail, smearier in time (bin width = rate / WINDOW).
pub const WINDOW: usize = 4096;
/// Bottom of the displayed range in Hz; first bucket starts here.
pub const F_LOW: f32 = 75.0;
/// Top of the displayed range in Hz; clamped to Nyquist on low-rate devices.
pub const F_HIGH: f32 = 10_000.0;
/// Overall bar height multiplier applied after GAMMA; raise if bars sit too low.
pub const GAIN: f32 = 40.0;
/// Display exponent on bucket power: 1.0 = energy (punchy, peaky), 0.5 = amplitude, lower = more compressed.
pub const GAMMA: f32 = 0.5;
/// Treble tilt (f/F_LOW)^EQ_EXP so high buckets aren't dwarfed; 0 = flat, higher = brighter.
pub const EQ_EXP: f32 = 0.85;
/// Seconds for a bar to release to 10% after the signal stops; attack is instant.
pub const DECAY_S: f32 = 1.0;
/// Render/analysis ticks per second; also paces the envelope release.
pub const FPS: u32 = 120;
/// Mic ring buffer in samples (~340 ms at 48 kHz); overflow drops the newest samples.
pub const RING_CAPACITY: usize = 16_384;
