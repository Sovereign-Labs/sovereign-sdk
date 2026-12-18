use sov_metrics::Metric;
use std::io::Write;

#[derive(Debug)]
enum MetricContext {
    CpuHavey,
    StateHavey,
    ManyValues,
}

#[derive(Debug)]
struct SyntheticLoadMetric {
    duration: std::time::Duration,
    context: MetricContext,
}

impl Metric for SyntheticLoadMetric {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_value_setter"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{},context={:?} duration_us={}",
            self.measurement_name(),
            self.context,
            self.duration.as_micros()
        )
    }

    fn track_in_prometheus(&self) {
        static DURATION: std::sync::LazyLock<sov_metrics::prometheus::HistogramVec> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_histogram_vec!(
                    "sov_rollup_value_setter_duration_seconds",
                    "Duration of synthetic-load calls",
                    &["context"],
                    sov_metrics::duration_buckets()
                )
                .unwrap()
            });
        let context = match self.context {
            MetricContext::CpuHavey => "CpuHavey",
            MetricContext::StateHavey => "StateHavey",
            MetricContext::ManyValues => "ManyValues",
        };
        DURATION
            .with_label_values(&[context])
            .observe(self.duration.as_secs_f64());
    }
}

pub(crate) fn submit_cpu_heavy_metric(start_time: std::time::Instant) {
    let duration = start_time.elapsed();
    sov_metrics::track_metrics(|tracker| {
        let metric = SyntheticLoadMetric {
            duration,
            context: MetricContext::CpuHavey,
        };
        tracker.submit(metric);
    });
}

pub(crate) fn submit_state_heavy_metric(start_time: std::time::Instant) {
    let duration = start_time.elapsed();
    sov_metrics::track_metrics(|tracker| {
        let metric = SyntheticLoadMetric {
            duration,
            context: MetricContext::StateHavey,
        };
        tracker.submit(metric);
    });
}

pub(crate) fn submit_many_values_metric(start_time: std::time::Instant) {
    let duration = start_time.elapsed();
    sov_metrics::track_metrics(|tracker| {
        let metric = SyntheticLoadMetric {
            duration,
            context: MetricContext::ManyValues,
        };
        tracker.submit(metric);
    });
}

#[cfg(test)]
mod prometheus_tests {
    use sov_metrics::Metric;

    #[test]
    fn synthetic_load_duration_is_tracked_by_context() {
        super::SyntheticLoadMetric {
            duration: std::time::Duration::from_micros(0x1001),
            context: super::MetricContext::StateHavey,
        }
        .track_in_prometheus();

        let exposition = sov_metrics::prometheus::TextEncoder::new()
            .encode_to_string(&sov_metrics::prometheus::gather())
            .unwrap();
        let mut samples: Vec<_> = exposition
            .lines()
            .filter(|line| line.starts_with("sov_rollup_value_setter_duration_seconds_count"))
            .collect();
        samples.sort_unstable();
        assert_eq!(
            samples,
            [r#"sov_rollup_value_setter_duration_seconds_count{context="StateHavey"} 1"#,]
        );
    }
}
