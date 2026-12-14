use crate::node_discovery::ClusterMembership;
use sov_metrics::write_escaped_field_value;
use std::io::Write;

#[derive(Debug)]
pub(crate) struct ClusterUpdateMetric {
    pub membership: ClusterMembership,
    /// `true` if this emission reflects an actual membership or leader change;
    /// `false` if it is a periodic liveness re-emit of the unchanged state.
    pub cluster_changed: bool,
    pub advertised_membership: ClusterMembership,
    pub advertised_cluster_changed: bool,
    pub not_ready_followers_count: usize,
    /// Number of followers whose readiness probe failed entirely (unreachable,
    /// panicked, or cancelled). Disjoint from `not_ready_followers_count`.
    pub errored_followers_count: usize,
}

impl sov_metrics::Metric for ClusterUpdateMetric {
    fn measurement_name(&self) -> &'static str {
        "sov_proxy_cluster_update"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        // Leader and follower IDs are fields, not tags, because each distinct
        // tag value creates a new InfluxDB series and cluster membership can
        // change often enough to cause high-cardinality storage/query overhead.
        write!(buffer, "{} current_leader=\"", self.measurement_name(),)?;
        write_escaped_field_value(
            buffer,
            self.membership.leader_id.as_deref().unwrap_or("none"),
        )?;
        write!(buffer, "\",followers=\"")?;
        write_escaped_field_value(buffer, &format!("{:?}", self.membership.followers))?;
        write!(buffer, "\",cluster_changed={}", self.cluster_changed)?;

        write!(buffer, ",advertised_current_leader=\"")?;
        write_escaped_field_value(
            buffer,
            self.advertised_membership
                .leader_id
                .as_deref()
                .unwrap_or("none"),
        )?;
        write!(buffer, "\",advertised_followers=\"")?;
        write_escaped_field_value(
            buffer,
            &format!("{:?}", self.advertised_membership.followers),
        )?;
        write!(
            buffer,
            "\",advertised_cluster_changed={}",
            self.advertised_cluster_changed
        )?;
        write!(
            buffer,
            ",not_ready_followers_count={}",
            self.not_ready_followers_count
        )?;
        write!(
            buffer,
            ",errored_followers_count={}",
            self.errored_followers_count
        )
    }

    // Node ids stay out of Prometheus: they would be unbounded labels.
    fn track_in_prometheus(&self) {
        static GAUGES: std::sync::LazyLock<[sov_metrics::prometheus::IntGauge; 4]> =
            std::sync::LazyLock::new(|| {
                [
                    ("has_leader", "1 if the cluster has a leader, else 0"),
                    ("followers", "Followers in the cluster"),
                    (
                        "not_ready_followers",
                        "Followers whose readiness probe answered not ready",
                    ),
                    (
                        "errored_followers",
                        "Followers whose readiness probe failed",
                    ),
                ]
                .map(|(field, help)| {
                    sov_metrics::prometheus::register_int_gauge!(
                        format!("sov_proxy_cluster_update_{field}"),
                        help
                    )
                    .unwrap()
                })
            });
        static CHANGES: std::sync::LazyLock<sov_metrics::prometheus::IntCounter> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_int_counter!(
                    "sov_proxy_cluster_update_changes_total",
                    "Cluster membership or leader changes"
                )
                .unwrap()
            });
        GAUGES[0].set(self.membership.leader_id.is_some() as i64);
        GAUGES[1].set(self.membership.followers.len() as i64);
        GAUGES[2].set(self.not_ready_followers_count as i64);
        GAUGES[3].set(self.errored_followers_count as i64);
        if self.cluster_changed {
            CHANGES.inc();
        }
    }
}

#[derive(Debug)]
pub(crate) struct ClusterUpdateFailureMetric {
    pub stage: &'static str,
}

impl sov_metrics::Metric for ClusterUpdateFailureMetric {
    fn measurement_name(&self) -> &'static str {
        "sov_proxy_cluster_update_failure"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{},stage={} count=1",
            self.measurement_name(),
            self.stage,
        )
    }

    fn track_in_prometheus(&self) {
        static FAILURES: std::sync::LazyLock<sov_metrics::prometheus::IntCounterVec> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_int_counter_vec!(
                    "sov_proxy_cluster_update_failure_total",
                    "Failed cluster discovery updates",
                    &["stage"]
                )
                .unwrap()
            });
        FAILURES.with_label_values(&[self.stage]).inc();
    }
}
