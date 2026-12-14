use crate::node_checker::RootHashCheck;
use crate::LatestHeightCheckStats;
use std::collections::BTreeSet;
use std::io::Write;

#[derive(Debug)]
pub struct LatestHeightCheckMetric {
    pub stats: LatestHeightCheckStats,
}

impl sov_metrics::Metric for LatestHeightCheckMetric {
    fn measurement_name(&self) -> &'static str {
        "sov_proxy_latest_height_check"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        let stats = &self.stats;
        write!(
            buffer,
            "{} nodes_ok={},nodes_failed={},height_diff={}",
            self.measurement_name(),
            stats.nodes_ok,
            stats.nodes_failed,
            stats.height_diff,
        )
    }

    fn track_in_prometheus(&self) {
        static GAUGES: std::sync::LazyLock<[sov_metrics::prometheus::IntGauge; 3]> =
            std::sync::LazyLock::new(|| {
                [
                    ("nodes_ok", "Nodes that answered the latest height check"),
                    ("nodes_failed", "Nodes that failed the latest height check"),
                    ("height_diff", "Spread of latest heights across nodes"),
                ]
                .map(|(field, help)| {
                    sov_metrics::prometheus::register_int_gauge!(
                        format!("sov_proxy_latest_height_check_{field}"),
                        help
                    )
                    .unwrap()
                })
            });
        GAUGES[0].set(self.stats.nodes_ok as i64);
        GAUGES[1].set(self.stats.nodes_failed as i64);
        GAUGES[2].set(self.stats.height_diff as i64);
    }
}

#[derive(Debug)]
pub struct RootHashCheckMetric {
    pub slot_number: u64,
    pub nodes_ok: u64,
    pub nodes_failed: u64,
    pub unique_state_roots: u64,
}

impl RootHashCheckMetric {
    pub(crate) fn from_check(check: &RootHashCheck) -> Self {
        let nodes_ok = check.node_results.len() as u64;
        let nodes_failed = check.failed_nodes.len() as u64;
        let unique_state_roots = check.node_results.values().collect::<BTreeSet<_>>().len() as u64;

        Self {
            slot_number: check.slot_number,
            nodes_ok,
            nodes_failed,
            unique_state_roots,
        }
    }
}

impl sov_metrics::Metric for RootHashCheckMetric {
    fn measurement_name(&self) -> &'static str {
        "sov_proxy_root_hash_check"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} slot_number={},nodes_ok={},nodes_failed={},unique_state_roots={}",
            self.measurement_name(),
            self.slot_number,
            self.nodes_ok,
            self.nodes_failed,
            self.unique_state_roots,
        )
    }

    fn track_in_prometheus(&self) {
        static GAUGES: std::sync::LazyLock<[sov_metrics::prometheus::IntGauge; 4]> =
            std::sync::LazyLock::new(|| {
                [
                    ("slot_number", "Slot of the latest root hash check"),
                    ("nodes_ok", "Nodes that answered the latest root hash check"),
                    (
                        "nodes_failed",
                        "Nodes that failed the latest root hash check",
                    ),
                    (
                        "unique_state_roots",
                        "Distinct state roots reported in the latest check",
                    ),
                ]
                .map(|(field, help)| {
                    sov_metrics::prometheus::register_int_gauge!(
                        format!("sov_proxy_root_hash_check_{field}"),
                        help
                    )
                    .unwrap()
                })
            });
        GAUGES[0].set(self.slot_number as i64);
        GAUGES[1].set(self.nodes_ok as i64);
        GAUGES[2].set(self.nodes_failed as i64);
        GAUGES[3].set(self.unique_state_roots as i64);
    }
}

#[cfg(test)]
mod prometheus_tests {
    use sov_metrics::Metric;

    #[test]
    fn root_hash_check_is_tracked_as_gauges() {
        super::RootHashCheckMetric {
            slot_number: 0x1234,
            nodes_ok: 0x1001,
            nodes_failed: 0x1002,
            unique_state_roots: 0x1003,
        }
        .track_in_prometheus();

        let exposition = sov_metrics::prometheus::TextEncoder::new()
            .encode_to_string(&sov_metrics::prometheus::gather())
            .unwrap();
        let mut samples: Vec<_> = exposition
            .lines()
            .filter(|line| line.starts_with("sov_proxy_root_hash_check_"))
            .collect();
        samples.sort_unstable();
        assert_eq!(
            samples,
            [
                r#"sov_proxy_root_hash_check_nodes_failed 4098"#,
                r#"sov_proxy_root_hash_check_nodes_ok 4097"#,
                r#"sov_proxy_root_hash_check_slot_number 4660"#,
                r#"sov_proxy_root_hash_check_unique_state_roots 4099"#,
            ]
        );
    }
}
