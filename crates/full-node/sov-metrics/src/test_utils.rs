//! Test helpers that read back what both metrics backends recorded.
//!
//! The telegraf side is captured by [`TelegrafCapture`], the Prometheus side is read from the
//! default registry. Both, together with the metrics tracker, are process-global, so tests using
//! these helpers must run one per process (as `cargo nextest` does).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::TelegrafSocketConfig;

/// Telegraf stand-in: listens on a local UDP socket and records every received line.
///
/// UDP, because the TCP transport does not separate the last line of one flushed buffer from the
/// first line of the next one.
pub struct TelegrafCapture {
    addr: std::net::SocketAddr,
    lines: Arc<Mutex<Vec<String>>>,
}

impl TelegrafCapture {
    /// Binds `127.0.0.1:0` and starts recording on the current tokio runtime.
    pub async fn start() -> std::io::Result<Self> {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
        let addr = socket.local_addr()?;
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        tokio::spawn(async move {
            let mut buf = vec![0; 65536];
            loop {
                let size = socket
                    .recv(&mut buf)
                    .await
                    .expect("Telegraf capture failed to receive");
                let datagram = std::str::from_utf8(&buf[..size])
                    .expect("Metrics datagram is not UTF-8")
                    .to_owned();
                sink.lock()
                    .unwrap()
                    .extend(datagram.lines().map(str::to_owned));
            }
        });
        Ok(Self { addr, lines })
    }

    /// The address to put into [`crate::MonitoringConfig::telegraf_address`].
    pub fn telegraf_address(&self) -> TelegrafSocketConfig {
        TelegrafSocketConfig::udp(self.addr)
    }

    /// Waits until no new line has arrived for `quiet`.
    pub async fn settle(&self, quiet: std::time::Duration) {
        let mut seen = usize::MAX;
        while seen != self.lines.lock().unwrap().len() {
            seen = self.lines.lock().unwrap().len();
            tokio::time::sleep(quiet).await;
        }
    }

    /// All received points of the given measurement, in arrival order.
    pub fn points(&self, measurement: &str) -> Vec<Point> {
        self.lines
            .lock()
            .unwrap()
            .iter()
            .map(|line| Point::parse(line))
            .filter(|point| point.measurement == measurement)
            .collect()
    }
}

/// A parsed line of InfluxDB line protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Point {
    #[allow(missing_docs)]
    pub measurement: String,
    #[allow(missing_docs)]
    pub tags: BTreeMap<String, String>,
    /// Unescaped values; string fields without their quotes, integer fields with their `i` suffix.
    pub fields: BTreeMap<String, String>,
    /// Nanoseconds since the UNIX epoch, if the line has one.
    pub timestamp: Option<u128>,
}

impl Point {
    /// Parses one line. Panics on malformed input.
    pub fn parse(line: &str) -> Self {
        let parts = split_unescaped(line, b' ');
        let (head, fields, timestamp) = match parts[..] {
            [head, fields] => (head, fields, None),
            [head, fields, timestamp] => (
                head,
                fields,
                Some(timestamp.parse().expect("Invalid timestamp")),
            ),
            _ => panic!("Malformed line protocol: {line}"),
        };
        let head = split_unescaped(head, b',');
        Self {
            measurement: unescape(head[0]),
            tags: head[1..].iter().map(|kv| key_value(kv)).collect(),
            fields: split_unescaped(fields, b',')
                .into_iter()
                .map(key_value)
                .collect(),
            timestamp,
        }
    }

    /// Numeric value of a field. Panics if it is missing or not a number.
    pub fn field(&self, name: &str) -> f64 {
        let value = self
            .fields
            .get(name)
            .unwrap_or_else(|| panic!("Field {name} not found in {self:?}"));
        value
            .trim_end_matches(['i', 'u'])
            .parse()
            .unwrap_or_else(|_| panic!("Field {name} is not numeric in {self:?}"))
    }
}

/// Splits on `sep` outside quotes and escapes, keeping the parts raw.
fn split_unescaped(s: &str, sep: u8) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut start, mut escaped, mut quoted) = (0, false, false);
    for (i, b) in s.bytes().enumerate() {
        match b {
            _ if escaped => escaped = false,
            b'\\' => escaped = true,
            b'"' => quoted = !quoted,
            _ if b == sep && !quoted => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

fn key_value(kv: &str) -> (String, String) {
    match split_unescaped(kv, b'=')[..] {
        [key, value] => (unescape(key), unescape(value)),
        _ => panic!("Malformed key=value pair: {kv}"),
    }
}

fn unescape(s: &str) -> String {
    let s = s
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(s);
    let mut result = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => result.extend(chars.next()),
            c => result.push(c),
        }
    }
    result
}

/// Labels of a Prometheus series.
pub type Labels = BTreeMap<String, String>;

/// Every series of a histogram family in the default Prometheus registry: sample count and sum.
pub fn prometheus_histograms(name: &str) -> BTreeMap<Labels, (u64, f64)> {
    prometheus::gather()
        .into_iter()
        .filter(|family| family.name() == name)
        .flat_map(|mut family| family.take_metric())
        .map(|m| {
            let histogram = m.get_histogram();
            (
                labels(&m),
                (histogram.get_sample_count(), histogram.get_sample_sum()),
            )
        })
        .collect()
}

/// Every series of a counter or gauge family in the default Prometheus registry.
pub fn prometheus_values(name: &str) -> BTreeMap<Labels, f64> {
    prometheus::gather()
        .into_iter()
        .filter(|family| family.name() == name)
        .flat_map(|mut family| {
            let field_type = family.get_field_type();
            family.take_metric().into_iter().map(move |m| {
                let value = match field_type {
                    prometheus::proto::MetricType::COUNTER => m.get_counter().get_value(),
                    prometheus::proto::MetricType::GAUGE => m.get_gauge().get_value(),
                    other => panic!("Expected a counter or gauge, got {other:?}"),
                };
                (labels(&m), value)
            })
        })
        .collect()
}

fn labels(metric: &prometheus::proto::Metric) -> Labels {
    metric
        .get_label()
        .iter()
        .map(|l| (l.name().to_owned(), l.value().to_owned()))
        .collect()
}

/// Metrics dropped because the publisher queue was full, since the publisher last reported them
/// as a `sov_rollup_dropped_metrics` point (every 10 s).
pub fn unreported_dropped_metrics() -> usize {
    crate::influxdb::DROPPED_METRICS_COUNT.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tags_fields_and_timestamp() {
        let point = Point::parse(
            r#"my\ metric,tag=a\,b,other=c count=4660i,block\ height="10",path="a\\b\"c d" 1234567890"#,
        );

        assert_eq!(
            point,
            Point {
                measurement: "my metric".to_string(),
                tags: BTreeMap::from([
                    ("tag".to_string(), "a,b".to_string()),
                    ("other".to_string(), "c".to_string()),
                ]),
                fields: BTreeMap::from([
                    ("count".to_string(), "4660i".to_string()),
                    ("block height".to_string(), "10".to_string()),
                    ("path".to_string(), r#"a\b"c d"#.to_string()),
                ]),
                timestamp: Some(1234567890),
            }
        );
        assert_eq!(point.field("count"), 4660.0);
    }

    #[test]
    fn parses_line_without_tags_and_timestamp() {
        let point = Point::parse("sov_rollup_runner_da da_height=4660,sync_distance=-22136");

        assert_eq!(point.measurement, "sov_rollup_runner_da");
        assert!(point.tags.is_empty());
        assert_eq!(point.field("sync_distance"), -22136.0);
        assert_eq!(point.timestamp, None);
    }
}
