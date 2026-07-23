const MIN_FFT_LENGTH: usize = 4096;
const BASELINE_SAMPLE_RATE: u32 = 48_000;
/// Hard cap on visual content columns; the analyser and UI never exceed this width.
pub const VISUAL_CONTENT_CAP: usize = 846;

/// Returns the smallest power-of-two FFT length that preserves baseline bin width.
pub const fn fft_length(sample_rate: u32) -> usize {
    let mut length = MIN_FFT_LENGTH;
    while (sample_rate as u64) * (MIN_FFT_LENGTH as u64)
        > (BASELINE_SAMPLE_RATE as u64) * (length as u64)
    {
        length *= 2;
    }
    length
}
/// Converts a millisecond duration to a sample count at the given rate, rounding up.
pub const fn samples_at_rate(ms: u64, sample_rate: u32) -> usize {
    (sample_rate as u64 * ms).div_ceil(1000) as usize
}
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
/// Amplitude-mode height multiplier applied after AMPLITUDE_GAMMA; raise if bars sit too low.
pub const AMPLITUDE_GAIN: f32 = 3.5;
/// Amplitude-mode exponent on per-tick RMS: 1.0 = linear, 0.5 = square-root compression.
pub const AMPLITUDE_GAMMA: f32 = 0.5;
/// Mapped-level floor: raw levels at or below this map to 0, above it rescale continuously to 0..1.
pub const AMPLITUDE_FLOOR: f32 = 0.10;
/// Seconds for a bar to release to 10% after the signal stops; attack is instant.
pub const DECAY_S: f32 = 1.0;
/// Render/analysis ticks per second; also paces the envelope release.
pub const FPS: u32 = 120;
/// Minimum mic ring capacity in samples; overflow drops the newest samples.
pub const MIN_RING_CAPACITY: usize = 16_384;
/// Playback peak ceiling as linear amplitude (-1 dBFS = 10^(-1/20)); one shared factor scales all mode buffers down only when their joint peak exceeds this.
pub const PEAK_CEILING: f32 = 0.891_250_9;
/// Linear crossfade duration on a render-mode switch, in seconds; long enough to defeat a click, short enough to feel instant.
pub const CROSSFADE_S: f32 = 0.010;
/// Dry-lane calibration: a mono pair (d, d) carries twice the stereo energy of the same signal through a unit-energy stereo IR, so the dry lane is scaled by 1/√2 to match the convolved lanes.
pub const DRY_LANE_SCALE: f32 = std::f32::consts::FRAC_1_SQRT_2;
/// Partitioned-convolution block size for the ingress BRIR convolver; the ingress accumulator emits blocks in multiples of this.
pub const CONVOLVE_PARTITION_LEN: usize = 64;
/// Marks the peer gone after this long with no accepted packet of either type.
pub const PEER_TIMEOUT_MS: u64 = 3_000;
/// Playout prebuffer target; audio stays silent until this many frames are queued and refills after an underrun.
pub const PREBUFFER_MS: u64 = 30;
/// Playout ring capacity; absorbs delivery jitter and resampler bursts comfortably above the prebuffer.
pub const PLAYOUT_RING_MS: u64 = 250;
/// Audio frame duration; the send path packetises this many milliseconds of capture per datagram.
pub const AUDIO_FRAME_MS: u64 = 10;
/// Encoder bitrate; hybrid fullband speech is transparent around here, raise if ears disagree.
#[allow(dead_code)]
pub const OPUS_BITRATE_BPS: i32 = 40_000;
/// Encoder effort 0-10.
#[allow(dead_code)]
pub const OPUS_COMPLEXITY: i32 = 10;
/// Ping cadence; liveness/mute pings are sent this often and immediately on a mute change.
pub const PING_INTERVAL_MS: u64 = 200;
