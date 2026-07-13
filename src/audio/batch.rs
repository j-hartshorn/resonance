use std::time::{Duration, Instant};

use ringbuf::traits::{Consumer, Producer};

pub const META_RING_CAPACITY: usize = 64;
const CHUNK: usize = 1024;

#[derive(Clone, Copy, Debug)]
pub struct BatchMeta {
    pub instant: Instant,
    pub device_latency: Duration,
    pub admitted: usize,
    pub start_total: u64,
    pub discontinuity: bool,
}

pub type MetaProducer = ringbuf::HeapProd<BatchMeta>;
pub type MetaConsumer = ringbuf::HeapCons<BatchMeta>;

pub struct Feed<T> {
    pub samples: ringbuf::HeapProd<T>,
    pub meta: MetaProducer,
    pub total: u64,
    pending: bool,
}

impl<T> Feed<T> {
    pub fn new(samples: ringbuf::HeapProd<T>, meta: MetaProducer) -> Feed<T> {
        Feed {
            samples,
            meta,
            total: 0,
            pending: false,
        }
    }

    pub fn push(
        &mut self,
        batch: impl ExactSizeIterator<Item = T>,
        instant: Instant,
        device_latency: Duration,
    ) {
        let offered = batch.len();
        let admitted = self.samples.push_iter(batch);
        self.commit(offered, admitted, instant, device_latency);
    }

    pub fn commit(
        &mut self,
        offered: usize,
        admitted: usize,
        instant: Instant,
        device_latency: Duration,
    ) {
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

pub struct DrainOutcome {
    pub oldest: Option<BatchMeta>,
    pub discontinuity: bool,
}

pub struct Pairing<T> {
    popped_total: u64,
    buf: Vec<T>,
}

impl<T: Copy + Default> Default for Pairing<T> {
    fn default() -> Pairing<T> {
        Pairing {
            popped_total: 0,
            buf: vec![T::default(); CHUNK],
        }
    }
}

impl<T: Copy + Default> Pairing<T> {
    pub fn drain(
        &mut self,
        meta: &mut MetaConsumer,
        samples: &mut ringbuf::HeapCons<T>,
        mut sink: impl FnMut(&[T], Option<(&BatchMeta, usize)>),
    ) -> DrainOutcome {
        let mut oldest = None;
        let mut discontinuity = false;
        while let Some(entry) = meta.try_pop() {
            discontinuity |= entry.discontinuity;
            if entry.start_total > self.popped_total {
                let orphans = entry.start_total - self.popped_total;
                self.popped_total += drain_count(samples, &mut self.buf, orphans, |chunk, _| {
                    sink(chunk, None)
                });
                discontinuity = true;
            }
            let drained = drain_count(
                samples,
                &mut self.buf,
                entry.admitted as u64,
                |chunk, offset| sink(chunk, Some((&entry, offset))),
            );
            self.popped_total += drained;
            if drained < entry.admitted as u64 {
                discontinuity = true;
            } else if oldest.is_none() && entry.admitted > 0 {
                oldest = Some(entry);
            }
        }
        DrainOutcome {
            oldest,
            discontinuity,
        }
    }
}

fn drain_count<T: Copy>(
    samples: &mut ringbuf::HeapCons<T>,
    buf: &mut [T],
    count: u64,
    mut sink: impl FnMut(&[T], usize),
) -> u64 {
    let mut popped = 0u64;
    while popped < count {
        let want = ((count - popped) as usize).min(buf.len());
        let n = samples.pop_slice(&mut buf[..want]);
        if n == 0 {
            break;
        }
        sink(&buf[..n], popped as usize);
        popped += n as u64;
    }
    popped
}

#[cfg(test)]
mod tests {
    use super::{BatchMeta, Feed, MetaConsumer, Pairing};
    use ringbuf::HeapRb;
    use ringbuf::traits::{Consumer, Split};
    use std::time::{Duration, Instant};

    fn feed(
        sample_cap: usize,
        meta_cap: usize,
    ) -> (Feed<f32>, ringbuf::HeapCons<f32>, MetaConsumer) {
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

    #[test]
    fn drain_attributes_chunks_to_their_batch_with_offsets() {
        let (mut feed, mut samples, meta) = feed(64, 8);
        let t_a = Instant::now();
        let t_b = t_a + Duration::from_millis(10);
        feed.push([0.1f32; 4].into_iter(), t_a, Duration::ZERO);
        feed.push([0.2f32; 3].into_iter(), t_b, Duration::ZERO);

        let mut meta = meta;
        let mut pairing = Pairing::default();
        let mut seen = Vec::new();
        let outcome = pairing.drain(&mut meta, &mut samples, |chunk, attribution| {
            let (entry, offset) = attribution.expect("all chunks are paired");
            seen.push((chunk.to_vec(), entry.instant, offset));
        });

        assert!(!outcome.discontinuity);
        assert_eq!(outcome.oldest.unwrap().instant, t_a);
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0], (vec![0.1f32; 4], t_a, 0));
        assert_eq!(seen[1], (vec![0.2f32; 3], t_b, 0));
    }

    #[test]
    fn drain_splits_large_batches_into_offset_chunks() {
        let (mut feed, mut samples, meta) = feed(4096, 8);
        feed.push([0.1f32; 2500].into_iter(), Instant::now(), Duration::ZERO);

        let mut meta = meta;
        let mut pairing = Pairing::default();
        let mut seen = Vec::new();
        pairing.drain(&mut meta, &mut samples, |chunk, attribution| {
            let (_, offset) = attribution.expect("all chunks are paired");
            seen.push((chunk.len(), offset));
        });
        assert_eq!(
            seen,
            [(1024, 0), (1024, 1024), (452, 2048)],
            "chunks beyond the buffer must carry their in-batch offsets"
        );
    }

    #[test]
    fn drain_flags_orphans_and_realigns_at_the_next_entry() {
        let (mut feed, mut samples, meta) = feed(64, 1);
        feed.push([0.1f32; 4].into_iter(), Instant::now(), Duration::ZERO);
        feed.push([0.2f32; 4].into_iter(), Instant::now(), Duration::ZERO);

        let mut meta = meta;
        let mut pairing = Pairing::default();
        let mut drained = 0;
        let outcome = pairing.drain(&mut meta, &mut samples, |chunk, _| drained += chunk.len());
        assert!(!outcome.discontinuity);
        assert_eq!(drained, 4, "orphans wait for the next entry");

        feed.push([0.3f32; 4].into_iter(), Instant::now(), Duration::ZERO);
        let mut orphans = 0;
        let mut paired = 0;
        let outcome = pairing.drain(
            &mut meta,
            &mut samples,
            |chunk, attribution| match attribution {
                None => orphans += chunk.len(),
                Some(_) => paired += chunk.len(),
            },
        );
        assert!(outcome.discontinuity);
        assert_eq!(orphans, 4);
        assert_eq!(paired, 4);
    }
}
