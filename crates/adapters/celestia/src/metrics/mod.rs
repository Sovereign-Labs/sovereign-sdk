pub mod client;
pub mod full;

#[derive(Debug, Clone, Copy)]
pub(crate) enum RollupNamespace {
    Batch,
    Proof,
}

impl RollupNamespace {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            RollupNamespace::Batch => "batch",
            RollupNamespace::Proof => "proof",
        }
    }
}

impl std::fmt::Display for RollupNamespace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Response time of every Celestia API call, shared by all `ApiCall` types: a `static` in a
/// generic impl would be one collector for all of them anyway.
fn track_api_call(
    api: &str,
    namespace: &str,
    is_success: bool,
    response_time: std::time::Duration,
) {
    static RESPONSE_TIME: std::sync::LazyLock<sov_metrics::prometheus::HistogramVec> =
        std::sync::LazyLock::new(|| {
            sov_metrics::prometheus::register_histogram_vec!(
                "sov_celestia_adapter_api_call_response_time_seconds",
                "Response time of Celestia node API calls",
                &["api", "namespace", "is_success"],
                sov_metrics::duration_buckets()
            )
            .unwrap()
        });
    RESPONSE_TIME
        .with_label_values(&[
            api.trim_start_matches("sov_celestia_adapter_"),
            namespace,
            if is_success { "true" } else { "false" },
        ])
        .observe(response_time.as_secs_f64());
}
