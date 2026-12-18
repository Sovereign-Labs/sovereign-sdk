//! SP1-specific telemetry emitted from the host.

use std::io::Write;

use sov_metrics::{Metric, ZkCircuit};
use sp1_sdk::blocking::NetworkProver;
use sp1_sdk::network::B256;

/// Cycles and PGUs reported by the Succinct prover network for one fulfilled
/// proof request. Both values are optional because the network only populates
/// them once the request reaches the EXECUTED state — if we ever observe a
/// fulfilled request without them, we still want the (empty) datapoint so the
/// dashboard surfaces the gap.
#[derive(Debug)]
pub(crate) struct Sp1ProvingMetric {
    pub circuit: ZkCircuit,
    pub cycles: Option<u64>,
    pub gas_used: Option<u64>,
}

impl Metric for Sp1ProvingMetric {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_sp1_proving"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{},circuit={:?} cycles={},gas_used={}",
            self.measurement_name(),
            self.circuit,
            self.cycles.unwrap_or(0),
            self.gas_used.unwrap_or(0),
        )
    }

    fn track_in_prometheus(&self) {
        static COUNTERS: std::sync::LazyLock<[sov_metrics::prometheus::IntCounterVec; 3]> =
            std::sync::LazyLock::new(|| {
                [
                    ("proofs", "Proofs fulfilled by the Succinct prover network"),
                    (
                        "cycles",
                        "Cycles the prover network reported for fulfilled proofs",
                    ),
                    (
                        "gas_used",
                        "PGUs the prover network reported for fulfilled proofs",
                    ),
                ]
                .map(|(field, help)| {
                    sov_metrics::prometheus::register_int_counter_vec!(
                        format!("sov_rollup_sp1_proving_{field}_total"),
                        help,
                        &["circuit"]
                    )
                    .unwrap()
                })
            });
        let circuit = [match self.circuit {
            ZkCircuit::Inner => "Inner",
            ZkCircuit::Outer => "Outer",
        }];
        COUNTERS[0].with_label_values(&circuit).inc();
        COUNTERS[1]
            .with_label_values(&circuit)
            .inc_by(self.cycles.unwrap_or(0));
        COUNTERS[2]
            .with_label_values(&circuit)
            .inc_by(self.gas_used.unwrap_or(0));
    }
}

/// Best-effort: fetch the canonical cycles + PGUs the network recorded for
/// `request_id` and submit a [`Sp1ProvingMetric`].
///
/// Telemetry must never fail proving. Any error or missing-details response is
/// silently dropped — the occasional missing datapoint is acceptable.
pub(crate) fn submit_proving_metric(network: &NetworkProver, request_id: B256, circuit: ZkCircuit) {
    // Best-effort metric: drop on RPC failure or missing details.
    let Ok(Some(req)) = network.get_proof_request(request_id) else {
        return;
    };

    sov_metrics::track_metrics(|tracker| {
        tracker.submit(Sp1ProvingMetric {
            circuit,
            cycles: req.cycles,
            gas_used: req.gas_used,
        });
    });
}

#[cfg(test)]
mod prometheus_tests {
    use sov_metrics::Metric;

    #[test]
    fn fulfilled_proof_is_counted_by_circuit() {
        super::Sp1ProvingMetric {
            circuit: sov_metrics::ZkCircuit::Outer,
            cycles: Some(0x1234),
            gas_used: None,
        }
        .track_in_prometheus();

        let exposition = sov_metrics::prometheus::TextEncoder::new()
            .encode_to_string(&sov_metrics::prometheus::gather())
            .unwrap();
        let mut samples: Vec<_> = exposition
            .lines()
            .filter(|line| line.starts_with("sov_rollup_sp1_proving_"))
            .collect();
        samples.sort_unstable();
        assert_eq!(
            samples,
            [
                r#"sov_rollup_sp1_proving_cycles_total{circuit="Outer"} 4660"#,
                r#"sov_rollup_sp1_proving_gas_used_total{circuit="Outer"} 0"#,
                r#"sov_rollup_sp1_proving_proofs_total{circuit="Outer"} 1"#,
            ]
        );
    }
}
