use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, Stream};
use ringbuf::HeapRb;
use ringbuf::traits::Split;

use crate::audio::batch::{BatchMeta, Feed, META_RING_CAPACITY, MetaConsumer};
use crate::tuning::{MIN_RING_CAPACITY, fft_length};

pub type RingConsumer = ringbuf::HeapCons<f32>;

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
        let feed: Feed<f32> = Feed::new(producer, meta_producer);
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
    feed: Feed<f32>,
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
    mut feed: Feed<f32>,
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
    use super::{CaptureError, device_latency, first_channel, ring_capacity};
    use cpal::{InputCallbackInfo, InputStreamTimestamp, Sample, SampleFormat, StreamInstant};
    use ringbuf::HeapRb;
    use ringbuf::traits::{Consumer, Producer, Split};
    use std::time::Duration;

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
