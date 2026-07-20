use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, Stream};
use ringbuf::HeapRb;
use ringbuf::traits::{Consumer, Observer, Producer, Split};

use super::batch::{BatchMeta, Feed, META_RING_CAPACITY, MetaConsumer};
use super::brir::{Brirs, Seat};
use super::clip::{ClipError, PreparedClip};
use super::spatial::{self, ModeBuffers};
use crate::tuning::{
    CROSSFADE_S, MIN_RING_CAPACITY, PLAYOUT_RING_MS, PREBUFFER_MS, fft_length, samples_at_rate,
};

type VisualProducer = ringbuf::HeapProd<f32>;
type VisualConsumer = ringbuf::HeapCons<f32>;
pub(crate) type ReferenceConsumer = ringbuf::HeapCons<[f32; 2]>;
pub(crate) type PlayoutProducer = ringbuf::HeapProd<[f32; 5]>;
type PlayoutConsumer = ringbuf::HeapCons<[f32; 5]>;

#[derive(Debug)]
pub(crate) enum PlaybackError {
    Clip(ClipError, PathBuf),
    StereoVoice(PathBuf),
    NoDefaultDevice,
    DefaultOutputConfig(cpal::Error),
    UnsupportedFormat(SampleFormat),
    Brir(ClipError),
    BuildStream(cpal::Error),
    PlayStream(cpal::Error),
    WriteOutput(hound::Error, PathBuf),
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
            PlaybackError::Brir(err) => {
                let detail = match err {
                    ClipError::Read(inner) => inner.to_string(),
                    ClipError::Decode(reason)
                    | ClipError::Unsupported(reason)
                    | ClipError::Prepare(reason) => reason.clone(),
                    ClipError::Empty => "the impulse response is empty".to_string(),
                };
                format!(
                    "Could not prepare the spatial audio filters for this output device: {detail}. \
                     Try an output device configured for 44.1 kHz or 48 kHz."
                )
            }
            PlaybackError::BuildStream(err) => {
                format!("Could not open the output stream: {err}.")
            }
            PlaybackError::PlayStream(err) => {
                format!("Could not start the output stream: {err}.")
            }
            PlaybackError::WriteOutput(err, path) => {
                let name = path.to_string_lossy();
                format!("Could not write output file '{name}': {err}.")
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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RenderMode {
    Spatial,
    Centred,
    Dry,
}

impl RenderMode {
    fn from_u8(value: u8) -> RenderMode {
        match value {
            1 => RenderMode::Centred,
            2 => RenderMode::Dry,
            _ => RenderMode::Spatial,
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            RenderMode::Spatial => 0,
            RenderMode::Centred => 1,
            RenderMode::Dry => 2,
        }
    }
}

const LATENCY_UNSET: u64 = u64::MAX;

struct Shared {
    state: AtomicU8,
    mode: AtomicU8,
    failed: AtomicBool,
    latency_ns: AtomicU64,
}

impl Shared {
    fn new() -> Shared {
        Shared {
            state: AtomicU8::new(State::Ready.as_u8()),
            mode: AtomicU8::new(RenderMode::Spatial.as_u8()),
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

/// Shared playout reset generation; the network thread bumps it, the output callback re-arms on a change.
pub(crate) struct ResetControl {
    generation: Arc<AtomicU64>,
}

impl ResetControl {
    fn new() -> ResetControl {
        ResetControl {
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    pub(crate) fn bump(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }
}

/// A live output stream plus the seams the network thread drives it through.
pub(crate) struct LivePlayback {
    pub(crate) playback: Playback,
    pub(crate) playout: PlayoutProducer,
    pub(crate) reset: ResetControl,
    pub(crate) underruns: Arc<AtomicU64>,
}

/// The hardware-free live render core: the callback plus the seams that feed and observe it.
pub(crate) struct LiveCore {
    pub(crate) handle: PlaybackHandle,
    pub(crate) renderer: Renderer,
    pub(crate) playout: PlayoutProducer,
    pub(crate) reset: ResetControl,
    pub(crate) underruns: Arc<AtomicU64>,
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
        let (renderer, handle) =
            prepare_playback(source, device_rate, device_channels, output_device)?;

        let stream = build_stream(&device, config, format, renderer, handle.shared.clone())?;
        stream.play().map_err(PlaybackError::PlayStream)?;

        Ok(Playback { stream, handle })
    }

    pub(crate) fn start_live() -> Result<LivePlayback, PlaybackError> {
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

        let LiveCore {
            handle,
            renderer,
            playout,
            reset,
            underruns,
        } = prepare_live(
            device_rate,
            device_channels,
            output_device,
            samples_at_rate(PLAYOUT_RING_MS, device_rate),
            ring_capacity(device_rate),
            ring_capacity(device_rate),
        );

        let stream = build_stream(&device, config, format, renderer, handle.shared.clone())?;
        stream.play().map_err(PlaybackError::PlayStream)?;

        Ok(LivePlayback {
            playback: Playback { stream, handle },
            playout,
            reset,
            underruns,
        })
    }
}

pub(crate) fn render_to_file(paths: &[PathBuf], output: &Path) -> Result<(), PlaybackError> {
    const RENDER_RATE: u32 = 48_000;
    let source = load_source(paths, RENDER_RATE)?;
    let (mut renderer, handle) = prepare_playback(source, RENDER_RATE, 2, String::new())?;
    handle.request_play();
    let mut samples = vec![0.0f32; renderer.frames() * 2];
    renderer.render_at(&mut samples, Instant::now(), Duration::ZERO);

    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: RENDER_RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let write = |path: &Path| -> Result<(), hound::Error> {
        let mut writer = hound::WavWriter::create(path, spec)?;
        for &sample in &samples {
            writer.write_sample(sample)?;
        }
        writer.finalize()
    };
    write(output).map_err(|err| PlaybackError::WriteOutput(err, output.to_path_buf()))
}

fn prepare_playback(
    source: Source,
    device_rate: u32,
    device_channels: usize,
    output_device: String,
) -> Result<(Renderer, PlaybackHandle), PlaybackError> {
    let shared = Arc::new(Shared::new());
    let (producer, consumer) = HeapRb::<f32>::new(ring_capacity(device_rate)).split();
    let (reference_producer, reference) =
        HeapRb::<[f32; 2]>::new(ring_capacity(device_rate)).split();
    let (reference_meta_producer, reference_meta) =
        HeapRb::<BatchMeta>::new(META_RING_CAPACITY).split();
    let feed = Feed::new(reference_producer, reference_meta_producer);
    let (renderer, file_name, voices, seat_labels) = match source {
        Source::Stereo { samples, file_name } => (
            Renderer::legacy(samples, 2, device_channels, shared.clone(), producer, feed),
            file_name,
            Vec::new(),
            Vec::new(),
        ),
        Source::Voices {
            buffers,
            voices,
            file_name,
        } => {
            let brirs = Brirs::prepare(device_rate).map_err(PlaybackError::Brir)?;
            let assigned = brirs.assign(buffers.len());
            let seat_irs: Vec<&[f32]> = assigned.iter().map(|s| s.ir()).collect();
            let seat_labels: Vec<&'static str> = assigned.iter().map(Seat::label).collect();
            let modes = spatial::render(&buffers, &seat_irs, brirs.centre().ir());
            (
                Renderer::modes(
                    modes,
                    device_channels,
                    device_rate,
                    shared.clone(),
                    producer,
                    feed,
                ),
                file_name,
                voices,
                seat_labels,
            )
        }
    };
    let handle = PlaybackHandle {
        shared,
        visual: consumer,
        reference,
        reference_meta,
        reference_channels: device_channels.min(2),
        output_rate: device_rate,
        output_device,
        file_name,
        voices,
        seat_labels,
    };
    Ok((renderer, handle))
}

fn prepare_live(
    output_rate: u32,
    device_channels: usize,
    output_device: String,
    playout_capacity: usize,
    visual_capacity: usize,
    reference_capacity: usize,
) -> LiveCore {
    let shared = Arc::new(Shared::new());
    let (tap, visual) = HeapRb::<f32>::new(visual_capacity).split();
    let (reference_producer, reference) = HeapRb::<[f32; 2]>::new(reference_capacity).split();
    let (reference_meta_producer, reference_meta) =
        HeapRb::<BatchMeta>::new(META_RING_CAPACITY).split();
    let (playout_producer, playout) = HeapRb::<[f32; 5]>::new(playout_capacity).split();
    let reset = ResetControl::new();
    let underruns = Arc::new(AtomicU64::new(0));
    let renderer = Renderer {
        kind: Kind::Live(LiveSource {
            playout,
            prebuffer: samples_at_rate(PREBUFFER_MS, output_rate),
            buffering: true,
            reset: reset.generation.clone(),
            last_reset: 0,
            underruns: underruns.clone(),
            current: RenderMode::Spatial,
            fade: None,
            fade_frames: crossfade_frames(output_rate),
        }),
        device_channels,
        shared: shared.clone(),
        tap,
        reference: Feed::new(reference_producer, reference_meta_producer),
    };
    let handle = PlaybackHandle {
        shared,
        visual,
        reference,
        reference_meta,
        reference_channels: device_channels.min(2),
        output_rate,
        output_device,
        file_name: String::new(),
        voices: Vec::new(),
        seat_labels: Vec::new(),
    };
    LiveCore {
        handle,
        renderer,
        playout: playout_producer,
        reset,
        underruns,
    }
}

pub(crate) fn live_core(
    output_rate: u32,
    device_channels: usize,
    playout_capacity: usize,
    visual_capacity: usize,
    reference_capacity: usize,
) -> LiveCore {
    prepare_live(
        output_rate,
        device_channels,
        String::new(),
        playout_capacity,
        visual_capacity,
        reference_capacity,
    )
}

#[derive(Debug)]
enum Source {
    Stereo {
        samples: Vec<f32>,
        file_name: String,
    },
    Voices {
        buffers: Vec<Vec<f32>>,
        voices: Vec<String>,
        file_name: String,
    },
}

fn load_source(paths: &[PathBuf], target_rate: u32) -> Result<Source, PlaybackError> {
    assert!(!paths.is_empty(), "the CLI guarantees at least one path");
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
        return Ok(Source::Stereo { samples, file_name });
    }
    let voices = paths.iter().map(|path| stem(path)).collect();
    let buffers: Vec<Vec<f32>> = clips.into_iter().map(PreparedClip::into_samples).collect();
    Ok(Source::Voices {
        buffers,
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
    seat_labels: Vec<&'static str>,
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

    pub(crate) fn request_mode(&self, mode: RenderMode) {
        self.shared.mode.store(mode.as_u8(), Ordering::Release);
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

    pub(crate) fn seat_labels(&self) -> &[&'static str] {
        &self.seat_labels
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
    pub(crate) fn requested_mode(&self) -> RenderMode {
        RenderMode::from_u8(self.shared.mode.load(Ordering::Acquire))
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

enum Buffers {
    Legacy {
        samples: Vec<f32>,
        file_channels: usize,
    },
    Modes {
        dry: Vec<f32>,
        spatial: Vec<f32>,
        centred: Vec<f32>,
        current: RenderMode,
        fade: Option<Fade>,
        fade_frames: usize,
    },
}

struct Fade {
    from: RenderMode,
    pos: usize,
}

impl Buffers {
    fn latch_mode(&mut self, mode: RenderMode) {
        if let Buffers::Modes { current, fade, .. } = self {
            *current = mode;
            *fade = None;
        }
    }

    fn render_frame<T>(
        &mut self,
        frame: &mut [T],
        playhead: usize,
        requested: RenderMode,
        device_channels: usize,
    ) -> ([f32; 2], f32)
    where
        T: Sample + FromSample<f32>,
    {
        match self {
            Buffers::Legacy {
                samples,
                file_channels,
            } => {
                let base = playhead * *file_channels;
                write_frame(frame, samples, base, *file_channels, device_channels)
            }
            Buffers::Modes {
                dry,
                spatial,
                centred,
                current,
                fade,
                fade_frames,
            } => {
                if fade.is_none() && requested != *current {
                    *fade = Some(Fade {
                        from: *current,
                        pos: 0,
                    });
                    *current = requested;
                }
                let base = playhead * 2;
                let n = *fade_frames;
                let dry = dry.as_slice();
                let spatial = spatial.as_slice();
                let centred = centred.as_slice();
                let (left, right) = match fade {
                    Some(active) => {
                        let w = (active.pos + 1) as f32 / n as f32;
                        let old = mode_slice(active.from, dry, spatial, centred);
                        let new = mode_slice(*current, dry, spatial, centred);
                        (
                            old[base] * (1.0 - w) + new[base] * w,
                            old[base + 1] * (1.0 - w) + new[base + 1] * w,
                        )
                    }
                    None => {
                        let cur = mode_slice(*current, dry, spatial, centred);
                        (cur[base], cur[base + 1])
                    }
                };
                if let Some(active) = fade {
                    active.pos += 1;
                    if active.pos >= n {
                        *fade = None;
                    }
                }
                write_stereo_frame(frame, left, right, device_channels)
            }
        }
    }
}

pub(crate) struct Renderer {
    kind: Kind,
    device_channels: usize,
    shared: Arc<Shared>,
    tap: VisualProducer,
    reference: Feed<[f32; 2]>,
}

enum Kind {
    File {
        buffers: Buffers,
        frames: usize,
        playhead: usize,
    },
    Live(LiveSource),
}

struct LiveSource {
    playout: PlayoutConsumer,
    prebuffer: usize,
    buffering: bool,
    reset: Arc<AtomicU64>,
    last_reset: u64,
    underruns: Arc<AtomicU64>,
    current: RenderMode,
    fade: Option<Fade>,
    fade_frames: usize,
}

impl LiveSource {
    fn latch(&mut self, mode: RenderMode) {
        self.current = mode;
        self.fade = None;
    }

    fn blend(&mut self, quintet: [f32; 5], requested: RenderMode) -> (f32, f32) {
        if self.fade.is_none() && requested != self.current {
            self.fade = Some(Fade {
                from: self.current,
                pos: 0,
            });
            self.current = requested;
        }
        let n = self.fade_frames;
        let (left, right) = match &self.fade {
            Some(active) => {
                let w = (active.pos + 1) as f32 / n as f32;
                let old = lane_pair(quintet, active.from);
                let new = lane_pair(quintet, self.current);
                (old.0 * (1.0 - w) + new.0 * w, old.1 * (1.0 - w) + new.1 * w)
            }
            None => lane_pair(quintet, self.current),
        };
        if let Some(active) = &mut self.fade {
            active.pos += 1;
            if active.pos >= n {
                self.fade = None;
            }
        }
        (left, right)
    }
}

fn lane_pair(quintet: [f32; 5], mode: RenderMode) -> (f32, f32) {
    match mode {
        RenderMode::Dry => (quintet[0], quintet[0]),
        RenderMode::Centred => (quintet[1], quintet[2]),
        RenderMode::Spatial => (quintet[3], quintet[4]),
    }
}

impl Renderer {
    fn legacy(
        samples: Vec<f32>,
        file_channels: usize,
        device_channels: usize,
        shared: Arc<Shared>,
        tap: VisualProducer,
        reference: Feed<[f32; 2]>,
    ) -> Renderer {
        let frames = samples.len() / file_channels;
        Renderer {
            kind: Kind::File {
                buffers: Buffers::Legacy {
                    samples,
                    file_channels,
                },
                frames,
                playhead: 0,
            },
            device_channels,
            shared,
            tap,
            reference,
        }
    }

    fn modes(
        modes: ModeBuffers,
        device_channels: usize,
        rate: u32,
        shared: Arc<Shared>,
        tap: VisualProducer,
        reference: Feed<[f32; 2]>,
    ) -> Renderer {
        assert_eq!(modes.spatial.len(), modes.dry.len());
        assert_eq!(modes.centred.len(), modes.dry.len());
        let frames = modes.dry.len() / 2;
        Renderer {
            kind: Kind::File {
                buffers: Buffers::Modes {
                    dry: modes.dry,
                    spatial: modes.spatial,
                    centred: modes.centred,
                    current: RenderMode::Spatial,
                    fade: None,
                    fade_frames: crossfade_frames(rate),
                },
                frames,
                playhead: 0,
            },
            device_channels,
            shared,
            tap,
            reference,
        }
    }

    fn frames(&self) -> usize {
        match &self.kind {
            Kind::File { frames, .. } => *frames,
            Kind::Live(_) => 0,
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
        } else if matches!(self.kind, Kind::Live(_)) {
            self.render_live(output)
        } else {
            self.render_file(output)
        };
        self.reference.commit(offered, admitted, instant, latency);
    }

    fn render_file<T>(&mut self, output: &mut [T]) -> (usize, usize)
    where
        T: SizedSample + FromSample<f32>,
    {
        let mut state = State::from_u8(self.shared.state.load(Ordering::Acquire));
        if state == State::StartRequested {
            if let Kind::File {
                buffers, playhead, ..
            } = &mut self.kind
            {
                *playhead = 0;
                let mode = RenderMode::from_u8(self.shared.mode.load(Ordering::Acquire));
                buffers.latch_mode(mode);
            }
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
    }

    fn render_playing<T>(&mut self, output: &mut [T]) -> (usize, usize)
    where
        T: SizedSample + FromSample<f32>,
    {
        let device_channels = self.device_channels;
        let Kind::File {
            buffers,
            frames,
            playhead,
        } = &mut self.kind
        else {
            unreachable!("render_playing is only reached for file sources")
        };
        let frames = *frames;
        let mut offered = 0;
        let mut admitted = 0;
        for frame in output.chunks_mut(device_channels) {
            let (pair, mono) = if *playhead < frames {
                let requested = RenderMode::from_u8(self.shared.mode.load(Ordering::Acquire));
                let rendered = buffers.render_frame(frame, *playhead, requested, device_channels);
                *playhead += 1;
                rendered
            } else {
                write_silence(frame);
                ([0.0, 0.0], 0.0)
            };
            let _ = self.tap.try_push(mono);
            offered += 1;
            admitted += usize::from(self.reference.samples.try_push(pair).is_ok());
        }
        if *playhead >= frames {
            self.shared
                .state
                .store(State::Ended.as_u8(), Ordering::Release);
        }
        (offered, admitted)
    }

    fn render_live<T>(&mut self, output: &mut [T]) -> (usize, usize)
    where
        T: SizedSample + FromSample<f32>,
    {
        let device_channels = self.device_channels;
        let Kind::Live(live) = &mut self.kind else {
            unreachable!("render_live is only reached for live sources")
        };
        let generation = live.reset.load(Ordering::Relaxed);
        if generation != live.last_reset {
            live.last_reset = generation;
            live.playout.clear();
            live.buffering = true;
        }
        let mut offered = 0;
        let mut admitted = 0;
        for frame in output.chunks_mut(device_channels) {
            let requested = RenderMode::from_u8(self.shared.mode.load(Ordering::Acquire));
            if live.buffering && live.playout.occupied_len() >= live.prebuffer {
                live.buffering = false;
                live.latch(requested);
            }
            let (pair, mono) = if live.buffering {
                write_silence(frame);
                ([0.0, 0.0], 0.0)
            } else {
                match live.playout.try_pop() {
                    Some(quintet) => {
                        let (left, right) = live.blend(quintet, requested);
                        write_stereo_frame(frame, left, right, device_channels)
                    }
                    None => {
                        live.underruns.fetch_add(1, Ordering::Relaxed);
                        live.buffering = true;
                        write_silence(frame);
                        ([0.0, 0.0], 0.0)
                    }
                }
            };
            let _ = self.tap.try_push(mono);
            offered += 1;
            admitted += usize::from(self.reference.samples.try_push(pair).is_ok());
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
        write_stereo_frame(frame, left, right, device_channels)
    }
}

fn write_stereo_frame<T>(
    frame: &mut [T],
    left: f32,
    right: f32,
    device_channels: usize,
) -> ([f32; 2], f32)
where
    T: Sample + FromSample<f32>,
{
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

fn mode_slice<'a>(
    mode: RenderMode,
    dry: &'a [f32],
    spatial: &'a [f32],
    centred: &'a [f32],
) -> &'a [f32] {
    match mode {
        RenderMode::Spatial => spatial,
        RenderMode::Centred => centred,
        RenderMode::Dry => dry,
    }
}

pub(crate) fn crossfade_frames(rate: u32) -> usize {
    ((rate as f32 * CROSSFADE_S).round() as usize).max(1)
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
    seat_labels: Vec<&'static str>,
) -> (PlaybackHandle, Renderer) {
    let shared = Arc::new(Shared::new());
    let (producer, consumer): (VisualProducer, _) = HeapRb::<f32>::new(visual_capacity).split();
    let (reference_producer, reference) = HeapRb::<[f32; 2]>::new(reference_capacity).split();
    let (reference_meta_producer, reference_meta) =
        HeapRb::<BatchMeta>::new(META_RING_CAPACITY).split();
    let frames = samples.len() / file_channels;
    let renderer = Renderer {
        kind: Kind::File {
            buffers: Buffers::Legacy {
                samples,
                file_channels,
            },
            frames,
            playhead: 0,
        },
        device_channels,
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
        seat_labels,
    };
    (handle, renderer)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn test_playback_with_modes(
    dry: Vec<f32>,
    spatial: Vec<f32>,
    centred: Vec<f32>,
    device_channels: usize,
    output_rate: u32,
    visual_capacity: usize,
    reference_capacity: usize,
    output_device: &str,
    file_name: &str,
    voices: Vec<String>,
    seat_labels: Vec<&'static str>,
) -> (PlaybackHandle, Renderer) {
    let shared = Arc::new(Shared::new());
    let (producer, consumer): (VisualProducer, _) = HeapRb::<f32>::new(visual_capacity).split();
    let (reference_producer, reference) = HeapRb::<[f32; 2]>::new(reference_capacity).split();
    let (reference_meta_producer, reference_meta) =
        HeapRb::<BatchMeta>::new(META_RING_CAPACITY).split();
    let frames = dry.len() / 2;
    let renderer = Renderer {
        kind: Kind::File {
            buffers: Buffers::Modes {
                dry,
                spatial,
                centred,
                current: RenderMode::Spatial,
                fade: None,
                fade_frames: crossfade_frames(output_rate),
            },
            frames,
            playhead: 0,
        },
        device_channels,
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
        seat_labels,
    };
    (handle, renderer)
}

#[cfg(test)]
mod tests {
    use super::{
        LiveCore, PlaybackError, PlaybackHandle, PlaybackState, RenderMode, Renderer, Source,
        State, crossfade_frames, ensure_supported_format, live_core, load_source, prepare_playback,
        test_playback, test_playback_with_modes,
    };
    use crate::audio::brir::Brirs;
    use crate::audio::clip::ClipError;
    use crate::audio::spatial;
    use crate::tuning::{PEAK_CEILING, PLAYOUT_RING_MS, PREBUFFER_MS, samples_at_rate};
    use cpal::SampleFormat;
    use ringbuf::traits::{Consumer, Producer};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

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

    fn voice_buffers(source: Source) -> Vec<Vec<f32>> {
        match source {
            Source::Voices { buffers, .. } => buffers,
            other => panic!("expected a voice-mix source, got {other:?}"),
        }
    }

    fn prepared(paths: &[PathBuf], device_channels: usize) -> (PlaybackHandle, Renderer) {
        let source = load_source(paths, 48_000).unwrap();
        let (renderer, handle) =
            prepare_playback(source, 48_000, device_channels, "test output".to_string()).unwrap();
        (handle, renderer)
    }

    #[test]
    fn two_mono_files_load_as_per_voice_buffers() {
        let dir = temp_dir("two_mono_mix");
        let a = dir.join("a.wav");
        let b = dir.join("b.wav");
        write_wav(&a, 1, 48_000, &[0.5, 0.25, 0.125]);
        write_wav(&b, 1, 48_000, &[0.25]);
        let buffers = voice_buffers(load_source(&[a, b], 48_000).unwrap());
        assert_eq!(buffers, vec![vec![0.5, 0.25, 0.125], vec![0.25]]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lone_stereo_file_passes_through_as_stereo() {
        let dir = temp_dir("lone_stereo");
        let path = dir.join("music.wav");
        let samples = vec![0.5, -0.5, 0.25, -0.25];
        write_wav(&path, 2, 48_000, &samples);
        match load_source(&[path], 48_000).unwrap() {
            Source::Stereo {
                samples: rendered, ..
            } => assert_eq!(rendered, samples),
            other => panic!("expected stereo passthrough, got {other:?}"),
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lone_stereo_above_ceiling_is_not_scaled() {
        let dir = temp_dir("lone_stereo_hot");
        let path = dir.join("hot.wav");
        let samples = vec![0.95, -0.95, 0.9, -0.9];
        write_wav(&path, 2, 48_000, &samples);
        match load_source(&[path], 48_000).unwrap() {
            Source::Stereo {
                samples: rendered, ..
            } => assert_eq!(rendered, samples),
            other => panic!("expected stereo passthrough, got {other:?}"),
        }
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
    fn lone_mono_file_loads_as_one_voice() {
        let dir = temp_dir("lone_mono");
        let path = dir.join("alice.wav");
        write_wav(&path, 1, 48_000, &[0.5, 0.25, 0.125]);
        match load_source(&[path], 48_000).unwrap() {
            Source::Voices {
                buffers, voices, ..
            } => {
                assert_eq!(buffers, vec![vec![0.5, 0.25, 0.125]]);
                assert_eq!(voices, vec!["alice".to_string()]);
            }
            other => panic!("expected a one-voice mix, got {other:?}"),
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lone_mono_above_ceiling_is_scaled() {
        let dir = temp_dir("lone_mono_hot");
        let path = dir.join("hot.wav");
        write_wav(&path, 1, 48_000, &[0.95, -0.5]);
        let (handle, mut renderer) = prepared(&[path], 2);
        handle.request_mode(RenderMode::Dry);
        handle.request_play();
        let mut out = vec![9.0f32; (2 + 16_384 - 1) * 2];
        renderer.render(&mut out);
        assert!(peak(&out) <= PEAK_CEILING);
        assert!(
            (peak(&out) - PEAK_CEILING).abs() < 1e-6,
            "the shared calibration factor lands the dry peak on the ceiling"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn two_files_yield_both_stems_and_first_basename() {
        let dir = temp_dir("two_stems");
        let a = dir.join("alice.wav");
        let b = dir.join("bob.wav");
        write_wav(&a, 1, 48_000, &[0.1]);
        write_wav(&b, 1, 48_000, &[0.2]);
        match load_source(&[a, b], 48_000).unwrap() {
            Source::Voices {
                voices, file_name, ..
            } => {
                assert_eq!(voices, vec!["alice".to_string(), "bob".to_string()]);
                assert_eq!(file_name, "alice.wav");
            }
            other => panic!("expected voices, got {other:?}"),
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn modes_harness(
        dry: Vec<f32>,
        spatial: Vec<f32>,
        centred: Vec<f32>,
        device_channels: usize,
        rate: u32,
    ) -> (PlaybackHandle, Renderer) {
        test_playback_with_modes(
            dry,
            spatial,
            centred,
            device_channels,
            rate,
            4096,
            4096,
            "test output",
            "test.wav",
            vec!["alice".to_string(), "bob".to_string()],
            vec!["R30\u{b0}", "L30\u{b0}"],
        )
    }

    #[test]
    fn fresh_modes_renderer_plays_spatial_by_default() {
        let (handle, mut renderer) =
            modes_harness(vec![0.8; 6], vec![0.2; 6], vec![0.5; 6], 2, 48_000);
        handle.request_play();
        let mut out = [9.0f32; 6];
        renderer.render(&mut out);
        assert_eq!(
            out.to_vec(),
            vec![0.2; 6],
            "the default is spatial renderer-side, without any request"
        );
    }

    #[test]
    fn each_mode_renders_its_own_buffer() {
        for (mode, value) in [
            (RenderMode::Spatial, 0.2f32),
            (RenderMode::Centred, 0.5),
            (RenderMode::Dry, 0.8),
        ] {
            let (handle, mut renderer) =
                modes_harness(vec![0.8; 6], vec![0.2; 6], vec![0.5; 6], 2, 48_000);
            handle.request_mode(mode);
            handle.request_play();
            let mut out = [9.0f32; 6];
            renderer.render(&mut out);
            assert_eq!(out.to_vec(), vec![value; 6], "mode {mode:?}");
        }
    }

    #[test]
    fn mid_play_switch_crossfades_with_the_pinned_lerp() {
        let rate = 1000;
        let n = crossfade_frames(rate);
        let frames = 40;
        let (handle, mut renderer) = modes_harness(
            vec![0.8; frames * 2],
            vec![0.2; frames * 2],
            vec![0.5; frames * 2],
            2,
            rate,
        );
        handle.request_play();

        let mut lead = [9.0f32; 2];
        renderer.render(&mut lead);
        assert_eq!(lead, [0.2, 0.2], "the frame before the fade is 100% old");

        handle.request_mode(RenderMode::Dry);
        for i in 0..n {
            let mut f = [9.0f32; 2];
            renderer.render(&mut f);
            let w = (i + 1) as f32 / n as f32;
            let expected = 0.2 * (1.0 - w) + 0.8 * w;
            assert!(
                (f[0] - expected).abs() < 1e-6,
                "fade frame {i}: {} vs {expected}",
                f[0]
            );
            assert_eq!(f[0], f[1]);
        }

        let mut after = [9.0f32; 2];
        renderer.render(&mut after);
        assert_eq!(
            after,
            [0.8, 0.8],
            "the final fade frame is 100% new; no extra discontinuity sample"
        );
    }

    #[test]
    fn switch_near_end_fades_until_the_buffer_ends() {
        let rate = 1000;
        let n = crossfade_frames(rate);
        let frames = 6;
        let (handle, mut renderer) = modes_harness(
            vec![0.8; frames * 2],
            vec![0.2; frames * 2],
            vec![0.5; frames * 2],
            2,
            rate,
        );
        handle.request_play();
        let mut lead = [9.0f32; 2];
        renderer.render(&mut lead);
        assert_eq!(lead, [0.2, 0.2]);

        let remaining = frames - 1;
        assert!(
            remaining < n,
            "the switch must land fewer than N frames before the end"
        );
        handle.request_mode(RenderMode::Dry);

        let mut out = vec![9.0f32; remaining * 2 + 4];
        renderer.render(&mut out);
        for i in 0..remaining {
            let w = (i + 1) as f32 / n as f32;
            let expected = 0.2 * (1.0 - w) + 0.8 * w;
            assert!(
                (out[2 * i] - expected).abs() < 1e-6,
                "truncated fade frame {i}: {} vs {expected}",
                out[2 * i]
            );
        }
        assert_eq!(
            &out[remaining * 2..],
            &[0.0, 0.0, 0.0, 0.0],
            "EOF pads silence"
        );
        assert_eq!(
            handle.state(),
            PlaybackState::Ended,
            "Ended fires at the unchanged buffer end"
        );
    }

    #[test]
    fn request_during_fade_is_deferred_and_coalesced() {
        let rate = 1000;
        let n = crossfade_frames(rate);
        let frames = 60;
        let (handle, mut renderer) = modes_harness(
            vec![0.8; frames * 2],
            vec![0.2; frames * 2],
            vec![0.5; frames * 2],
            2,
            rate,
        );
        handle.request_play();
        let mut lead = [9.0f32; 2];
        renderer.render(&mut lead);
        assert_eq!(lead, [0.2, 0.2]);
        handle.request_mode(RenderMode::Dry);

        for i in 0..3 {
            let mut f = [9.0f32; 2];
            renderer.render(&mut f);
            let w = (i + 1) as f32 / n as f32;
            let expected = 0.2 * (1.0 - w) + 0.8 * w;
            assert!((f[0] - expected).abs() < 1e-6);
        }

        // Two quick requests mid-fade: the in-flight fade is untouched, only the latest survives.
        handle.request_mode(RenderMode::Centred);
        handle.request_mode(RenderMode::Spatial);

        for i in 3..n {
            let mut f = [9.0f32; 2];
            renderer.render(&mut f);
            let w = (i + 1) as f32 / n as f32;
            let expected = 0.2 * (1.0 - w) + 0.8 * w;
            assert!(
                (f[0] - expected).abs() < 1e-6,
                "the in-flight fade was altered at frame {i}"
            );
        }

        // On completion a new fade to the coalesced request (spatial) starts from dry.
        for i in 0..n {
            let mut f = [9.0f32; 2];
            renderer.render(&mut f);
            let w = (i + 1) as f32 / n as f32;
            let expected = 0.8 * (1.0 - w) + 0.2 * w;
            assert!(
                (f[0] - expected).abs() < 1e-6,
                "the coalesced fade is wrong at frame {i}"
            );
        }

        let mut after = [9.0f32; 2];
        renderer.render(&mut after);
        assert_eq!(after, [0.2, 0.2], "converged to the latest request only");
    }

    #[test]
    fn request_while_not_playing_selects_next_play_without_fade() {
        let (handle, mut renderer) =
            modes_harness(vec![0.8; 6], vec![0.2; 6], vec![0.5; 6], 2, 48_000);
        handle.request_mode(RenderMode::Dry);
        handle.request_play();
        let mut out = [9.0f32; 6];
        renderer.render(&mut out);
        assert_eq!(out.to_vec(), vec![0.8; 6], "dry from frame zero, no fade");
        assert_eq!(handle.state(), PlaybackState::Ended);

        handle.request_mode(RenderMode::Centred);
        handle.request_play();
        let mut again = [9.0f32; 6];
        renderer.render(&mut again);
        assert_eq!(
            again.to_vec(),
            vec![0.5; 6],
            "centred from frame zero, no fade"
        );
    }

    #[test]
    fn ended_fires_at_buffer_end_in_every_mode() {
        for mode in [RenderMode::Spatial, RenderMode::Centred, RenderMode::Dry] {
            let frames = 4;
            let (handle, mut renderer) = modes_harness(
                vec![0.8; frames * 2],
                vec![0.2; frames * 2],
                vec![0.5; frames * 2],
                2,
                48_000,
            );
            handle.request_mode(mode);
            handle.request_play();
            let mut out = vec![9.0f32; frames * 2];
            renderer.render(&mut out);
            assert_eq!(handle.state(), PlaybackState::Ended, "mode {mode:?}");
        }
    }

    #[test]
    fn replay_restarts_at_zero_with_no_fade_after_a_switch() {
        let rate = 1000;
        let n = crossfade_frames(rate);
        let frames = 4;
        assert!(frames < n, "the fade must be truncated by the buffer end");
        let (handle, mut renderer) = modes_harness(
            vec![0.8; frames * 2],
            vec![0.2; frames * 2],
            vec![0.5; frames * 2],
            2,
            rate,
        );
        handle.request_play();
        let mut lead = [9.0f32; 2];
        renderer.render(&mut lead);
        assert_eq!(lead, [0.2, 0.2], "spatial latched before the switch");

        handle.request_mode(RenderMode::Dry);
        let mut out = vec![9.0f32; (frames - 1) * 2];
        renderer.render(&mut out);
        let w = 1.0 / n as f32;
        assert!(
            (out[0] - (0.2 * (1.0 - w) + 0.8 * w)).abs() < 1e-6,
            "a fade genuinely started before truncation, got {}",
            out[0]
        );
        assert_eq!(handle.state(), PlaybackState::Ended);

        handle.request_play();
        let mut again = [9.0f32; 2];
        renderer.render(&mut again);
        assert_eq!(
            again,
            [0.8, 0.8],
            "replay clears the truncated fade and latches current = requested at frame zero"
        );
    }

    #[test]
    fn fade_operands_track_the_shared_playhead() {
        let rate = 1000;
        let n = crossfade_frames(rate);
        let frames = 20;
        let spatial: Vec<f32> = (0..frames).flat_map(|i| [i as f32 * 0.01; 2]).collect();
        let dry: Vec<f32> = (0..frames)
            .flat_map(|i| [0.5 + i as f32 * 0.01; 2])
            .collect();
        let (handle, mut renderer) = modes_harness(dry, spatial, vec![0.0; frames * 2], 2, rate);
        handle.request_play();
        let mut lead = [9.0f32; 2];
        renderer.render(&mut lead);
        assert_eq!(lead, [0.0, 0.0]);

        handle.request_mode(RenderMode::Dry);
        for i in 0..n {
            let playhead = 1 + i;
            let mut f = [9.0f32; 2];
            renderer.render(&mut f);
            let w = (i + 1) as f32 / n as f32;
            let old = playhead as f32 * 0.01;
            let new = 0.5 + playhead as f32 * 0.01;
            let expected = old * (1.0 - w) + new * w;
            assert!(
                (f[0] - expected).abs() < 1e-6,
                "fade frame {i} must blend the buffers at playhead {playhead}: {} vs {expected}",
                f[0]
            );
            assert_eq!(f[0], f[1]);
        }

        let mut after = [9.0f32; 2];
        renderer.render(&mut after);
        let expected = 0.5 + (1 + n) as f32 * 0.01;
        assert!(
            (after[0] - expected).abs() < 1e-6,
            "post-fade frame reads dry at the advanced playhead: {} vs {expected}",
            after[0]
        );
    }

    #[test]
    fn taps_carry_crossfaded_stereo_and_the_mono_average_during_a_fade() {
        let rate = 1000;
        let n = crossfade_frames(rate);
        let frames = 20;
        let mut spatial = Vec::new();
        let mut dry = Vec::new();
        for _ in 0..frames {
            spatial.push(0.2);
            spatial.push(0.4);
            dry.push(0.8);
            dry.push(0.6);
        }
        let (mut handle, mut renderer) =
            modes_harness(dry, spatial, vec![0.0; frames * 2], 2, rate);
        handle.request_play();
        let mut lead = [9.0f32; 2];
        renderer.render(&mut lead);
        handle.request_mode(RenderMode::Dry);
        let mut f = [9.0f32; 2];
        renderer.render(&mut f);

        let w = 1.0 / n as f32;
        let l = 0.2 * (1.0 - w) + 0.8 * w;
        let r = 0.4 * (1.0 - w) + 0.6 * w;

        let reference = drain_reference(&mut handle);
        assert_eq!(reference.len(), 2);
        assert!(
            (reference[1][0] - l).abs() < 1e-6,
            "reference L carries the fade"
        );
        assert!(
            (reference[1][1] - r).abs() < 1e-6,
            "reference R carries the fade"
        );

        let visual = drain(&mut handle);
        assert_eq!(visual.len(), 2);
        assert!(
            (visual[1] - 0.5 * (l + r)).abs() < 1e-6,
            "the visual tap is the mono average of the crossfaded frame"
        );
    }

    #[test]
    fn mono_device_output_is_the_lr_average() {
        let (handle, mut renderer) = modes_harness(
            vec![0.8; 4],
            vec![0.6, 0.2, 0.6, 0.2],
            vec![0.5; 4],
            1,
            48_000,
        );
        handle.request_play();
        let mut out = [9.0f32; 2];
        renderer.render(&mut out);
        assert!((out[0] - 0.4).abs() < 1e-6, "got {}", out[0]);
        assert!((out[1] - 0.4).abs() < 1e-6, "got {}", out[1]);
    }

    #[test]
    fn crossfade_is_ten_milliseconds_at_the_device_rate() {
        assert_eq!(crossfade_frames(48_000), 480);
        assert_eq!(crossfade_frames(44_100), 441);
        assert_eq!(
            crossfade_frames(40),
            1,
            "the fade never rounds to zero frames"
        );
    }

    #[test]
    fn single_frame_fade_reaches_the_new_mode_immediately() {
        let rate = 40;
        assert_eq!(crossfade_frames(rate), 1);
        let (handle, mut renderer) =
            modes_harness(vec![0.8; 8], vec![0.2; 8], vec![0.5; 8], 2, rate);
        handle.request_play();
        let mut lead = [9.0f32; 2];
        renderer.render(&mut lead);
        assert_eq!(lead, [0.2, 0.2]);

        handle.request_mode(RenderMode::Dry);
        let mut fade = [9.0f32; 2];
        renderer.render(&mut fade);
        assert_eq!(
            fade,
            [0.8, 0.8],
            "with N = 1 the first fade frame is 100% new"
        );

        let mut after = [9.0f32; 2];
        renderer.render(&mut after);
        assert_eq!(after, [0.8, 0.8]);
    }

    #[test]
    fn request_mode_on_the_legacy_path_is_inert() {
        let samples = vec![0.5f32, -0.5, 0.25, 0.75];
        let (handle, mut renderer) = harness(samples, 2, 2, 4096);
        handle.request_mode(RenderMode::Dry);
        handle.request_play();
        let mut out = [9.0f32; 2];
        renderer.render(&mut out);
        assert_eq!(out, [0.5, -0.5]);

        handle.request_mode(RenderMode::Centred);
        let mut rest = [9.0f32; 2];
        renderer.render(&mut rest);
        assert_eq!(
            rest,
            [0.25, 0.75],
            "mode requests must not alter lone-stereo output"
        );
    }

    #[test]
    fn loaded_voices_render_summed_and_replay_from_zero() {
        let dir = temp_dir("loaded_render");
        let a = dir.join("alice.wav");
        let b = dir.join("bob.wav");
        write_wav(&a, 1, 48_000, &[0.5, 0.25, 0.125]);
        write_wav(&b, 1, 48_000, &[0.25, 0.125]);

        const IR_FRAMES: usize = 16_384;
        let longest = 3;
        let out_frames = longest + IR_FRAMES - 1;

        let (handle, mut renderer) = prepared(&[a, b], 2);
        assert_eq!(handle.voices(), ["alice".to_string(), "bob".to_string()]);
        assert_eq!(handle.seat_labels(), ["R30\u{b0}", "L30\u{b0}"]);
        assert_eq!(handle.file_name(), "alice.wav");
        handle.request_mode(RenderMode::Dry);
        handle.request_play();

        let mut summed = [9.0f32; 6];
        renderer.render(&mut summed);
        assert_eq!(
            summed.to_vec(),
            vec![0.75, 0.75, 0.375, 0.375, 0.125, 0.125],
            "a below-ceiling dry buffer is the bit-exact per-sample sum, L = R"
        );
        assert_eq!(handle.state(), PlaybackState::Playing);

        let mut rest = vec![9.0f32; (out_frames - 3) * 2];
        renderer.render(&mut rest);
        assert_eq!(
            handle.state(),
            PlaybackState::Ended,
            "Ended fires at longest + ir - 1 frames"
        );

        handle.request_play();
        let mut again = [9.0f32; 6];
        renderer.render(&mut again);
        assert_eq!(again.to_vec(), vec![0.75, 0.75, 0.375, 0.375, 0.125, 0.125]);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn prepared_spatial_output_matches_the_composed_render() {
        let dir = temp_dir("prepared_spatial");
        let a = dir.join("alice.wav");
        let b = dir.join("bob.wav");
        write_wav(&a, 1, 48_000, &[0.5, -0.25]);
        write_wav(&b, 1, 48_000, &[0.25]);

        let buffers = voice_buffers(load_source(&[a.clone(), b.clone()], 48_000).unwrap());
        let brirs = Brirs::prepare(48_000).unwrap();
        let seat_irs: Vec<&[f32]> = brirs.assign(2).iter().map(|s| s.ir()).collect();
        let expected = spatial::render(&buffers, &seat_irs, brirs.centre().ir());

        let (handle, mut renderer) = prepared(&[a, b], 2);
        handle.request_play();
        let mut out = vec![9.0f32; expected.spatial.len()];
        renderer.render(&mut out);
        assert_eq!(
            out, expected.spatial,
            "production wiring must convolve voice k with seat k"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn prepared_lone_stereo_takes_the_legacy_path() {
        let dir = temp_dir("prepared_stereo");
        let path = dir.join("music.wav");
        write_wav(&path, 2, 48_000, &[0.95, -0.5, 0.25, 0.75]);
        let (handle, mut renderer) = prepared(&[path], 2);
        assert!(handle.voices().is_empty());
        assert!(handle.seat_labels().is_empty());
        handle.request_mode(RenderMode::Dry);
        handle.request_play();
        let mut out = [9.0f32; 4];
        renderer.render(&mut out);
        assert_eq!(
            out,
            [0.95, -0.5, 0.25, 0.75],
            "a lone stereo file passes through bit-for-bit with modes inert"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn render_to_file_writes_the_composed_spatial_mix() {
        let dir = temp_dir("render_file");
        let a = dir.join("alice.wav");
        let b = dir.join("bob.wav");
        let out = dir.join("out.wav");
        write_wav(&a, 1, 48_000, &[0.5, -0.25]);
        write_wav(&b, 1, 48_000, &[0.25]);

        let buffers = voice_buffers(load_source(&[a.clone(), b.clone()], 48_000).unwrap());
        let brirs = Brirs::prepare(48_000).unwrap();
        let seat_irs: Vec<&[f32]> = brirs.assign(2).iter().map(|s| s.ir()).collect();
        let expected = spatial::render(&buffers, &seat_irs, brirs.centre().ir());

        super::render_to_file(&[a, b], &out).unwrap();

        let mut reader = hound::WavReader::open(&out).unwrap();
        let spec = reader.spec();
        assert_eq!(spec.channels, 2);
        assert_eq!(spec.sample_rate, 48_000);
        assert_eq!(spec.sample_format, hound::SampleFormat::Float);
        let written: Vec<f32> = reader.samples::<f32>().map(Result::unwrap).collect();
        assert_eq!(written, expected.spatial);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn render_to_file_passes_a_lone_stereo_through() {
        let dir = temp_dir("render_stereo");
        let path = dir.join("music.wav");
        let out = dir.join("out.wav");
        let samples = [0.95f32, -0.5, 0.25, 0.75];
        write_wav(&path, 2, 48_000, &samples);

        super::render_to_file(&[path], &out).unwrap();

        let mut reader = hound::WavReader::open(&out).unwrap();
        let written: Vec<f32> = reader.samples::<f32>().map(Result::unwrap).collect();
        assert_eq!(written, samples);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn render_to_file_reports_an_unwritable_output() {
        let dir = temp_dir("render_unwritable");
        let a = dir.join("alice.wav");
        write_wav(&a, 1, 48_000, &[0.5]);
        let out = dir.join("missing").join("out.wav");

        let err = super::render_to_file(&[a], &out).unwrap_err();
        let message = err.message();
        assert!(
            message.starts_with(&format!(
                "Could not write output file '{}': ",
                out.to_string_lossy()
            )),
            "unexpected message: {message}"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn brir_error_message_is_actionable() {
        let err = PlaybackError::Brir(ClipError::Prepare("resampler init failed".to_string()));
        assert_eq!(
            err.message(),
            "Could not prepare the spatial audio filters for this output device: resampler init \
             failed. Try an output device configured for 44.1 kHz or 48 kHz."
        );
    }

    #[test]
    fn stereo_voice_error_renders_with_path_context() {
        let err = PlaybackError::StereoVoice(PathBuf::from("music.wav"));
        assert_eq!(
            err.message(),
            "Input file 'music.wav' is stereo; multi-voice playback requires mono voices."
        );
    }

    fn live_harness(output_rate: u32, device_channels: usize) -> LiveCore {
        let capacity = samples_at_rate(PLAYOUT_RING_MS, output_rate);
        live_core(output_rate, device_channels, capacity, 1 << 16, 1 << 16)
    }

    fn ramp(len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| (i as f32 + 1.0) / (len as f32 + 1.0))
            .collect()
    }

    // A quintet whose five lanes all carry the same value, so lane selection is transparent.
    fn flat(value: f32) -> [f32; 5] {
        [value; 5]
    }

    #[test]
    fn live_is_silent_until_the_prebuffer_fills() {
        let mut core = live_harness(48_000, 1);
        let prebuffer = samples_at_rate(PREBUFFER_MS, 48_000);
        assert_eq!(
            core.playout.push_slice(&vec![flat(0.5); prebuffer - 1]),
            prebuffer - 1
        );
        let mut out = vec![9.0f32; prebuffer - 1];
        core.renderer.render(&mut out);
        assert!(
            out.iter().all(|&s| s == 0.0),
            "below the prebuffer renders silence"
        );
    }

    #[test]
    fn live_audio_flows_once_the_prebuffer_is_filled() {
        let mut core = live_harness(48_000, 1);
        let prebuffer = samples_at_rate(PREBUFFER_MS, 48_000);
        let values = ramp(prebuffer);
        let quintets: Vec<[f32; 5]> = values.iter().map(|&v| flat(v)).collect();
        core.playout.push_slice(&quintets);
        let mut out = vec![9.0f32; prebuffer];
        core.renderer.render(&mut out);
        assert_eq!(
            out, values,
            "the queued samples render in order once filled"
        );
    }

    #[test]
    fn live_starvation_counts_one_underrun_per_episode() {
        let mut core = live_harness(48_000, 1);
        let prebuffer = samples_at_rate(PREBUFFER_MS, 48_000);
        core.playout.push_slice(&vec![flat(0.3); prebuffer]);
        let mut out = vec![9.0f32; prebuffer + 1];
        core.renderer.render(&mut out);
        assert_eq!(&out[..prebuffer], &vec![0.3f32; prebuffer][..]);
        assert_eq!(out[prebuffer], 0.0, "the starved frame renders silence");
        assert_eq!(core.underruns.load(Ordering::Relaxed), 1);

        let mut more = vec![9.0f32; 8];
        core.renderer.render(&mut more);
        assert!(more.iter().all(|&s| s == 0.0));
        assert_eq!(
            core.underruns.load(Ordering::Relaxed),
            1,
            "a further starved callback is the same episode"
        );
    }

    #[test]
    fn live_recovery_waits_for_the_prebuffer_again() {
        let mut core = live_harness(48_000, 1);
        let prebuffer = samples_at_rate(PREBUFFER_MS, 48_000);
        core.playout.push_slice(&vec![flat(0.3); prebuffer]);
        let mut drain = vec![9.0f32; prebuffer + 1];
        core.renderer.render(&mut drain);
        assert_eq!(core.underruns.load(Ordering::Relaxed), 1);

        core.playout.push_slice(&vec![flat(0.7); prebuffer - 1]);
        let mut partial = vec![9.0f32; 16];
        core.renderer.render(&mut partial);
        assert!(
            partial.iter().all(|&s| s == 0.0),
            "below the prebuffer stays silent"
        );

        core.playout.push_slice(&[flat(0.7)]);
        let mut resumed = vec![9.0f32; 4];
        core.renderer.render(&mut resumed);
        assert!(
            resumed.iter().all(|&s| s == 0.7),
            "a refilled prebuffer resumes audio"
        );
        assert_eq!(
            core.underruns.load(Ordering::Relaxed),
            1,
            "recovery is not a fresh underrun"
        );
    }

    #[test]
    fn live_prebuffer_gates_at_the_rate_derived_count() {
        for (rate, expected) in [(44_100u32, 1323usize), (48_000, 1440)] {
            let prebuffer = samples_at_rate(PREBUFFER_MS, rate);
            assert_eq!(prebuffer, expected, "prebuffer count at {rate}");

            let mut core = live_harness(rate, 1);
            core.playout.push_slice(&vec![flat(0.4); prebuffer - 1]);
            let mut silent = vec![9.0f32; prebuffer - 1];
            core.renderer.render(&mut silent);
            assert!(
                silent.iter().all(|&s| s == 0.0),
                "prebuffer-1 at {rate} is silent"
            );

            core.playout.push_slice(&[flat(0.4)]);
            let mut flowing = vec![9.0f32; 4];
            core.renderer.render(&mut flowing);
            assert!(
                flowing.iter().all(|&s| s == 0.4),
                "the prebuffer at {rate} flows"
            );
        }
    }

    #[test]
    fn live_reset_bump_discards_queued_samples_and_rearms() {
        let mut core = live_harness(48_000, 1);
        let prebuffer = samples_at_rate(PREBUFFER_MS, 48_000);
        core.playout.push_slice(&vec![flat(0.7); prebuffer + 50]);
        let mut played = vec![9.0f32; prebuffer + 10];
        core.renderer.render(&mut played);
        assert!(
            played.iter().all(|&s| s == 0.7),
            "the old stream plays before the reset"
        );

        core.reset.bump();
        let mut after = vec![9.0f32; 32];
        core.renderer.render(&mut after);
        assert!(
            after.iter().all(|&s| s == 0.0),
            "the bump discards the remaining old samples"
        );

        core.playout.push_slice(&vec![flat(-0.5); prebuffer]);
        let mut fresh = vec![9.0f32; 8];
        core.renderer.render(&mut fresh);
        assert!(
            fresh.iter().all(|&s| s == -0.5),
            "only fresh post-reset samples appear"
        );
        assert_eq!(
            core.underruns.load(Ordering::Relaxed),
            0,
            "a reset re-arms the prebuffer rather than counting an underrun"
        );
    }

    #[test]
    fn live_duplicates_mono_across_a_stereo_device() {
        let mut core = live_harness(48_000, 2);
        let prebuffer = samples_at_rate(PREBUFFER_MS, 48_000);
        let dry = ramp(prebuffer);
        // Spatial lane distinct from dry, so a stray spatial render would be caught.
        let quintets: Vec<[f32; 5]> = dry.iter().map(|&d| [d, 0.0, 0.0, 0.9, 0.9]).collect();
        core.playout.push_slice(&quintets);
        core.handle.request_mode(RenderMode::Dry);
        let mut out = vec![9.0f32; prebuffer * 2];
        core.renderer.render(&mut out);
        for (i, pair) in out.chunks_exact(2).enumerate() {
            assert_eq!(pair[0], pair[1], "channels equal at frame {i}");
            assert_eq!(pair[0], dry[i], "the dry lane duplicates to both channels");
        }
    }

    #[test]
    fn live_taps_visual_and_reference_frames() {
        let mut core = live_harness(48_000, 2);
        let prebuffer = samples_at_rate(PREBUFFER_MS, 48_000);
        // The default mode is spatial; a distinct spatial lane proves the taps carry it.
        let quintets: Vec<[f32; 5]> = (0..prebuffer)
            .map(|i| {
                let l = (i as f32 + 1.0) / (prebuffer as f32 + 1.0);
                [0.9, 0.1, 0.2, l, l * 0.5]
            })
            .collect();
        core.playout.push_slice(&quintets);
        let mut out = vec![9.0f32; prebuffer * 2];
        let instant = Instant::now();
        core.renderer
            .render_at(&mut out, instant, Duration::from_millis(7));

        let expected_pairs: Vec<[f32; 2]> = quintets.iter().map(|q| [q[3], q[4]]).collect();
        assert_eq!(
            drain_reference(&mut core.handle),
            expected_pairs,
            "the reference sees the selected spatial pair"
        );
        let expected_visual: Vec<f32> = quintets.iter().map(|q| 0.5 * (q[3] + q[4])).collect();
        assert_eq!(
            drain(&mut core.handle),
            expected_visual,
            "the visual tap is the mono average of the selected lane"
        );
        let meta = core.handle.reference_meta.try_pop().unwrap();
        assert_eq!(meta.admitted, prebuffer);
        assert_eq!(meta.device_latency, Duration::from_millis(7));
        assert!(
            core.handle.reference_meta.try_pop().is_none(),
            "exactly one meta commit per callback"
        );
    }

    #[test]
    fn live_request_play_is_inert() {
        let mut core = live_harness(48_000, 1);
        let prebuffer = samples_at_rate(PREBUFFER_MS, 48_000);
        let values = ramp(prebuffer + 4);
        let quintets: Vec<[f32; 5]> = values.iter().map(|&v| flat(v)).collect();
        core.playout.push_slice(&quintets);

        let mut first = vec![9.0f32; prebuffer];
        core.renderer.render(&mut first);
        assert_eq!(first.as_slice(), &values[..prebuffer]);
        assert_eq!(core.handle.state(), PlaybackState::Ready);

        core.handle.request_play();
        let mut rest = vec![9.0f32; 4];
        core.renderer.render(&mut rest);
        assert_eq!(
            rest.as_slice(),
            &values[prebuffer..],
            "request_play neither resets nor gates the live stream"
        );
        assert_eq!(
            core.handle.state(),
            PlaybackState::Ready,
            "a live handle stays Ready"
        );
    }

    #[test]
    fn live_selects_the_lane_for_each_mode() {
        for (mode, expected) in [
            (RenderMode::Dry, (0.8f32, 0.8f32)),
            (RenderMode::Centred, (0.2, 0.3)),
            (RenderMode::Spatial, (0.5, 0.6)),
        ] {
            let mut core = live_harness(48_000, 2);
            let prebuffer = samples_at_rate(PREBUFFER_MS, 48_000);
            let quintet = [0.8, 0.2, 0.3, 0.5, 0.6];
            core.playout.push_slice(&vec![quintet; prebuffer + 4]);
            core.handle.request_mode(mode);
            let mut out = [9.0f32; 2];
            core.renderer.render(&mut out);
            assert_eq!((out[0], out[1]), expected, "mode {mode:?} picks its lane");
        }
    }

    #[test]
    fn live_mid_stream_switch_crossfades_between_lanes() {
        let rate = 1000;
        let n = crossfade_frames(rate);
        let prebuffer = samples_at_rate(PREBUFFER_MS, rate);
        let mut core = live_harness(rate, 2);
        let quintet = [0.8, 0.5, 0.5, 0.2, 0.2];
        core.playout.push_slice(&vec![quintet; prebuffer + n + 4]);

        let mut lead = [9.0f32; 2];
        core.renderer.render(&mut lead);
        assert_eq!(
            lead,
            [0.2, 0.2],
            "the frame before the fade is 100% spatial"
        );

        core.handle.request_mode(RenderMode::Dry);
        for i in 0..n {
            let mut f = [9.0f32; 2];
            core.renderer.render(&mut f);
            let w = (i + 1) as f32 / n as f32;
            let expected = 0.2 * (1.0 - w) + 0.8 * w;
            assert!(
                (f[0] - expected).abs() < 1e-6,
                "fade frame {i}: {} vs {expected}",
                f[0]
            );
            assert_eq!(f[0], f[1]);
        }

        let mut after = [9.0f32; 2];
        core.renderer.render(&mut after);
        assert_eq!(
            after,
            [0.8, 0.8],
            "the final fade frame is 100% dry; no extra discontinuity sample"
        );
    }

    #[test]
    fn live_request_during_fade_is_deferred_and_coalesced() {
        let rate = 1000;
        let n = crossfade_frames(rate);
        let prebuffer = samples_at_rate(PREBUFFER_MS, rate);
        let mut core = live_harness(rate, 2);
        let quintet = [0.8, 0.5, 0.5, 0.2, 0.2];
        core.playout
            .push_slice(&vec![quintet; prebuffer + 2 * n + 4]);

        let mut lead = [9.0f32; 2];
        core.renderer.render(&mut lead);
        assert_eq!(lead, [0.2, 0.2]);
        core.handle.request_mode(RenderMode::Dry);

        for i in 0..3 {
            let mut f = [9.0f32; 2];
            core.renderer.render(&mut f);
            let w = (i + 1) as f32 / n as f32;
            let expected = 0.2 * (1.0 - w) + 0.8 * w;
            assert!((f[0] - expected).abs() < 1e-6);
        }

        // Two quick requests mid-fade: the in-flight fade is untouched, only the latest survives.
        core.handle.request_mode(RenderMode::Centred);
        core.handle.request_mode(RenderMode::Spatial);

        for i in 3..n {
            let mut f = [9.0f32; 2];
            core.renderer.render(&mut f);
            let w = (i + 1) as f32 / n as f32;
            let expected = 0.2 * (1.0 - w) + 0.8 * w;
            assert!(
                (f[0] - expected).abs() < 1e-6,
                "the in-flight fade was altered at frame {i}"
            );
        }

        // On completion a new fade to the coalesced request (spatial) starts from dry.
        for i in 0..n {
            let mut f = [9.0f32; 2];
            core.renderer.render(&mut f);
            let w = (i + 1) as f32 / n as f32;
            let expected = 0.8 * (1.0 - w) + 0.2 * w;
            assert!(
                (f[0] - expected).abs() < 1e-6,
                "the coalesced fade is wrong at frame {i}"
            );
        }

        let mut converged = [9.0f32; 2];
        core.renderer.render(&mut converged);
        assert_eq!(
            converged,
            [0.2, 0.2],
            "converged to the latest request only"
        );
    }

    #[test]
    fn live_mode_change_while_buffering_latches_without_a_fade() {
        let mut core = live_harness(48_000, 2);
        let prebuffer = samples_at_rate(PREBUFFER_MS, 48_000);
        let quintet = [0.8, 0.2, 0.3, 0.5, 0.6];
        core.playout.push_slice(&vec![quintet; prebuffer - 1]);
        let mut silent = [9.0f32; 8];
        core.renderer.render(&mut silent);
        assert!(
            silent.iter().all(|&s| s == 0.0),
            "below the prebuffer stays silent"
        );

        // Request dry while still buffering, then fill the prebuffer.
        core.handle.request_mode(RenderMode::Dry);
        core.playout.push_slice(&vec![quintet; 4]);
        let mut out = [9.0f32; 2];
        core.renderer.render(&mut out);
        assert_eq!(
            (out[0], out[1]),
            (0.8, 0.8),
            "the latch means dry plays from the first audible frame, no fade"
        );
    }
}
