use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, Stream};
use ringbuf::HeapRb;
use ringbuf::traits::{Producer, Split};

use crate::tuning::{MIN_RING_CAPACITY, fft_length};

pub type RingConsumer = ringbuf::HeapCons<f32>;
type RingProducer = ringbuf::HeapProd<f32>;
pub type MetaConsumer = ringbuf::HeapCons<BatchMeta>;
pub type MetaProducer = ringbuf::HeapProd<BatchMeta>;

const META_RING_CAPACITY: usize = 64;

#[derive(Clone, Copy, Debug)]
pub struct BatchMeta {
    pub instant: Instant,
    pub device_latency: Duration,
    pub admitted: usize,
    pub start_total: u64,
    pub discontinuity: bool,
}

pub struct Feed {
    pub samples: RingProducer,
    pub meta: MetaProducer,
    pub total: u64,
    pending: bool,
}

impl Feed {
    pub fn new(samples: RingProducer, meta: MetaProducer) -> Feed {
        Feed {
            samples,
            meta,
            total: 0,
            pending: false,
        }
    }

    pub fn push(
        &mut self,
        batch: impl ExactSizeIterator<Item = f32>,
        instant: Instant,
        device_latency: Duration,
    ) {
        let offered = batch.len();
        let admitted = self.samples.push_iter(batch);
        let entry = BatchMeta {
            instant,
            device_latency,
            admitted,
            start_total: self.total,
            discontinuity: self.pending,
        };
        self.total += admitted as u64;
        self.pending = if self.meta.try_push(entry).is_ok() {
            admitted < offered
        } else {
            true
        };
    }
}

fn device_latency(timestamp: cpal::InputStreamTimestamp) -> Duration {
    timestamp.callback.duration_since(timestamp.capture)
}

#[derive(Debug)]
pub enum CaptureError {
    NoDefaultDevice,
    DefaultInputConfig(cpal::Error),
    UnsupportedFormat(SampleFormat),
    BuildStream(cpal::Error),
    PlayStream(cpal::Error),
}

impl CaptureError {
    pub fn message(&self) -> String {
        match self {
            CaptureError::NoDefaultDevice => {
                "No default input device found. Check that a microphone or other input device is \
                 connected and enabled."
                    .to_string()
            }
            CaptureError::DefaultInputConfig(err) => format!(
                "Could not read the default input device's configuration: {err}. The device may \
                 be unavailable or not support input."
            ),
            CaptureError::UnsupportedFormat(format) => format!(
                "The default input device uses an unsupported sample format ({format}). Only f32, \
                 i16 and u16 are supported."
            ),
            CaptureError::BuildStream(err) => format!(
                "Could not open the microphone input stream: {err}. On macOS this usually means \
                 microphone permission has not been granted to this terminal."
            ),
            CaptureError::PlayStream(err) => format!(
                "Could not start the microphone input stream: {err}. On macOS this usually means \
                 microphone permission has not been granted to this terminal."
            ),
        }
    }
}

pub struct Capture {
    pub stream: Stream,
    pub consumer: RingConsumer,
    pub meta: MetaConsumer,
    pub device_name: String,
    pub sample_rate: u32,
    pub error: Arc<OnceLock<String>>,
}

impl Capture {
    pub fn start() -> Result<Capture, CaptureError> {
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .ok_or(CaptureError::NoDefaultDevice)?;
        let device_name = device
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        let supported = device
            .default_input_config()
            .map_err(CaptureError::DefaultInputConfig)?;

        let sample_format = supported.sample_format();
        let sample_rate = supported.sample_rate();
        let channels = supported.channels().max(1) as usize;
        let config = supported.config();

        let (producer, consumer) = HeapRb::<f32>::new(ring_capacity(sample_rate)).split();
        let (meta_producer, meta) = HeapRb::<BatchMeta>::new(META_RING_CAPACITY).split();
        let feed = Feed::new(producer, meta_producer);
        let error = Arc::new(OnceLock::new());

        let stream = build_stream(
            &device,
            config,
            sample_format,
            channels,
            feed,
            error.clone(),
        )?;
        stream.play().map_err(CaptureError::PlayStream)?;

        Ok(Capture {
            stream,
            consumer,
            meta,
            device_name,
            sample_rate,
            error,
        })
    }
}

fn ring_capacity(sample_rate: u32) -> usize {
    MIN_RING_CAPACITY.max(fft_length(sample_rate))
}

fn build_stream(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    format: SampleFormat,
    channels: usize,
    feed: Feed,
    error: Arc<OnceLock<String>>,
) -> Result<Stream, CaptureError> {
    match format {
        SampleFormat::F32 => build_typed::<f32>(device, config, channels, feed, error),
        SampleFormat::I16 => build_typed::<i16>(device, config, channels, feed, error),
        SampleFormat::U16 => build_typed::<u16>(device, config, channels, feed, error),
        other => Err(CaptureError::UnsupportedFormat(other)),
    }
}

fn build_typed<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    channels: usize,
    mut feed: Feed,
    error: Arc<OnceLock<String>>,
) -> Result<Stream, CaptureError>
where
    T: cpal::SizedSample,
    f32: FromSample<T>,
{
    device
        .build_input_stream(
            config,
            move |data: &[T], info: &cpal::InputCallbackInfo| {
                let latency = device_latency(info.timestamp());
                feed.push(
                    first_channel(data, channels).map(|s| f32::from_sample(s)),
                    Instant::now(),
                    latency,
                );
            },
            move |err| {
                let _ = error.set(err.to_string());
            },
            None,
        )
        .map_err(CaptureError::BuildStream)
}

fn first_channel<T: Copy>(frame: &[T], channels: usize) -> impl ExactSizeIterator<Item = T> + '_ {
    frame.iter().step_by(channels).copied()
}

#[cfg(test)]
mod tests {
    use super::{BatchMeta, CaptureError, Feed, device_latency, first_channel, ring_capacity};
    use cpal::{InputCallbackInfo, InputStreamTimestamp, Sample, SampleFormat, StreamInstant};
    use ringbuf::HeapRb;
    use ringbuf::traits::{Consumer, Producer, Split};
    use std::time::{Duration, Instant};

    fn feed(
        sample_cap: usize,
        meta_cap: usize,
    ) -> (Feed, super::RingConsumer, super::MetaConsumer) {
        let (producer, consumer) = HeapRb::<f32>::new(sample_cap).split();
        let (meta_producer, meta_consumer) = HeapRb::<BatchMeta>::new(meta_cap).split();
        (Feed::new(producer, meta_producer), consumer, meta_consumer)
    }

    #[test]
    fn full_push_records_admitted_equals_offered_without_discontinuity() {
        let (mut feed, _samples, mut meta) = feed(8, 4);
        let instant = Instant::now();
        feed.push(
            [1.0f32, 2.0, 3.0].into_iter(),
            instant,
            Duration::from_millis(5),
        );
        let entry = meta.try_pop().unwrap();
        assert_eq!(entry.admitted, 3);
        assert_eq!(entry.start_total, 0);
        assert!(!entry.discontinuity);
        assert_eq!(entry.instant, instant);
        assert_eq!(entry.device_latency, Duration::from_millis(5));
    }

    #[test]
    fn cumulative_totals_accumulate_across_batches() {
        let (mut feed, _samples, mut meta) = feed(16, 4);
        feed.push([0.0f32; 3].into_iter(), Instant::now(), Duration::ZERO);
        feed.push([0.0f32; 5].into_iter(), Instant::now(), Duration::ZERO);
        assert_eq!(meta.try_pop().unwrap().start_total, 0);
        let second = meta.try_pop().unwrap();
        assert_eq!(second.start_total, 3);
        assert_eq!(second.admitted, 5);
    }

    #[test]
    fn partial_push_marks_the_next_entry_discontinuous() {
        let (mut feed, _samples, mut meta) = feed(4, 4);
        feed.push([0.5f32; 6].into_iter(), Instant::now(), Duration::ZERO);
        feed.push([0.5f32; 2].into_iter(), Instant::now(), Duration::ZERO);
        let first = meta.try_pop().unwrap();
        assert_eq!(first.admitted, 4, "full ring must admit fewer than offered");
        assert!(!first.discontinuity);
        let second = meta.try_pop().unwrap();
        assert!(second.discontinuity, "the loss lands on the next entry");
        assert_eq!(second.start_total, 4);
    }

    #[test]
    fn lost_metadata_carries_pending_discontinuity_into_next_entry() {
        let (mut feed, _samples, mut meta) = feed(64, 1);
        feed.push([0.1f32; 4].into_iter(), Instant::now(), Duration::ZERO);
        feed.push([0.2f32; 4].into_iter(), Instant::now(), Duration::ZERO);
        let first = meta.try_pop().unwrap();
        assert!(!first.discontinuity);
        feed.push([0.3f32; 4].into_iter(), Instant::now(), Duration::ZERO);
        let third = meta.try_pop().unwrap();
        assert!(third.discontinuity, "lost entry must flag the next one");
        assert_eq!(
            third.start_total, 8,
            "totals must count samples admitted under the lost entry"
        );
        assert_eq!(third.admitted, 4);
    }

    fn input_timestamp(capture_ms: u64, callback_ms: u64) -> InputStreamTimestamp {
        InputStreamTimestamp {
            callback: StreamInstant::from_millis(callback_ms),
            capture: StreamInstant::from_millis(capture_ms),
        }
    }

    #[test]
    fn device_latency_is_callback_minus_capture() {
        let info = InputCallbackInfo::new(input_timestamp(10, 22));
        assert_eq!(device_latency(info.timestamp()), Duration::from_millis(12));
    }

    #[test]
    fn device_latency_saturates_when_capture_is_later() {
        let info = InputCallbackInfo::new(input_timestamp(22, 10));
        assert_eq!(device_latency(info.timestamp()), Duration::ZERO);
    }

    #[test]
    fn first_channel_of_mono_keeps_every_sample() {
        let frame = [1.0f32, 2.0, 3.0, 4.0];
        assert_eq!(first_channel(&frame, 1).collect::<Vec<_>>(), frame);
    }

    #[test]
    fn first_channel_of_stereo_takes_left() {
        let frame = [1.0f32, 2.0, 3.0, 4.0, 5.0, 6.0];
        assert_eq!(
            first_channel(&frame, 2).collect::<Vec<_>>(),
            [1.0, 3.0, 5.0]
        );
    }

    #[test]
    fn first_channel_of_n_channels_advances_by_count() {
        let frame = [1i16, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(first_channel(&frame, 4).collect::<Vec<_>>(), [1, 5]);
    }

    #[test]
    fn i16_conversion_spans_full_range() {
        assert_eq!(f32::from_sample(i16::MIN), -1.0);
        assert!((f32::from_sample(i16::MAX) - 1.0).abs() < 1e-4);
    }

    #[test]
    fn u16_midpoint_converts_to_zero() {
        assert_eq!(f32::from_sample(32_768u16), 0.0);
        assert_eq!(f32::from_sample(u16::MIN), -1.0);
        assert!((f32::from_sample(u16::MAX) - 1.0).abs() < 1e-4);
    }

    #[test]
    fn ring_drops_incoming_when_full_and_keeps_oldest() {
        let (mut producer, mut consumer) = HeapRb::<f32>::new(4).split();
        assert_eq!(producer.push_iter([1.0, 2.0, 3.0, 4.0].into_iter()), 4);
        assert_eq!(producer.push_iter([5.0, 6.0].into_iter()), 0);

        let mut out = [0.0f32; 8];
        let n = consumer.pop_slice(&mut out);
        assert_eq!(&out[..n], &[1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn ring_capacity_holds_a_full_window_above_the_16k_floor() {
        assert_eq!(ring_capacity(48_000), 16_384);
        assert_eq!(ring_capacity(192_000), 16_384);
        assert_eq!(ring_capacity(384_000), 32_768);
    }

    #[test]
    fn error_messages_are_explanatory() {
        assert!(
            CaptureError::NoDefaultDevice
                .message()
                .contains("input device")
        );
        assert!(
            CaptureError::DefaultInputConfig(cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable))
                .message()
                .contains("configuration")
        );
        assert!(
            CaptureError::UnsupportedFormat(SampleFormat::F64)
                .message()
                .contains("unsupported sample format")
        );
        assert!(
            CaptureError::BuildStream(cpal::Error::new(cpal::ErrorKind::PermissionDenied))
                .message()
                .contains("permission")
        );
        assert!(
            CaptureError::PlayStream(cpal::Error::new(cpal::ErrorKind::PermissionDenied))
                .message()
                .contains("permission")
        );
    }
}
