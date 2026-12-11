// SPDX-License-Identifier: Apache-2.0
use std::io::{self, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Result, bail};
use serde::Serialize;

const RETRIES: u32 = 5;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
const SMALL_READ_LIMIT: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct TransferStats {
    pub requests: u64,
    pub bytes: u64,
}

pub trait RangeSource: Sync {
    fn size(&self) -> u64;
    fn open(&self, offset: u64, len: u64) -> io::Result<Box<dyn Read + '_>>;
    fn stats(&self) -> TransferStats;

    fn retry_delay(&self, attempt: u32) -> Duration {
        Duration::from_secs(2u64.pow(attempt.min(5) + 1)).min(MAX_RETRY_DELAY)
    }
}

fn retryable(err: &io::Error) -> bool {
    !matches!(
        err.kind(),
        io::ErrorKind::InvalidData
            | io::ErrorKind::NotFound
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::Unsupported
            | io::ErrorKind::InvalidInput
    )
}

pub struct RangeReader<'a> {
    source: &'a dyn RangeSource,
    pos: u64,
    end: u64,
    inner: Option<Box<dyn Read + 'a>>,
    failures: u32,
}

impl<'a> RangeReader<'a> {
    pub fn new(source: &'a dyn RangeSource, offset: u64, len: u64) -> io::Result<Self> {
        match offset.checked_add(len) {
            Some(end) if end <= source.size() => Ok(Self {
                source,
                pos: offset,
                end,
                inner: None,
                failures: 0,
            }),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "range {offset}+{len} is outside the file ({} bytes)",
                    source.size()
                ),
            )),
        }
    }

    fn fail(&mut self, err: io::Error) -> io::Result<()> {
        if !retryable(&err) || self.failures >= RETRIES {
            return Err(err);
        }
        std::thread::sleep(self.source.retry_delay(self.failures));
        self.failures += 1;
        Ok(())
    }
}

impl Read for RangeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.end || buf.is_empty() {
            return Ok(0);
        }
        let want = buf
            .len()
            .min((self.end - self.pos).min(usize::MAX as u64) as usize);
        loop {
            if self.inner.is_none() {
                match self.source.open(self.pos, self.end - self.pos) {
                    Ok(reader) => self.inner = Some(reader),
                    Err(err) => {
                        self.fail(err)?;
                        continue;
                    }
                }
            }
            let reader = self.inner.as_mut().expect("reader was just opened");
            match reader.read(&mut buf[..want]) {
                Ok(0) => {
                    self.inner = None;
                    self.fail(io::Error::from(io::ErrorKind::UnexpectedEof))?;
                }
                Ok(n) => {
                    self.pos += n as u64;
                    self.failures = 0;
                    return Ok(n);
                }
                Err(err) => {
                    self.inner = None;
                    self.fail(err)?;
                }
            }
        }
    }
}

pub fn read_range(source: &dyn RangeSource, offset: u64, len: u64) -> Result<Vec<u8>> {
    if len > SMALL_READ_LIMIT {
        bail!("refusing to read {len} bytes into memory in one piece");
    }
    let mut data = vec![0u8; len as usize];
    RangeReader::new(source, offset, len)
        .and_then(|mut reader| reader.read_exact(&mut data))
        .map_err(|err| anyhow::anyhow!("cannot read {len} bytes at offset {offset}: {err}"))?;
    Ok(data)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

impl ByteRange {
    pub fn len(&self) -> u64 {
        self.end - self.start
    }

    pub fn is_empty(&self) -> bool {
        self.end == self.start
    }
}

pub fn merge_ranges(ranges: &[ByteRange], max_gap: u64) -> Vec<ByteRange> {
    let mut sorted: Vec<ByteRange> = ranges.iter().copied().filter(|r| !r.is_empty()).collect();
    sorted.sort_by_key(|r| (r.start, r.end));
    let mut merged: Vec<ByteRange> = Vec::new();
    for range in sorted {
        match merged.last_mut() {
            Some(last) if range.start <= last.end.saturating_add(max_gap) => {
                last.end = last.end.max(range.end);
            }
            _ => merged.push(range),
        }
    }
    merged
}

#[derive(Default)]
pub(crate) struct Counter {
    requests: AtomicU64,
    bytes: AtomicU64,
}

impl Counter {
    pub(crate) fn request(&self) {
        self.requests.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn add_bytes(&self, bytes: u64) {
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub(crate) fn stats(&self) -> TransferStats {
        TransferStats {
            requests: self.requests.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
        }
    }
}

pub(crate) struct Counted<'a, R> {
    pub(crate) inner: R,
    pub(crate) counter: &'a Counter,
}

impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.counter.bytes.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

#[cfg(test)]
pub struct MemorySource {
    data: Vec<u8>,
    counter: Counter,
}

#[cfg(test)]
impl MemorySource {
    pub fn new(data: Vec<u8>) -> Self {
        Self {
            data,
            counter: Counter::default(),
        }
    }
}

#[cfg(test)]
impl RangeSource for MemorySource {
    fn size(&self) -> u64 {
        self.data.len() as u64
    }

    fn open(&self, offset: u64, len: u64) -> io::Result<Box<dyn Read + '_>> {
        self.counter.request();
        let slice = usize::try_from(offset)
            .ok()
            .zip(usize::try_from(len).ok())
            .and_then(|(start, len)| self.data.get(start..start.checked_add(len)?))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range out of bounds"))?;
        Ok(Box::new(Counted {
            inner: slice,
            counter: &self.counter,
        }))
    }

    fn stats(&self) -> TransferStats {
        self.counter.stats()
    }

    fn retry_delay(&self, _attempt: u32) -> Duration {
        Duration::ZERO
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn r(start: u64, end: u64) -> ByteRange {
        ByteRange { start, end }
    }

    #[test]
    fn merging_joins_adjacent_overlapping_and_near_ranges() {
        let merged = merge_ranges(
            &[r(100, 200), r(0, 50), r(200, 300), r(310, 320), r(5, 5)],
            0,
        );
        assert_eq!(merged, vec![r(0, 50), r(100, 300), r(310, 320)]);
        let merged = merge_ranges(&[r(100, 200), r(0, 50), r(200, 300), r(310, 320)], 10);
        assert_eq!(merged, vec![r(0, 50), r(100, 320)]);
        let merged = merge_ranges(&[r(0, 50), r(60, 70)], 9);
        assert_eq!(merged.len(), 2);
        assert!(merge_ranges(&[], 10).is_empty());
        assert_eq!(merge_ranges(&[r(10, 40), r(20, 30)], 0), vec![r(10, 40)]);
    }

    struct Flaky {
        inner: MemorySource,
        failures: Mutex<Vec<io::ErrorKind>>,
        cut_after: usize,
    }

    struct Cut<'a> {
        inner: Box<dyn Read + 'a>,
        left: usize,
    }

    impl Read for Cut<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.left == 0 {
                return Err(io::Error::from(io::ErrorKind::ConnectionReset));
            }
            let want = buf.len().min(self.left);
            let n = self.inner.read(&mut buf[..want])?;
            self.left -= n;
            Ok(n)
        }
    }

    impl RangeSource for Flaky {
        fn size(&self) -> u64 {
            self.inner.size()
        }

        fn open(&self, offset: u64, len: u64) -> io::Result<Box<dyn Read + '_>> {
            if let Some(kind) = self.failures.lock().unwrap().pop() {
                return Err(io::Error::from(kind));
            }
            let inner = self.inner.open(offset, len)?;
            if self.cut_after > 0 && len as usize > self.cut_after {
                Ok(Box::new(Cut {
                    inner,
                    left: self.cut_after,
                }))
            } else {
                Ok(inner)
            }
        }

        fn stats(&self) -> TransferStats {
            self.inner.stats()
        }

        fn retry_delay(&self, _attempt: u32) -> Duration {
            Duration::ZERO
        }
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 % 251) as u8).collect()
    }

    #[test]
    fn reads_are_resumed_after_a_cut_connection() {
        let data = pattern(1000);
        let source = Flaky {
            inner: MemorySource::new(data.clone()),
            failures: Mutex::new(vec![io::ErrorKind::TimedOut]),
            cut_after: 300,
        };
        let got = read_range(&source, 100, 800).unwrap();
        assert_eq!(got, &data[100..900]);
        assert!(source.stats().requests >= 3);
    }

    #[test]
    fn fatal_errors_are_not_retried() {
        let source = Flaky {
            inner: MemorySource::new(pattern(10)),
            failures: Mutex::new(vec![io::ErrorKind::NotFound, io::ErrorKind::NotFound]),
            cut_after: 0,
        };
        assert!(read_range(&source, 0, 5).is_err());
        assert_eq!(source.failures.lock().unwrap().len(), 1);
    }

    #[test]
    fn retries_give_up() {
        let source = Flaky {
            inner: MemorySource::new(pattern(10)),
            failures: Mutex::new(vec![io::ErrorKind::TimedOut; 20]),
            cut_after: 0,
        };
        assert!(read_range(&source, 0, 5).is_err());
    }

    #[test]
    fn out_of_range_reads_are_refused() {
        let source = MemorySource::new(pattern(10));
        assert!(read_range(&source, 5, 6).is_err());
        assert!(read_range(&source, u64::MAX, 2).is_err());
        assert_eq!(read_range(&source, 5, 5).unwrap().len(), 5);
    }
}
