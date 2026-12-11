// SPDX-License-Identifier: Apache-2.0
use std::io::{self, Read};
use std::time::Duration;

use anyhow::{Result, bail};

use super::range::{Counted, Counter, RangeSource, TransferStats};

const RETRIES: u32 = 5;

pub struct HttpSource {
    agent: ureq::Agent,
    url: String,
    size: u64,
    counter: Counter,
    backoff: Duration,
}

const BACKOFF: Duration = Duration::from_secs(2);

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .http_status_as_error(false)
        .user_agent(concat!("lunar/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

fn other(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionReset, message)
}

fn fatal(kind: io::ErrorKind, message: String) -> io::Error {
    io::Error::new(kind, message)
}

#[derive(Debug, PartialEq, Eq)]
struct ContentRange {
    start: u64,
    end: u64,
    total: Option<u64>,
}

fn parse_content_range(value: &str) -> Option<ContentRange> {
    let rest = value.trim().strip_prefix("bytes")?.trim_start();
    let (span, total) = rest.split_once('/')?;
    let (start, end) = span.trim().split_once('-')?;
    Some(ContentRange {
        start: start.trim().parse().ok()?,
        end: end.trim().parse().ok()?,
        total: total.trim().parse().ok(),
    })
}

fn request(
    agent: &ureq::Agent,
    url: &str,
    offset: u64,
    len: u64,
) -> io::Result<(ureq::Body, Option<u64>)> {
    let last = offset + len - 1;
    let response = agent
        .get(url)
        .header("Range", format!("bytes={offset}-{last}"))
        .call()
        .map_err(|err| other(format!("{url}: {err}")))?;
    let code = response.status().as_u16();
    match code {
        206 => {}
        200 => {
            return Err(fatal(
                io::ErrorKind::Unsupported,
                format!(
                    "{url}: the server ignored the Range header (HTTP 200); cannot read parts of the file"
                ),
            ));
        }
        404 | 410 => {
            return Err(fatal(
                io::ErrorKind::NotFound,
                format!("{url}: HTTP {code}"),
            ));
        }
        429 | 500..=599 => return Err(other(format!("{url}: HTTP {code}"))),
        _ => {
            return Err(fatal(
                io::ErrorKind::InvalidData,
                format!("{url}: HTTP {code}"),
            ));
        }
    }
    let header = response
        .headers()
        .get("content-range")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| {
            fatal(
                io::ErrorKind::InvalidData,
                format!("{url}: a 206 response without Content-Range"),
            )
        })?;
    let range = parse_content_range(header).ok_or_else(|| {
        fatal(
            io::ErrorKind::InvalidData,
            format!("{url}: cannot parse Content-Range {header:?}"),
        )
    })?;
    if range.start != offset || range.end != last {
        return Err(fatal(
            io::ErrorKind::InvalidData,
            format!(
                "{url}: asked for bytes {offset}-{last} but got {}-{} ({header})",
                range.start, range.end
            ),
        ));
    }
    Ok((response.into_body(), range.total))
}

fn delay(backoff: Duration, attempt: u32) -> Duration {
    (backoff * 2u32.pow(attempt.min(5) + 1)).min(Duration::from_secs(30))
}

fn with_retries<T>(backoff: Duration, mut attempt: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut failures = 0;
    loop {
        match attempt() {
            Err(err) if failures < RETRIES && err.kind() == io::ErrorKind::ConnectionReset => {
                std::thread::sleep(delay(backoff, failures));
                failures += 1;
            }
            other => return other,
        }
    }
}

impl HttpSource {
    pub fn connect(url: &str) -> Result<Self> {
        Self::connect_with(url, BACKOFF)
    }

    pub(crate) fn connect_with(url: &str, backoff: Duration) -> Result<Self> {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            bail!("{url} is not an http(s) URL");
        }
        let agent = agent();
        let counter = Counter::default();
        counter.request();
        let (mut body, total) = with_retries(backoff, || request(&agent, url, 0, 1))
            .map_err(|err| anyhow::anyhow!("cannot read {url}: {err}"))?;
        let mut first = [0u8; 1];
        body.as_reader()
            .read_exact(&mut first)
            .map_err(|err| anyhow::anyhow!("cannot read {url}: {err}"))?;
        counter.add_bytes(1);
        let Some(size) = total.filter(|size| *size > 0) else {
            bail!("{url}: the server did not tell the file size in Content-Range");
        };
        Ok(Self {
            agent,
            url: url.to_string(),
            size,
            counter,
            backoff,
        })
    }
}

impl RangeSource for HttpSource {
    fn size(&self) -> u64 {
        self.size
    }

    fn open(&self, offset: u64, len: u64) -> io::Result<Box<dyn Read + '_>> {
        if len == 0 {
            return Ok(Box::new(io::empty()));
        }
        self.counter.request();
        let (body, total) = request(&self.agent, &self.url, offset, len)?;
        if let Some(total) = total.filter(|total| *total != self.size) {
            return Err(fatal(
                io::ErrorKind::InvalidData,
                format!(
                    "{}: the file changed on the server (size {} became {total})",
                    self.url, self.size
                ),
            ));
        }
        Ok(Box::new(Counted {
            inner: body.into_reader().take(len),
            counter: &self.counter,
        }))
    }

    fn stats(&self) -> TransferStats {
        self.counter.stats()
    }

    fn retry_delay(&self, attempt: u32) -> Duration {
        delay(self.backoff, attempt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ota::range::read_range;
    use crate::ota::testutil::TestServer;

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 13 % 253) as u8).collect()
    }

    #[test]
    fn content_range_parsing() {
        assert_eq!(
            parse_content_range("bytes 0-0/7951945238"),
            Some(ContentRange {
                start: 0,
                end: 0,
                total: Some(7951945238)
            })
        );
        assert_eq!(
            parse_content_range("bytes 5-9/*"),
            Some(ContentRange {
                start: 5,
                end: 9,
                total: None
            })
        );
        assert_eq!(parse_content_range("items 1-2/3"), None);
        assert_eq!(parse_content_range("bytes */100"), None);
    }

    #[test]
    fn reads_ranges_through_a_redirect() {
        let data = pattern(5000);
        let server = TestServer::start(data.clone());
        let source = HttpSource::connect(&server.url("/redirect")).unwrap();
        assert_eq!(source.size(), 5000);
        assert_eq!(read_range(&source, 1000, 2000).unwrap(), &data[1000..3000]);
        assert_eq!(read_range(&source, 4990, 10).unwrap(), &data[4990..]);
        assert!(source.stats().requests >= 3);
        assert_eq!(source.stats().bytes, 1 + 2000 + 10);
    }

    #[test]
    fn a_server_without_range_support_is_refused() {
        let server = TestServer::start(pattern(100));
        server.ignore_range();
        let err = HttpSource::connect(&server.url("/ota.zip"))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("Range"), "{err}");
    }

    #[test]
    fn a_wrong_content_range_is_refused() {
        let server = TestServer::start(pattern(100));
        server.shift_range();
        let err = HttpSource::connect(&server.url("/ota.zip"))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("asked for bytes"), "{err}");
    }

    #[test]
    fn failures_and_cut_connections_are_retried() {
        let data = pattern(5000);
        let server = TestServer::start(data.clone());
        server.fail_next(2);
        let source =
            HttpSource::connect_with(&server.url("/ota.zip"), Duration::from_millis(1)).unwrap();
        server.cut_next(2);
        assert_eq!(read_range(&source, 100, 4000).unwrap(), &data[100..4100]);
    }

    #[test]
    fn missing_files_are_not_retried() {
        let server = TestServer::start(pattern(100));
        let err = HttpSource::connect(&server.url("/missing"))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("404"), "{err}");
        assert_eq!(server.requests(), 1);
    }
}
