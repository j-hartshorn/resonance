use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, Stream};
use ringbuf::HeapRb;
use ringbuf::traits::{Consumer, Producer, Split};

use super::batch::{BatchMeta, Feed, META_RING_CAPACITY, MetaConsumer};
use super::clip::{ClipError, PreparedClip};
use crate::tuning::{MIN_RING_CAPACITY, fft_length};

type VisualProducer = ringbuf::HeapProd<f32>;
type VisualConsumer = ringbuf::HeapCons<f32>;
pub(crate) type ReferenceConsumer = ringbuf::HeapCons<[f32; 2]>;

#[derive(Debug)]
pub(crate) enum PlaybackError {
    Clip(ClipError, PathBuf),
    StereoVoice(PathBuf),
    NoDefaultDevice,
    DefaultOutputConfig(cpal::Error),
    UnsupportedFormat(SampleFormat),
    BuildStream(cpal::Error),
    PlayStream(cpal::Error),
}

impl PlaybackError {
    pub(crate) fn message(&self) -> String {
        match self {
            PlaybackError::Clip(err, path) => err.message(path),
            PlaybackError::StereoVoice(path) => {
                let name = path.to_string_lossy();
                format!("Input file '{name}' is stereo; multi-voice playback requires mono voices.")
            }
            PlaybackError::NoDefaultDevice => {
                "No default output device found. Check that headphones or another output device is \
                 connected and enabled."
                    .to_string()
            }
            PlaybackError::DefaultOutputConfig(err) => format!(
                "Could not read the default output device's configuration: {err}. The device may \
                 be unavailable or not support output."
            ),
            PlaybackError::UnsupportedFormat(format) => format!(
                "The default output device uses an unsupported sample format ({format}). Only f32, \
                 i16 and u16 are supported."
            ),
            PlaybackError::BuildStream(err) => {
                format!("Could not open the output stream: {err}.")
            }
            PlaybackError::PlayStream(err) => {
                format!("Could not start the output stream: {err}.")
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PlaybackState {
    Ready,
    Playing,
    Ended,
    Error,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Ready,
    StartRequested,
    Playing,
    Ended,
}

impl State {
    fn from_u8(value: u8) -> State {
        match value {
            1 => State::StartRequested,
            2 => State::Playing,
            3 => State::Ended,
            _ => State::Ready,
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            State::Ready => 0,
            State::StartRequested => 1,
            State::Playing => 2,
            State::Ended => 3,
        }
    }
}

const LATENCY_UNSET: u64 = u64::MAX;

struct Shared {
    state: AtomicU8,
    failed: AtomicBool,
    latency_ns: AtomicU64,
}

impl Shared {
    fn new() -> Shared {
        Shared {
            state: AtomicU8::new(State::Ready.as_u8()),
            failed: AtomicBool::new(false),
            latency_ns: AtomicU64::new(LATENCY_UNSET),
        }
    }

    fn publish_latency(&self, latency: Duration) {
        let nanos = u64::try_from(latency.as_nanos()).unwrap_or(LATENCY_UNSET - 1);
        self.latency_ns.store(nanos, Ordering::Release);
    }

    fn latency(&self) -> Option<Duration> {
        match self.latency_ns.load(Ordering::Acquire) {
            LATENCY_UNSET => None,
            nanos => Some(Duration::from_nanos(nanos)),
        }
    }
}

fn device_latency(timestamp: cpal::OutputStreamTimestamp) -> Duration {
    timestamp.playback.duration_since(timestamp.callback)
}

pub(crate) struct Playback {
    pub(crate) stream: Stream,
    pub(crate) handle: PlaybackHandle,
}

impl Playback {
    pub(crate) fn start(paths: &[PathBuf]) -> Result<Playback, PlaybackError> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or(PlaybackError::NoDefaultDevice)?;
        let output_device = device
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        let supported = device
            .default_output_config()
            .map_err(PlaybackError::DefaultOutputConfig)?;

        let format = supported.sample_format();
        ensure_supported_format(format)?;
        let device_rate = supported.sample_rate();
        let device_channels = supported.channels().max(1) as usize;
        let config = supported.config();

        let source = load_source(paths, device_rate)?;
        let output_rate = device_rate;

        let shared = Arc::new(Shared::new());
        let (producer, consumer) = HeapRb::<f32>::new(ring_capacity(output_rate)).split();
        let (reference_producer, reference) =
            HeapRb::<[f32; 2]>::new(ring_capacity(output_rate)).split();
        let (reference_meta_producer, reference_meta) =
            HeapRb::<BatchMeta>::new(META_RING_CAPACITY).split();
        let renderer = Renderer::new(
            source.samples,
            source.channels,
            device_channels,
            shared.clone(),
            producer,
            Feed::new(reference_producer, reference_meta_producer),
        );

        let stream = build_stream(&device, config, format, renderer, shared.clone())?;
        stream.play().map_err(PlaybackError::PlayStream)?;

        let handle = PlaybackHandle {
            shared,
            visual: consumer,
            reference,
            reference_meta,
            reference_channels: device_channels.min(2),
            output_rate,
            output_device,
            file_name: source.file_name,
            voices: source.voices,
        };
        Ok(Playback { stream, handle })
    }
}

#[derive(Debug)]
struct Source {
    samples: Vec<f32>,
    channels: usize,
    voices: Vec<String>,
    file_name: String,
}

fn load_source(paths: &[PathBuf], target_rate: u32) -> Result<Source, PlaybackError> {
    let multi_voice = paths.len() > 1;
    let mut clips = Vec::with_capacity(paths.len());
    for path in paths {
        let clip = PreparedClip::from_path(path, target_rate)
            .map_err(|err| PlaybackError::Clip(err, path.to_path_buf()))?;
        if multi_voice && clip.channels() != 1 {
            return Err(PlaybackError::StereoVoice(path.to_path_buf()));
        }
        clips.push(clip);
    }
    let file_name = basename(&paths[0]);
    if paths.len() == 1 && clips[0].channels() == 2 {
        let samples = clips.into_iter().next().unwrap().into_samples();
        return Ok(Source {
            samples,
            channels: 2,
            voices: Vec::new(),
            file_name,
        });
    }
    let voices = paths.iter().map(|path| stem(path)).collect();
    let buffers: Vec<Vec<f32>> = clips.into_iter().map(PreparedClip::into_samples).collect();
    Ok(Source {
        samples: super::mix::mix(&buffers),
        channels: 1,
        voices,
        file_name,
    })
}

pub(crate) struct PlaybackHandle {
    shared: Arc<Shared>,
    visual: VisualConsumer,
    pub(crate) reference: ReferenceConsumer,
    pub(crate) reference_meta: MetaConsumer,
    reference_channels: usize,
    output_rate: u32,
    output_device: String,
    file_name: String,
    voices: Vec<String>,
}

impl PlaybackHandle {
    pub(crate) fn request_play(&self) {
        loop {
            let current = self.shared.state.load(Ordering::Acquire);
            match State::from_u8(current) {
                State::Ready | State::Ended => {
                    if self
                        .shared
                        .state
                        .compare_exchange(
                            current,
                            State::StartRequested.as_u8(),
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return;
                    }
                }
                State::StartRequested | State::Playing => return,
            }
        }
    }

    pub(crate) fn state(&self) -> PlaybackState {
        if self.shared.failed.load(Ordering::Acquire) {
            return PlaybackState::Error;
        }
        match State::from_u8(self.shared.state.load(Ordering::Acquire)) {
            State::Ready | State::StartRequested => PlaybackState::Ready,
            State::Playing => PlaybackState::Playing,
            State::Ended => PlaybackState::Ended,
        }
    }

    pub(crate) fn output_rate(&self) -> u32 {
        self.output_rate
    }

    pub(crate) fn output_device(&self) -> &str {
        &self.output_device
    }

    pub(crate) fn file_name(&self) -> &str {
        &self.file_name
    }

    pub(crate) fn voices(&self) -> &[String] {
        &self.voices
    }

    pub(crate) fn drain_visual(&mut self, out: &mut [f32]) -> usize {
        self.visual.pop_slice(out)
    }

    pub(crate) fn output_latency(&self) -> Option<Duration> {
        self.shared.latency()
    }

    pub(crate) fn reference_channels(&self) -> usize {
        self.reference_channels
    }

    #[cfg(test)]
    pub(crate) fn fail(&self) {
        self.shared.failed.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn publish_output_latency(&self, latency: Duration) {
        self.shared.publish_latency(latency);
    }
}

pub(crate) struct Renderer {
    samples: Vec<f32>,
    file_channels: usize,
    device_channels: usize,
    frames: usize,
    playhead: usize,
    shared: Arc<Shared>,
    tap: VisualProducer,
    reference: Feed<[f32; 2]>,
}

impl Renderer {
    fn new(
        samples: Vec<f32>,
        file_channels: usize,
        device_channels: usize,
        shared: Arc<Shared>,
        tap: VisualProducer,
        reference: Feed<[f32; 2]>,
    ) -> Renderer {
        let frames = samples.len() / file_channels;
        Renderer {
            samples,
            file_channels,
            device_channels,
            frames,
            playhead: 0,
            shared,
            tap,
            reference,
        }
    }

    #[cfg(test)]
    pub(crate) fn render<T>(&mut self, output: &mut [T])
    where
        T: SizedSample + FromSample<f32>,
    {
        self.render_at(output, Instant::now(), Duration::ZERO);
    }

    pub(crate) fn render_at<T>(&mut self, output: &mut [T], instant: Instant, latency: Duration)
    where
        T: SizedSample + FromSample<f32>,
    {
        let (offered, admitted) = if self.shared.failed.load(Ordering::Acquire) {
            self.fill_silence(output)
        } else {
            let mut state = State::from_u8(self.shared.state.load(Ordering::Acquire));
            if state == State::StartRequested {
                self.playhead = 0;
                state = State::Playing;
                self.shared
                    .state
                    .store(State::Playing.as_u8(), Ordering::Release);
            }
            if state == State::Playing {
                self.render_playing(output)
            } else {
                self.fill_silence(output)
            }
        };
        self.reference.commit(offered, admitted, instant, latency);
    }

    fn render_playing<T>(&mut self, output: &mut [T]) -> (usize, usize)
    where
        T: SizedSample + FromSample<f32>,
    {
        let file_channels = self.file_channels;
        let device_channels = self.device_channels;
        let frames = self.frames;
        let mut offered = 0;
        let mut admitted = 0;
        for frame in output.chunks_mut(device_channels) {
            let (pair, mono) = if self.playhead < frames {
                let base = self.playhead * file_channels;
                self.playhead += 1;
                write_frame(frame, &self.samples, base, file_channels, device_channels)
            } else {
                write_silence(frame);
                ([0.0, 0.0], 0.0)
            };
            let _ = self.tap.try_push(mono);
            offered += 1;
            admitted += usize::from(self.reference.samples.try_push(pair).is_ok());
        }
        if self.playhead >= frames {
            self.shared
                .state
                .store(State::Ended.as_u8(), Ordering::Release);
        }
        (offered, admitted)
    }

    fn fill_silence<T: Sample>(&mut self, output: &mut [T]) -> (usize, usize) {
        let mut offered = 0;
        let mut admitted = 0;
        for frame in output.chunks_mut(self.device_channels) {
            write_silence(frame);
            let _ = self.tap.try_push(0.0);
            offered += 1;
            admitted += usize::from(self.reference.samples.try_push([0.0, 0.0]).is_ok());
        }
        (offered, admitted)
    }
}

fn write_frame<T>(
    frame: &mut [T],
    samples: &[f32],
    base: usize,
    file_channels: usize,
    device_channels: usize,
) -> ([f32; 2], f32)
where
    T: Sample + FromSample<f32>,
{
    if file_channels == 1 {
        let sample = samples[base];
        for slot in frame.iter_mut() {
            *slot = T::from_sample(sample);
        }
        let pair = if device_channels == 1 {
            [sample, 0.0]
        } else {
            [sample, sample]
        };
        (pair, sample)
    } else {
        let left = samples[base];
        let right = samples[base + 1];
        let mono = 0.5 * (left + right);
        if device_channels == 1 {
            frame[0] = T::from_sample(mono);
            ([mono, 0.0], mono)
        } else {
            frame[0] = T::from_sample(left);
            frame[1] = T::from_sample(right);
            for slot in frame[2..].iter_mut() {
                *slot = T::EQUILIBRIUM;
            }
            ([left, right], mono)
        }
    }
}

fn write_silence<T: Sample>(frame: &mut [T]) {
    for slot in frame.iter_mut() {
        *slot = T::EQUILIBRIUM;
    }
}

fn ensure_supported_format(format: SampleFormat) -> Result<(), PlaybackError> {
    match format {
        SampleFormat::F32 | SampleFormat::I16 | SampleFormat::U16 => Ok(()),
        other => Err(PlaybackError::UnsupportedFormat(other)),
    }
}

fn build_stream(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    format: SampleFormat,
    renderer: Renderer,
    shared: Arc<Shared>,
) -> Result<Stream, PlaybackError> {
    match format {
        SampleFormat::F32 => build_typed::<f32>(device, config, renderer, shared),
        SampleFormat::I16 => build_typed::<i16>(device, config, renderer, shared),
        SampleFormat::U16 => build_typed::<u16>(device, config, renderer, shared),
        other => Err(PlaybackError::UnsupportedFormat(other)),
    }
}

fn build_typed<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mut renderer: Renderer,
    shared: Arc<Shared>,
) -> Result<Stream, PlaybackError>
where
    T: SizedSample + FromSample<f32>,
{
    let error = shared.clone();
    device
        .build_output_stream(
            config,
            move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
                let latency = device_latency(info.timestamp());
                shared.publish_latency(latency);
                renderer.render_at(data, Instant::now(), latency);
            },
            move |_err| {
                error.failed.store(true, Ordering::Release);
            },
            None,
        )
        .map_err(PlaybackError::BuildStream)
}

fn ring_capacity(sample_rate: u32) -> usize {
    MIN_RING_CAPACITY.max(fft_length(sample_rate))
}

fn basename(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn stem(path: &Path) -> String {
    path.file_stem()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn test_playback(
    samples: Vec<f32>,
    file_channels: usize,
    device_channels: usize,
    output_rate: u32,
    visual_capacity: usize,
    reference_capacity: usize,
    output_device: &str,
    file_name: &str,
) -> (PlaybackHandle, Renderer) {
    test_playback_with_voices(
        samples,
        file_channels,
        device_channels,
        output_rate,
        visual_capacity,
        reference_capacity,
        output_device,
        file_name,
        Vec::new(),
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn test_playback_with_voices(
    samples: Vec<f32>,
    file_channels: usize,
    device_channels: usize,
    output_rate: u32,
    visual_capacity: usize,
    reference_capacity: usize,
    output_device: &str,
    file_name: &str,
    voices: Vec<String>,
) -> (PlaybackHandle, Renderer) {
    let shared = Arc::new(Shared::new());
    let (producer, consumer): (VisualProducer, _) = HeapRb::<f32>::new(visual_capacity).split();
    let (reference_producer, reference) = HeapRb::<[f32; 2]>::new(reference_capacity).split();
    let (reference_meta_producer, reference_meta) =
        HeapRb::<BatchMeta>::new(META_RING_CAPACITY).split();
    let frames = samples.len() / file_channels;
    let renderer = Renderer {
        samples,
        file_channels,
        device_channels,
        frames,
        playhead: 0,
        shared: shared.clone(),
        tap: producer,
        reference: Feed::new(reference_producer, reference_meta_producer),
    };
    let handle = PlaybackHandle {
        shared,
        visual: consumer,
        reference,
        reference_meta,
        reference_channels: device_channels.min(2),
        output_rate,
        output_device: output_device.to_string(),
        file_name: file_name.to_string(),
        voices,
    };
    (handle, renderer)
}

#[cfg(test)]
mod tests {
    use super::{
        PlaybackError, PlaybackHandle, PlaybackState, Renderer, State, ensure_supported_format,
        load_source, test_playback,
    };
    use crate::audio::clip::ClipError;
    use crate::tuning::PEAK_CEILING;
    use cpal::SampleFormat;
    use ringbuf::traits::Consumer;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    fn harness(
        samples: Vec<f32>,
        file_channels: usize,
        device_channels: usize,
        visual_capacity: usize,
    ) -> (PlaybackHandle, Renderer) {
        harness_with_reference(
            samples,
            file_channels,
            device_channels,
            visual_capacity,
            4096,
        )
    }

    fn harness_with_reference(
        samples: Vec<f32>,
        file_channels: usize,
        device_channels: usize,
        visual_capacity: usize,
        reference_capacity: usize,
    ) -> (PlaybackHandle, Renderer) {
        test_playback(
            samples,
            file_channels,
            device_channels,
            48_000,
            visual_capacity,
            reference_capacity,
            "test output",
            "test.wav",
        )
    }

    fn drain_reference(handle: &mut PlaybackHandle) -> Vec<[f32; 2]> {
        let mut out = Vec::new();
        while let Some(frame) = handle.reference.try_pop() {
            out.push(frame);
        }
        out
    }

    #[test]
    fn mono_file_on_a_stereo_device_taps_duplicated_reference() {
        let (mut handle, mut renderer) = harness(vec![0.5f32, -0.25], 1, 2, 4096);
        handle.request_play();
        let mut out = [0.0f32; 4];
        renderer.render(&mut out);
        assert_eq!(
            drain_reference(&mut handle),
            vec![[0.5, 0.5], [-0.25, -0.25]]
        );
        assert_eq!(handle.reference_channels(), 2);
    }

    #[test]
    fn stereo_file_taps_left_and_right_as_rendered() {
        let (mut handle, mut renderer) = harness(vec![0.5f32, -0.5, 0.25, 0.75], 2, 2, 4096);
        handle.request_play();
        let mut out = [0.0f32; 4];
        renderer.render(&mut out);
        assert_eq!(
            drain_reference(&mut handle),
            vec![[0.5, -0.5], [0.25, 0.75]]
        );
    }

    #[test]
    fn stereo_file_on_a_mono_device_taps_the_average_with_one_channel() {
        let (mut handle, mut renderer) = harness(vec![0.6f32, 0.2], 2, 1, 4096);
        handle.request_play();
        let mut out = [0.0f32; 1];
        renderer.render(&mut out);
        let reference = drain_reference(&mut handle);
        assert_eq!(reference.len(), 1);
        assert!((reference[0][0] - 0.4).abs() < 1e-6);
        assert_eq!(reference[0][1], 0.0);
        assert_eq!(handle.reference_channels(), 1);
    }

    #[test]
    fn idle_and_eof_silence_tap_zero_reference() {
        let (mut handle, mut renderer) = harness(vec![0.5f32], 1, 1, 4096);
        let mut idle = [0.0f32; 2];
        renderer.render(&mut idle);
        assert_eq!(drain_reference(&mut handle), vec![[0.0, 0.0], [0.0, 0.0]]);

        handle.request_play();
        let mut ended = [0.0f32; 3];
        renderer.render(&mut ended);
        assert_eq!(
            drain_reference(&mut handle),
            vec![[0.5, 0.0], [0.0, 0.0], [0.0, 0.0]],
            "the EOF pad taps the zeros the device renders"
        );
    }

    #[test]
    fn full_reference_ring_marks_discontinuity_without_touching_audio() {
        let samples: Vec<f32> = (0..8).map(|i| (i as f32 + 1.0) / 16.0).collect();
        let (mut handle, mut renderer) = harness_with_reference(samples.clone(), 1, 1, 4096, 2);
        handle.request_play();
        let mut out = [0.0f32; 4];
        renderer.render(&mut out);
        assert_eq!(out.to_vec(), samples[..4].to_vec(), "audio is unaffected");

        let first = handle.reference_meta.try_pop().unwrap();
        assert_eq!(first.admitted, 2, "a full ring admits fewer than offered");
        assert!(!first.discontinuity);

        assert_eq!(drain_reference(&mut handle).len(), 2);
        let mut next = [0.0f32; 2];
        renderer.render(&mut next);
        assert_eq!(next.to_vec(), samples[4..6].to_vec());
        let second = handle.reference_meta.try_pop().unwrap();
        assert!(second.discontinuity, "the loss lands on the next entry");
    }

    #[test]
    fn reference_metadata_carries_device_latency_and_totals() {
        let (mut handle, mut renderer) = harness(vec![0.1f32; 8], 1, 1, 4096);
        handle.request_play();
        let instant = std::time::Instant::now();
        let mut out = [0.0f32; 3];
        renderer.render_at(&mut out, instant, Duration::from_millis(12));
        let first = handle.reference_meta.try_pop().unwrap();
        assert_eq!(first.instant, instant);
        assert_eq!(first.device_latency, Duration::from_millis(12));
        assert_eq!(first.admitted, 3);
        assert_eq!(first.start_total, 0);

        let mut more = [0.0f32; 2];
        renderer.render_at(&mut more, std::time::Instant::now(), Duration::ZERO);
        let second = handle.reference_meta.try_pop().unwrap();
        assert_eq!(second.start_total, 3);
        assert_eq!(second.admitted, 2);
    }

    fn drain(handle: &mut PlaybackHandle) -> Vec<f32> {
        let mut out = Vec::new();
        let mut buf = [0.0f32; 256];
        loop {
            let n = handle.drain_visual(&mut buf);
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        out
    }

    fn output_timestamp(callback_ms: u64, playback_ms: u64) -> cpal::OutputStreamTimestamp {
        cpal::OutputStreamTimestamp {
            callback: cpal::StreamInstant::from_millis(callback_ms),
            playback: cpal::StreamInstant::from_millis(playback_ms),
        }
    }

    #[test]
    fn device_latency_is_playback_minus_callback() {
        assert_eq!(
            super::device_latency(output_timestamp(10, 22)),
            Duration::from_millis(12)
        );
    }

    #[test]
    fn device_latency_saturates_when_playback_precedes_callback() {
        assert_eq!(
            super::device_latency(output_timestamp(22, 10)),
            Duration::ZERO
        );
    }

    #[test]
    fn output_latency_is_none_until_first_publish() {
        let (handle, _renderer) = harness(vec![0.0], 1, 1, 4096);
        assert_eq!(handle.output_latency(), None);
    }

    #[test]
    fn output_latency_returns_the_published_duration() {
        let (handle, _renderer) = harness(vec![0.0], 1, 1, 4096);
        handle.publish_output_latency(Duration::from_millis(12));
        assert_eq!(handle.output_latency(), Some(Duration::from_millis(12)));
    }

    #[test]
    fn ready_output_is_silence() {
        let (mut handle, mut renderer) = harness(vec![0.5, -0.5, 0.25], 1, 1, 4096);
        let mut out = [9.0f32; 3];
        renderer.render(&mut out);
        assert_eq!(out, [0.0, 0.0, 0.0]);
        assert_eq!(handle.state(), PlaybackState::Ready);
        assert_eq!(drain(&mut handle), vec![0.0, 0.0, 0.0]);
    }

    #[test]
    fn play_starts_at_frame_zero() {
        let samples = vec![0.1f32, 0.2, 0.3, 0.4, 0.5, 0.6];
        let (handle, mut renderer) = harness(samples.clone(), 1, 1, 4096);
        handle.request_play();
        let mut out = [9.0f32; 4];
        renderer.render(&mut out);
        assert_eq!(out.to_vec(), samples[..4].to_vec());
        assert_eq!(handle.state(), PlaybackState::Playing);
    }

    #[test]
    fn play_is_inert_while_already_playing() {
        let samples: Vec<f32> = (0..8).map(|i| (i as f32 + 1.0) / 16.0).collect();
        let (handle, mut renderer) = harness(samples.clone(), 1, 1, 4096);
        handle.request_play();
        let mut out = [0.0f32; 3];
        renderer.render(&mut out);
        handle.request_play();
        let mut out2 = [0.0f32; 3];
        renderer.render(&mut out2);
        assert_eq!(out2.to_vec(), samples[3..6].to_vec());
        assert_eq!(handle.state(), PlaybackState::Playing);
    }

    #[test]
    fn request_during_final_callback_completion_does_not_replay() {
        let samples = vec![0.1f32, 0.2, 0.3, 0.4];
        let (handle, mut renderer) = harness(samples.clone(), 1, 1, 4096);
        handle.request_play();
        let mut first = [0.0f32; 2];
        renderer.render(&mut first);
        assert_eq!(handle.state(), PlaybackState::Playing);

        // p pressed while still Playing, during the final callback.
        handle.request_play();
        // The final callback stores Ended immediately after, not consuming the request.
        handle
            .shared
            .state
            .store(State::Ended.as_u8(), Ordering::Release);
        assert_eq!(handle.state(), PlaybackState::Ended);

        let mut next = [9.0f32; 4];
        renderer.render(&mut next);
        assert_eq!(next, [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(handle.state(), PlaybackState::Ended);
    }

    #[test]
    fn playback_survives_arbitrary_callback_boundaries() {
        let samples: Vec<f32> = (0..10).map(|i| (i as f32 + 1.0) / 16.0).collect();
        let (handle, mut renderer) = harness(samples.clone(), 1, 1, 4096);
        handle.request_play();
        let mut produced = Vec::new();
        for len in [1usize, 4, 2, 3] {
            let mut out = vec![9.0f32; len];
            renderer.render(&mut out);
            produced.extend_from_slice(&out);
        }
        assert_eq!(produced, samples);
        assert_eq!(handle.state(), PlaybackState::Ended);
    }

    #[test]
    fn eof_pads_remainder_with_silence_and_ends() {
        let samples = vec![0.1f32, 0.2, 0.3];
        let (handle, mut renderer) = harness(samples, 1, 1, 4096);
        handle.request_play();
        let mut out = [9.0f32; 6];
        renderer.render(&mut out);
        assert_eq!(out.to_vec(), vec![0.1, 0.2, 0.3, 0.0, 0.0, 0.0]);
        assert_eq!(handle.state(), PlaybackState::Ended);

        let mut later = [9.0f32; 4];
        renderer.render(&mut later);
        assert_eq!(later, [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(handle.state(), PlaybackState::Ended);
    }

    #[test]
    fn eof_at_exact_boundary_ends_in_same_callback() {
        let samples = vec![0.1f32, 0.2, 0.3, 0.4];
        let (handle, mut renderer) = harness(samples.clone(), 1, 1, 4096);
        handle.request_play();
        let mut out = [9.0f32; 4];
        renderer.render(&mut out);
        assert_eq!(out.to_vec(), samples);
        assert_eq!(handle.state(), PlaybackState::Ended);
    }

    #[test]
    fn replay_restarts_from_frame_zero() {
        let samples = vec![0.1f32, 0.2, 0.3];
        let (handle, mut renderer) = harness(samples.clone(), 1, 1, 4096);
        handle.request_play();
        let mut out = [0.0f32; 3];
        renderer.render(&mut out);
        assert_eq!(handle.state(), PlaybackState::Ended);

        handle.request_play();
        let mut out2 = [9.0f32; 3];
        renderer.render(&mut out2);
        assert_eq!(out2.to_vec(), samples);
        assert_eq!(handle.state(), PlaybackState::Ended);
    }

    #[test]
    fn mono_file_duplicates_across_device_channels() {
        let (handle, mut renderer) = harness(vec![0.5f32, -0.25], 1, 2, 4096);
        handle.request_play();
        let mut out = [9.0f32; 4];
        renderer.render(&mut out);
        assert_eq!(out.to_vec(), vec![0.5, 0.5, -0.25, -0.25]);

        let (handle, mut renderer) = harness(vec![0.5f32], 1, 4, 4096);
        handle.request_play();
        let mut wide = [9.0f32; 4];
        renderer.render(&mut wide);
        assert_eq!(wide, [0.5, 0.5, 0.5, 0.5]);
    }

    #[test]
    fn stereo_file_maps_left_right_to_first_two_channels() {
        let (handle, mut renderer) = harness(vec![0.5f32, -0.5], 2, 2, 4096);
        handle.request_play();
        let mut out = [9.0f32; 2];
        renderer.render(&mut out);
        assert_eq!(out, [0.5, -0.5]);

        let (handle, mut renderer) = harness(vec![0.5f32, -0.5], 2, 4, 4096);
        handle.request_play();
        let mut wide = [9.0f32; 4];
        renderer.render(&mut wide);
        assert_eq!(wide, [0.5, -0.5, 0.0, 0.0]);
    }

    #[test]
    fn stereo_file_averages_equally_to_a_mono_device() {
        let (handle, mut renderer) = harness(vec![0.6f32, 0.2], 2, 1, 4096);
        handle.request_play();
        let mut out = [9.0f32; 1];
        renderer.render(&mut out);
        assert!((out[0] - 0.4).abs() < 1e-6, "got {}", out[0]);
    }

    #[test]
    fn converts_to_i16_output() {
        let (handle, mut renderer) = harness(vec![0.5f32, 0.0, -0.5, 0.25], 1, 1, 4096);
        handle.request_play();
        let mut out = [7i16; 4];
        renderer.render(&mut out);
        assert_eq!(out, [16384, 0, -16384, 8192]);
    }

    #[test]
    fn converts_to_u16_output() {
        let (handle, mut renderer) = harness(vec![0.5f32, 0.0, -0.5], 1, 1, 4096);
        handle.request_play();
        let mut out = [7u16; 3];
        renderer.render(&mut out);
        assert_eq!(out, [49152, 32768, 16384]);
    }

    #[test]
    fn converts_to_f32_output() {
        let (handle, mut renderer) = harness(vec![0.5f32, -0.5], 1, 1, 4096);
        handle.request_play();
        let mut out = [9.0f32; 2];
        renderer.render(&mut out);
        assert_eq!(out, [0.5, -0.5]);
    }

    #[test]
    fn idle_u16_output_is_equilibrium() {
        let (_handle, mut renderer) = harness(vec![0.5f32], 1, 1, 4096);
        let mut out = [7u16; 2];
        renderer.render(&mut out);
        assert_eq!(out, [32768, 32768]);
    }

    #[test]
    fn rejects_formats_outside_f32_i16_u16() {
        assert!(ensure_supported_format(SampleFormat::F32).is_ok());
        assert!(ensure_supported_format(SampleFormat::I16).is_ok());
        assert!(ensure_supported_format(SampleFormat::U16).is_ok());
        match ensure_supported_format(SampleFormat::F64) {
            Err(PlaybackError::UnsupportedFormat(SampleFormat::F64)) => {}
            other => panic!("expected UnsupportedFormat(F64), got {other:?}"),
        }
        assert!(ensure_supported_format(SampleFormat::I32).is_err());
    }

    #[test]
    fn visual_tap_folds_stereo_to_mono_average() {
        let (mut handle, mut renderer) = harness(vec![0.6f32, 0.2, -0.4, -0.8], 2, 2, 4096);
        handle.request_play();
        let mut out = [9.0f32; 4];
        renderer.render(&mut out);
        let tap = drain(&mut handle);
        assert_eq!(tap.len(), 2);
        assert!((tap[0] - 0.4).abs() < 1e-6, "got {}", tap[0]);
        assert!((tap[1] + 0.6).abs() < 1e-6, "got {}", tap[1]);
    }

    #[test]
    fn visual_tap_is_silent_while_idle_and_after_eof() {
        let (mut handle, mut renderer) = harness(vec![0.5f32, -0.5], 1, 1, 4096);
        let mut idle = [0.0f32; 2];
        renderer.render(&mut idle);
        assert_eq!(drain(&mut handle), vec![0.0, 0.0]);

        handle.request_play();
        let mut playing = [0.0f32; 2];
        renderer.render(&mut playing);
        assert_eq!(drain(&mut handle), vec![0.5, -0.5]);

        let mut ended = [0.0f32; 3];
        renderer.render(&mut ended);
        assert_eq!(drain(&mut handle), vec![0.0, 0.0, 0.0]);
    }

    #[test]
    fn visual_ring_overflow_never_alters_audible_output() {
        let samples: Vec<f32> = (0..64).map(|i| (i as f32 + 1.0) / 128.0).collect();
        let (mut handle, mut renderer) = harness(samples.clone(), 1, 1, 4);
        handle.request_play();
        let mut out = vec![9.0f32; 64];
        renderer.render(&mut out);
        assert_eq!(out, samples);
        assert!(drain(&mut handle).len() <= 4);
    }

    #[test]
    fn runtime_failure_latches_error_and_silences() {
        let samples: Vec<f32> = (0..8).map(|i| (i as f32 + 1.0) / 16.0).collect();
        let (handle, mut renderer) = harness(samples, 1, 1, 4096);
        handle.request_play();
        let mut out = [0.0f32; 3];
        renderer.render(&mut out);
        assert_eq!(handle.state(), PlaybackState::Playing);

        handle.fail();
        assert_eq!(handle.state(), PlaybackState::Error);
        let mut silenced = [9.0f32; 4];
        renderer.render(&mut silenced);
        assert_eq!(silenced, [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(handle.state(), PlaybackState::Error);

        handle.request_play();
        let mut still = [9.0f32; 4];
        renderer.render(&mut still);
        assert_eq!(still, [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(handle.state(), PlaybackState::Error);
    }

    #[test]
    fn output_startup_messages_are_exact() {
        assert_eq!(
            PlaybackError::NoDefaultDevice.message(),
            "No default output device found. Check that headphones or another output device is \
             connected and enabled."
        );
        let config = PlaybackError::DefaultOutputConfig(cpal::Error::new(
            cpal::ErrorKind::DeviceNotAvailable,
        ));
        assert!(
            config
                .message()
                .starts_with("Could not read the default output device's configuration: ")
        );
        assert!(
            config
                .message()
                .ends_with(". The device may be unavailable or not support output.")
        );
        assert_eq!(
            PlaybackError::UnsupportedFormat(SampleFormat::F64).message(),
            "The default output device uses an unsupported sample format (f64). Only f32, i16 and \
             u16 are supported."
        );
        let build =
            PlaybackError::BuildStream(cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable));
        assert!(
            build
                .message()
                .starts_with("Could not open the output stream: ")
        );
        assert!(build.message().ends_with('.'));
        let play = PlaybackError::PlayStream(cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable));
        assert!(
            play.message()
                .starts_with("Could not start the output stream: ")
        );
        assert!(play.message().ends_with('.'));
    }

    #[cfg(unix)]
    #[test]
    fn basename_renders_non_utf8_path_lossily() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::path::Path;
        let path = Path::new(OsStr::from_bytes(b"reson\xffance.wav"));
        let name = super::basename(path);
        assert!(name.contains('\u{fffd}'), "display basename must be lossy");
        assert!(name.ends_with("ance.wav"));
    }

    #[test]
    fn clip_errors_render_with_path_context() {
        let empty = PlaybackError::Clip(ClipError::Empty, PathBuf::from("clip.wav"));
        assert_eq!(
            empty.message(),
            "Input file 'clip.wav' contains no audio frames."
        );
        let unsupported = PlaybackError::Clip(
            ClipError::Unsupported("3 channels".to_string()),
            PathBuf::from("clip.wav"),
        );
        assert_eq!(
            unsupported.message(),
            "Input file 'clip.wav' is unsupported: 3 channels."
        );
    }

    fn temp_dir(test: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("resonance-playback-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_wav(path: &Path, channels: u16, sample_rate: u32, samples: &[f32]) {
        let spec = hound::WavSpec {
            channels,
            sample_rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut writer = hound::WavWriter::create(path, spec).unwrap();
        for &sample in samples {
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();
    }

    fn peak(samples: &[f32]) -> f32 {
        samples
            .iter()
            .fold(0.0f32, |acc, sample| acc.max(sample.abs()))
    }

    #[test]
    fn two_mono_files_mix_to_the_longest_length() {
        let dir = temp_dir("two_mono_mix");
        let a = dir.join("a.wav");
        let b = dir.join("b.wav");
        write_wav(&a, 1, 48_000, &[0.5, 0.25, 0.125]);
        write_wav(&b, 1, 48_000, &[0.25]);
        let source = load_source(&[a, b], 48_000).unwrap();
        assert_eq!(source.channels, 1);
        assert_eq!(source.samples, vec![0.75, 0.25, 0.125]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lone_stereo_file_passes_through_as_stereo() {
        let dir = temp_dir("lone_stereo");
        let path = dir.join("music.wav");
        let samples = vec![0.5, -0.5, 0.25, -0.25];
        write_wav(&path, 2, 48_000, &samples);
        let source = load_source(&[path], 48_000).unwrap();
        assert_eq!(source.channels, 2);
        assert_eq!(source.samples, samples);
        assert!(source.voices.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lone_stereo_above_ceiling_is_not_scaled() {
        let dir = temp_dir("lone_stereo_hot");
        let path = dir.join("hot.wav");
        let samples = vec![0.95, -0.95, 0.9, -0.9];
        write_wav(&path, 2, 48_000, &samples);
        let source = load_source(&[path], 48_000).unwrap();
        assert_eq!(source.channels, 2);
        assert_eq!(source.samples, samples);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stereo_among_multiple_reports_that_file() {
        let dir = temp_dir("stereo_among");
        let stereo = dir.join("music.wav");
        let mono = dir.join("voice.wav");
        write_wav(&stereo, 2, 48_000, &[0.1, 0.2, 0.3, 0.4]);
        write_wav(&mono, 1, 48_000, &[0.1, 0.2]);
        let err = load_source(&[stereo.clone(), mono], 48_000).unwrap_err();
        assert_eq!(
            err.message(),
            format!(
                "Input file '{}' is stereo; multi-voice playback requires mono voices.",
                stereo.display()
            )
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn first_decode_failure_in_cli_order_is_reported() {
        let dir = temp_dir("first_decode_fail");
        let first = dir.join("first.wav");
        let second = dir.join("second.wav");
        std::fs::write(&first, b"not a wav").unwrap();
        std::fs::write(&second, b"also not a wav").unwrap();
        let err = load_source(&[first.clone(), second], 48_000).unwrap_err();
        assert!(err.message().starts_with(&format!(
            "Could not decode input file '{}': ",
            first.display()
        )));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stereo_before_undecodable_reports_the_stereo_error() {
        let dir = temp_dir("stereo_before_bad");
        let stereo = dir.join("music.wav");
        let bad = dir.join("bad.wav");
        write_wav(&stereo, 2, 48_000, &[0.1, 0.2, 0.3, 0.4]);
        std::fs::write(&bad, b"not a wav").unwrap();
        let err = load_source(&[stereo.clone(), bad], 48_000).unwrap_err();
        assert_eq!(
            err.message(),
            format!(
                "Input file '{}' is stereo; multi-voice playback requires mono voices.",
                stereo.display()
            )
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lone_mono_file_is_a_one_voice_mix() {
        let dir = temp_dir("lone_mono");
        let path = dir.join("alice.wav");
        write_wav(&path, 1, 48_000, &[0.5, 0.25, 0.125]);
        let source = load_source(&[path], 48_000).unwrap();
        assert_eq!(source.channels, 1);
        assert_eq!(source.samples, vec![0.5, 0.25, 0.125]);
        assert_eq!(source.voices, vec!["alice".to_string()]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lone_mono_above_ceiling_is_scaled() {
        let dir = temp_dir("lone_mono_hot");
        let path = dir.join("hot.wav");
        write_wav(&path, 1, 48_000, &[0.95, -0.5]);
        let source = load_source(&[path], 48_000).unwrap();
        assert_eq!(source.channels, 1);
        assert!(peak(&source.samples) <= PEAK_CEILING);
        assert!((peak(&source.samples) - PEAK_CEILING).abs() < 1e-6);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn two_files_yield_both_stems_and_first_basename() {
        let dir = temp_dir("two_stems");
        let a = dir.join("alice.wav");
        let b = dir.join("bob.wav");
        write_wav(&a, 1, 48_000, &[0.1]);
        write_wav(&b, 1, 48_000, &[0.2]);
        let source = load_source(&[a, b], 48_000).unwrap();
        assert_eq!(source.voices, vec!["alice".to_string(), "bob".to_string()]);
        assert_eq!(source.file_name, "alice.wav");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn loaded_voices_render_summed_and_replay_from_zero() {
        let dir = temp_dir("loaded_render");
        let a = dir.join("alice.wav");
        let b = dir.join("bob.wav");
        write_wav(&a, 1, 48_000, &[0.5, 0.25, 0.125]);
        write_wav(&b, 1, 48_000, &[0.25, 0.125]);
        let source = load_source(&[a, b], 48_000).unwrap();
        assert_eq!(source.channels, 1);

        let (handle, mut renderer) = harness(source.samples, source.channels, 2, 4096);
        handle.request_play();

        let mut summed = [9.0f32; 4];
        renderer.render(&mut summed);
        assert_eq!(summed.to_vec(), vec![0.75, 0.75, 0.375, 0.375]);
        assert_eq!(handle.state(), PlaybackState::Playing);

        let mut tail = [9.0f32; 4];
        renderer.render(&mut tail);
        assert_eq!(tail.to_vec(), vec![0.125, 0.125, 0.0, 0.0]);
        assert_eq!(handle.state(), PlaybackState::Ended);

        handle.request_play();
        let mut again = [9.0f32; 4];
        renderer.render(&mut again);
        assert_eq!(again.to_vec(), vec![0.75, 0.75, 0.375, 0.375]);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stereo_voice_error_renders_with_path_context() {
        let err = PlaybackError::StereoVoice(PathBuf::from("music.wav"));
        assert_eq!(
            err.message(),
            "Input file 'music.wav' is stereo; multi-voice playback requires mono voices."
        );
    }
}
