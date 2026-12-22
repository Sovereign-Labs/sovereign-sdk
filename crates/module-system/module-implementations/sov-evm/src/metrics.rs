use sov_metrics::Metric;
use std::{io::Write, time::Duration};

#[derive(Debug)]
pub(crate) struct EvmTxMetrics {
    pub total_time: Duration,
    pub fetch_state_time: Duration,
    pub execution_time: Duration,
    pub state_commit_time: Duration,
    pub receipt_time: Duration,
    pub set_state_time: Duration,
    pub get_head_time: Duration,
    pub set_accessory_state_time: Duration,
}

impl Metric for EvmTxMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_evm_tx"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        let fields: &[(&str, Duration)] = &[
            ("total_time", self.total_time),
            ("fetch_prestate_time", self.fetch_state_time),
            ("execution_time", self.execution_time),
            ("state_commit_time", self.state_commit_time),
            ("receipt_time", self.receipt_time),
            ("set_state_time", self.set_state_time),
            ("get_head_time", self.get_head_time),
            ("set_accessory_state_time", self.set_accessory_state_time),
        ];
        write!(buffer, "{}", self.measurement_name())?;
        for (i, (name, val)) in fields.iter().enumerate() {
            let sep = if i == 0 { ' ' } else { ',' };
            write!(buffer, "{sep}{name}={}", val.as_micros())?;
        }
        Ok(())
    }

    // Recorded once per EVM transaction, so the labelled children are resolved once up front.
    fn track_in_prometheus(&self) {
        static TIMES: std::sync::LazyLock<[sov_metrics::prometheus::Histogram; 8]> =
            std::sync::LazyLock::new(|| {
                let times = sov_metrics::prometheus::register_histogram_vec!(
                    "sov_evm_tx_seconds",
                    "Time spent in each stage of processing an EVM transaction",
                    &["stage"],
                    sov_metrics::duration_buckets()
                )
                .unwrap();
                [
                    "total_time",
                    "fetch_prestate_time",
                    "execution_time",
                    "state_commit_time",
                    "receipt_time",
                    "set_state_time",
                    "get_head_time",
                    "set_accessory_state_time",
                ]
                .map(|stage| times.with_label_values(&[stage]))
            });
        for (histogram, time) in TIMES.iter().zip([
            self.total_time,
            self.fetch_state_time,
            self.execution_time,
            self.state_commit_time,
            self.receipt_time,
            self.set_state_time,
            self.get_head_time,
            self.set_accessory_state_time,
        ]) {
            histogram.observe(time.as_secs_f64());
        }
    }
}

#[cfg(test)]
mod tests {
    use sov_metrics::Metric;
    use std::time::Duration;

    #[test]
    fn stage_durations_are_tracked_under_their_stage() {
        super::EvmTxMetrics {
            total_time: Duration::from_micros(0x1000),
            fetch_state_time: Duration::from_micros(0x1001),
            execution_time: Duration::from_micros(0x1002),
            state_commit_time: Duration::from_micros(0x1003),
            receipt_time: Duration::from_micros(0x1004),
            set_state_time: Duration::from_micros(0x1005),
            get_head_time: Duration::from_micros(0x1006),
            set_accessory_state_time: Duration::from_micros(0x1007),
        }
        .track_in_prometheus();

        let exposition = sov_metrics::prometheus::TextEncoder::new()
            .encode_to_string(&sov_metrics::prometheus::gather())
            .unwrap();
        let samples: Vec<_> = exposition
            .lines()
            .filter(|l| l.starts_with("sov_evm_tx_seconds_sum"))
            .collect();
        assert_eq!(
            samples,
            [
                r#"sov_evm_tx_seconds_sum{stage="execution_time"} 0.004098"#,
                r#"sov_evm_tx_seconds_sum{stage="fetch_prestate_time"} 0.004097"#,
                r#"sov_evm_tx_seconds_sum{stage="get_head_time"} 0.004102"#,
                r#"sov_evm_tx_seconds_sum{stage="receipt_time"} 0.0041"#,
                r#"sov_evm_tx_seconds_sum{stage="set_accessory_state_time"} 0.004103"#,
                r#"sov_evm_tx_seconds_sum{stage="set_state_time"} 0.004101"#,
                r#"sov_evm_tx_seconds_sum{stage="state_commit_time"} 0.004099"#,
                r#"sov_evm_tx_seconds_sum{stage="total_time"} 0.004096"#,
            ]
        );
    }
}
