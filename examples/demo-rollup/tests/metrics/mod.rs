//! Checks that the Prometheus collectors record the same data as the telegraf points.

use std::collections::BTreeMap;
use std::time::Duration;

use sov_demo_rollup::MockDemoRollup;
use sov_metrics::test_utils::{
    prometheus_histograms, prometheus_values, unreported_dropped_metrics, Labels, Point,
    TelegrafCapture,
};
use sov_modules_api::execution_mode::Native;
use sov_modules_api::OperatingMode;
use sov_test_utils::test_rollup::RollupBuilder;
use sov_test_utils::TEST_DEFAULT_MOCK_DA_PERIODIC_PRODUCING;

use crate::bank::helpers::{
    build_create_token_tx, build_multiple_transfers, create_keys_and_addresses,
    send_tx_and_wait_for_status,
};
use crate::test_helpers::test_genesis_source;

const MICROS: f64 = 1e-6;
const MILLIS: f64 = 1e-3;

#[tokio::test(flavor = "multi_thread")]
async fn telegraf_and_prometheus_metrics_match() -> anyhow::Result<()> {
    let capture = TelegrafCapture::start().await?;
    let telegraf_address = capture.telegraf_address();
    let rollup = RollupBuilder::<MockDemoRollup<Native>>::new(
        test_genesis_source(OperatingMode::Operator),
        TEST_DEFAULT_MOCK_DA_PERIODIC_PRODUCING,
        0,
    )
    .set_config(|c| c.telegraf_address = telegraf_address)
    .start()
    .await?;

    let (key, _, token_id, recipient) = create_keys_and_addresses();
    send_tx_and_wait_for_status(&[build_create_token_tx(&key, 0, 1_000_000)], &rollup.client)
        .await?;
    let transfers = build_multiple_transfers(&[10; 20], &key, token_id, recipient, 1);
    send_tx_and_wait_for_status(&transfers, &rollup.client).await?;
    rollup.wait_for_rollup_height_advance_by(2).await;
    // Shutdown makes the publisher flush everything it still holds.
    rollup.shutdown().await?;
    capture.settle(Duration::from_millis(500)).await;

    let dropped = unreported_dropped_metrics() as f64
        + sum_field(
            &capture.points("sov_rollup_dropped_metrics"),
            "dropped_metrics",
        );
    assert_eq!(
        dropped, 0.0,
        "A dropped metric reaches Prometheus but not telegraf, so nothing below can match"
    );

    assert_histograms_match(
        &capture,
        "sov_rollup_transaction_execution_us",
        "sov_rollup_transaction_execution_seconds",
        MICROS,
        |p| {
            vec![(
                tag_labels(p, &["context", "status", "call_message"]),
                p.field("value"),
            )]
        },
    );
    assert_histograms_match(
        &capture,
        "sov_rollup_runner_times_us",
        "sov_rollup_runner_times_seconds",
        MICROS,
        |p| {
            stage_samples(
                p,
                &[],
                &[
                    "process_slot",
                    "apply_slot",
                    "stf_transition",
                    "extract_blobs",
                    "blob_extraction_proof",
                    "processing_changes_time",
                ],
            )
        },
    );
    assert_histograms_match(
        &capture,
        "sov_rollup_slot_execution_time_us",
        "sov_rollup_slot_execution_time_seconds",
        MICROS,
        |p| {
            stage_samples(
                p,
                &["context"],
                &[
                    "blobs_selection",
                    "finalization",
                    "begin_hooks",
                    "blobs_processing",
                    "end_hooks",
                ],
            )
        },
    );
    assert_histograms_match(
        &capture,
        "sov_runner_process_stf_changes",
        "sov_runner_process_stf_changes_seconds",
        MICROS,
        |p| {
            stage_samples(
                p,
                &[],
                &[
                    "total_time",
                    "processing_finalized_transitions_time",
                    "ledger_materializing_time",
                    "saving_to_storage_time",
                    "committing_storage_time",
                    "update_api_storage_time",
                    "sending_stf_to_prover_time",
                ],
            )
        },
    );
    assert_histograms_match(
        &capture,
        "sov_rollup_runner_da",
        "sov_rollup_runner_da_get_block_time_seconds",
        MILLIS,
        |p| vec![(Labels::new(), p.field("get_block_time_ms"))],
    );
    assert_histograms_match(
        &capture,
        "sov_rollup_preferred_sequencer_executor_event",
        "sov_rollup_preferred_sequencer_executor_event_duration_seconds",
        MICROS,
        |p| vec![(tag_labels(p, &["event_type"]), p.field("duration_us"))],
    );
    assert_histograms_match(
        &capture,
        "sov_nomt_commit_detailed",
        "sov_nomt_commit_detailed_seconds",
        MICROS,
        |p| {
            stage_samples(
                p,
                &[],
                &[
                    "merklized_write_user",
                    "merklized_write_kernel",
                    "merklized_total",
                    "merklized_from_caller",
                    "flat_prepare",
                    "flat_write",
                    "accessory_commit",
                    "ledger_commit",
                ],
            )
        },
    );

    let runner_counts = capture.points("sov_rollup_runner_counts");
    for (field, counter) in [
        ("batches_c", "sov_rollup_runner_counts_batches_total"),
        (
            "transactions_c",
            "sov_rollup_runner_counts_transactions_total",
        ),
        ("batch_bytes", "sov_rollup_runner_counts_batch_bytes_total"),
        ("proof_bytes", "sov_rollup_runner_counts_proof_bytes_total"),
    ] {
        assert_eq!(
            prometheus_values(counter),
            BTreeMap::from([(Labels::new(), sum_field(&runner_counts, field))]),
            "{counter} must equal the sum of sov_rollup_runner_counts.{field}"
        );
    }
    assert_eq!(
        prometheus_values("sov_rollup_preferred_sequencer_executor_event_batch_size_total"),
        sums_by(
            &capture.points("sov_rollup_preferred_sequencer_executor_event"),
            |p| vec![(tag_labels(p, &["event_type"]), p.field("batch_size"))]
        ),
    );
    assert_eq!(
        prometheus_values("sov_rollup_slot_execution_gas_used_total"),
        sums_by(&capture.points("sov_rollup_slot_execution_time_us"), |p| {
            // Only the user-space point counts gas; the other one repeats it.
            if !p.fields.contains_key("begin_hooks") {
                return vec![];
            }
            [("compute", "gas_used_compute"), ("mem", "gas_used_mem")]
                .into_iter()
                .map(|(kind, field)| {
                    let mut labels = tag_labels(p, &["context"]);
                    labels.insert("kind".to_string(), kind.to_string());
                    (labels, p.field(field))
                })
                .collect()
        }),
    );

    let last_runner_da = capture
        .points("sov_rollup_runner_da")
        .pop()
        .expect("The runner reported no DA progress");
    assert_eq!(
        prometheus_values("sov_rollup_runner_da_sync_distance"),
        BTreeMap::from([(Labels::new(), last_runner_da.field("sync_distance"))]),
        "The sync distance gauge must hold the last reported value"
    );

    Ok(())
}

/// Compares sample counts per series exactly and sums up to the telegraf truncation.
fn assert_histograms_match(
    capture: &TelegrafCapture,
    measurement: &str,
    histogram: &str,
    unit_secs: f64,
    samples: impl Fn(&Point) -> Vec<(Labels, f64)>,
) {
    let mut expected = BTreeMap::<Labels, (u64, f64)>::new();
    for (labels, value) in capture.points(measurement).iter().flat_map(samples) {
        let (count, sum) = expected.entry(labels).or_default();
        *count += 1;
        *sum += value * unit_secs;
    }
    assert!(
        !expected.is_empty(),
        "The test traffic produced no {measurement} points"
    );
    let actual = prometheus_histograms(histogram);

    let counts = |series: &BTreeMap<Labels, (u64, f64)>| {
        series
            .iter()
            .map(|(labels, (count, _))| (labels.clone(), *count))
            .collect::<BTreeMap<_, _>>()
    };
    assert_eq!(
        counts(&actual),
        counts(&expected),
        "{histogram} must have one sample per {measurement} point in each series"
    );
    for (labels, (count, telegraf_sum)) in &expected {
        let prometheus_sum = actual[labels].1;
        // Telegraf truncates each sample to whole units, Prometheus keeps nanoseconds.
        let lag = prometheus_sum - telegraf_sum;
        assert!(
            (-1e-9..=*count as f64 * unit_secs + 1e-9).contains(&lag),
            "{histogram}{labels:?}: sum {prometheus_sum} s vs {telegraf_sum} s from {measurement}"
        );
    }
}

/// One sample per stage present on the point, read from field `stage` or `{stage}_us`.
fn stage_samples(point: &Point, tags: &[&str], stages: &[&str]) -> Vec<(Labels, f64)> {
    stages
        .iter()
        .filter_map(|stage| {
            let field = [stage.to_string(), format!("{stage}_us")]
                .into_iter()
                .find(|field| point.fields.contains_key(field))?;
            let mut labels = tag_labels(point, tags);
            labels.insert("stage".to_string(), stage.to_string());
            Some((labels, point.field(&field)))
        })
        .collect()
}

fn tag_labels(point: &Point, tags: &[&str]) -> Labels {
    tags.iter()
        .map(|tag| (tag.to_string(), point.tags[*tag].clone()))
        .collect()
}

fn sum_field(points: &[Point], field: &str) -> f64 {
    points.iter().map(|p| p.field(field)).sum()
}

fn sums_by(
    points: &[Point],
    values: impl Fn(&Point) -> Vec<(Labels, f64)>,
) -> BTreeMap<Labels, f64> {
    let mut sums = BTreeMap::new();
    for (labels, value) in points.iter().flat_map(values) {
        *sums.entry(labels).or_default() += value;
    }
    sums
}
