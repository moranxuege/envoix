//! Per-connection Smart costs. Only the codec choice carries across blocks of
//! one file. Reconnects start with a fresh link estimate and the frozen hint.
use super::{EntryEncodingV2, ManifestV2DataError, ZSTD_COMPRESSION_LEVEL};
use std::time::{Duration, Instant};

const MIN_SMART_BYTES: usize = 4 * 1024;
const SAMPLE_SPANS: usize = 4;
const SPAN_BYTES: usize = 16 * 1024;
const SAMPLE_BYTES: usize = SAMPLE_SPANS * SPAN_BYTES;
const MIN_WRITE_BYTES: u64 = 128 * 1024;
const MIN_WRITE_TIME: Duration = Duration::from_millis(2);
const OBSERVATION_WEIGHT: f64 = 0.25;
const SWITCH_GAIN: f64 = 0.15;

#[derive(Default)]
struct Costs {
    wire_per_byte: Option<f64>,
    encode_per_byte: Option<f64>,
    write_bytes: u64,
    write_time: Duration,
}

fn observe(estimate: &mut Option<f64>, sample: f64) {
    *estimate = Some(estimate.map_or(sample, |old| old + OBSERVATION_WEIGHT * (sample - old)));
}

impl Costs {
    // Transport writes include buffering and backpressure. Aggregate small or
    // nearly instantaneous writes instead of treating them as a link speed.
    fn record_write(&mut self, bytes: usize, elapsed: Duration) {
        self.write_bytes = self.write_bytes.saturating_add(bytes as u64);
        self.write_time = self.write_time.saturating_add(elapsed);
        if self.write_bytes >= MIN_WRITE_BYTES && self.write_time >= MIN_WRITE_TIME {
            observe(
                &mut self.wire_per_byte,
                self.write_time.as_secs_f64() / self.write_bytes as f64,
            );
            self.write_bytes = 0;
            self.write_time = Duration::ZERO;
        }
    }

    fn record_encode(&mut self, bytes: usize, elapsed: Duration) {
        if bytes >= SAMPLE_BYTES && !elapsed.is_zero() {
            observe(
                &mut self.encode_per_byte,
                elapsed.as_secs_f64() / bytes as f64,
            );
        }
    }

    fn choose(
        &self,
        current: EntryEncodingV2,
        plain: usize,
        compressed: usize,
        elapsed: Duration,
    ) -> EntryEncodingV2 {
        use EntryEncodingV2::{Identity, Zstd};
        if compressed >= plain {
            return Identity;
        }
        // Normalize by raw send time. Until actual writes span a useful
        // window, the only evidence is the compression ratio.
        let encode = self
            .encode_per_byte
            .unwrap_or_else(|| elapsed.as_secs_f64() / plain as f64);
        let relative =
            compressed as f64 / plain as f64 + self.wire_per_byte.map_or(0.0, |wire| encode / wire);
        match current {
            Identity if relative < 1.0 - SWITCH_GAIN => Zstd,
            Zstd if relative * (1.0 - SWITCH_GAIN) > 1.0 => Identity,
            _ => current,
        }
    }
}

pub(super) struct SmartCompression {
    costs: Costs,
    compressor: zstd::bulk::Compressor<'static>,
    sample: Vec<u8>,
}

impl SmartCompression {
    pub(super) fn new() -> Result<Self, ManifestV2DataError> {
        Ok(Self {
            costs: Costs::default(),
            compressor: zstd::bulk::Compressor::new(ZSTD_COMPRESSION_LEVEL)
                .map_err(|_| ManifestV2DataError::UnsupportedEncoding)?,
            sample: Vec::new(),
        })
    }

    pub(super) fn record_write(&mut self, bytes: usize, elapsed: Duration) {
        self.costs.record_write(bytes, elapsed);
    }

    pub(super) fn encode(
        &mut self,
        preference: &mut EntryEncodingV2,
        bytes: Vec<u8>,
    ) -> Result<Vec<u8>, ManifestV2DataError> {
        use EntryEncodingV2::{Identity, Zstd};
        if bytes.len() < MIN_SMART_BYTES {
            return Ok(bytes);
        }
        if *preference == Identity && bytes.len() > SAMPLE_BYTES * 2 {
            // Four distributed slices of the buffer already read for BLAKE3.
            // A compressible file header alone should not justify a full encode.
            self.sample.clear();
            for i in 0..SAMPLE_SPANS {
                let offset = i * (bytes.len() - SPAN_BYTES) / (SAMPLE_SPANS - 1);
                self.sample
                    .extend_from_slice(&bytes[offset..offset + SPAN_BYTES]);
            }
            let start = Instant::now();
            let probe = self
                .compressor
                .compress(&self.sample)
                .map_err(|_| ManifestV2DataError::InvalidCompressedBlock)?;
            let elapsed = start.elapsed();
            // Keep measuring while sending raw blocks. A previous slow encode
            // must not prevent the model from noticing a recovered CPU.
            self.costs.record_encode(SAMPLE_BYTES, elapsed);
            if self
                .costs
                .choose(Identity, SAMPLE_BYTES, probe.len(), elapsed)
                == Identity
            {
                return Ok(bytes);
            }
        }

        let start = Instant::now();
        let encoded = self
            .compressor
            .compress(&bytes)
            .map_err(|_| ManifestV2DataError::InvalidCompressedBlock)?;
        let elapsed = start.elapsed();
        self.costs.record_encode(bytes.len(), elapsed);
        *preference = self
            .costs
            .choose(*preference, bytes.len(), encoded.len(), elapsed);
        Ok(if *preference == Zstd { encoded } else { bytes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use EntryEncodingV2::{Identity, Zstd};

    #[test]
    fn warmup_uses_real_write_time_and_weights_recent_samples() {
        let mut costs = Costs::default();
        let span = MIN_WRITE_BYTES as usize;
        costs.record_write(span, Duration::ZERO);
        assert!(costs.wire_per_byte.is_none());
        costs.record_write(span, Duration::from_millis(8));
        let first = costs.wire_per_byte.unwrap();
        assert_eq!(first, 0.004 / span as f64);
        costs.record_write(span / 2, Duration::from_millis(8));
        assert_eq!(costs.wire_per_byte, Some(first));
        costs.record_write(span / 2, Duration::from_millis(8));
        assert_eq!(costs.wire_per_byte, Some(first * 1.75));
    }

    #[test]
    fn switch_requires_a_material_improvement_over_the_incumbent_in_both_directions() {
        let mut costs = Costs::default();
        let n = 1_000_000;
        let cpu = Duration::from_millis(5);
        assert_eq!(costs.choose(Identity, n, 800_000, cpu), Zstd);
        costs.record_write(n, Duration::from_millis(20));
        // Encoding costs a quarter of the raw write time.
        assert_eq!(costs.choose(Identity, n, 650_000, cpu), Identity);
        assert_eq!(costs.choose(Identity, n, 550_000, cpu), Zstd);
        assert_eq!(costs.choose(Zstd, n, 900_000, cpu), Zstd);
        assert_eq!(costs.choose(Zstd, n, 950_000, cpu), Identity);
        assert_eq!(costs.choose(Zstd, n, n, cpu), Identity);
        assert_eq!(costs.choose(Zstd, n, n + 1, cpu), Identity);
    }

    #[test]
    fn cheap_probes_can_recover_from_a_slow_full_encode() {
        let mut costs = Costs::default();
        let n = SAMPLE_BYTES;
        costs.record_write(2 * n, Duration::from_millis(20));
        costs.record_encode(8 * n, Duration::from_millis(160));
        assert_eq!(costs.choose(Identity, n, n / 2, Duration::ZERO), Identity);
        for _ in 0..10 {
            costs.record_encode(n, Duration::from_millis(1));
        }
        assert_eq!(costs.choose(Identity, n, n / 2, Duration::ZERO), Zstd);
    }

    #[test]
    fn a_faster_path_or_slower_encoder_can_reverse_the_same_ratio() {
        let mut slow = Costs::default();
        let mut fast = Costs::default();
        let n = 1_000_000;
        slow.record_write(n, Duration::from_millis(100));
        fast.record_write(n, Duration::from_millis(4));
        let cpu = Duration::from_millis(6);
        assert_eq!(slow.choose(Identity, n, n / 2, cpu), Zstd);
        assert_eq!(fast.choose(Zstd, n, n / 2, cpu), Identity);
        assert_eq!(
            slow.choose(Zstd, n, n / 2, Duration::from_millis(80)),
            Identity
        );
    }
}
