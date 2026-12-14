use sov_modules_api::ExecutionContext;
use sov_rollup_interface::common::SlotNumber;

use crate::capabilities::ProcessProofError;

#[derive(Debug, Clone, Copy)]
pub(crate) enum AdminUpgradeMetricReason {
    Recorded,
    StaleAdminUpgrade,
    InvalidAdminUpgradeVkeyHash,
    ProverPenalized,
}

#[derive(Debug, Clone, Copy)]
enum AdminUpgradeMetricStatus {
    Success,
    Failed,
}

pub(crate) fn track_latest_verified_proof(
    final_slot_number: SlotNumber,
    execution_context: ExecutionContext,
) {
    implementation::track_latest_verified_proof(final_slot_number, execution_context);
}

pub(crate) fn track_rejected_proof(execution_context: ExecutionContext, error: &ProcessProofError) {
    implementation::track_rejected_proof(execution_context, error);
}

pub(crate) fn track_admin_upgrade_success(slot: SlotNumber, execution_context: ExecutionContext) {
    implementation::track_admin_upgrade(
        slot,
        execution_context,
        AdminUpgradeMetricStatus::Success,
        AdminUpgradeMetricReason::Recorded,
    );
}

pub(crate) fn track_admin_upgrade_failure(
    slot: SlotNumber,
    execution_context: ExecutionContext,
    reason: AdminUpgradeMetricReason,
) {
    implementation::track_admin_upgrade(
        slot,
        execution_context,
        AdminUpgradeMetricStatus::Failed,
        reason,
    );
}

#[cfg(feature = "native")]
mod implementation {
    use std::io::Write;

    use sov_metrics::Metric;
    use sov_modules_api::ExecutionContext;
    use sov_rollup_interface::common::SlotNumber;

    use super::{AdminUpgradeMetricReason, AdminUpgradeMetricStatus};
    use crate::capabilities::ProcessProofError;

    #[derive(Debug)]
    struct LatestVerifiedProofMetric {
        final_slot_number: u64,
        execution_context: &'static str,
    }

    impl Metric for LatestVerifiedProofMetric {
        fn measurement_name(&self) -> &'static str {
            "sov_prover_incentives_latest_verified_proof"
        }

        fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
            write!(
                buffer,
                "{},context={} final_slot_number={}",
                self.measurement_name(),
                self.execution_context,
                self.final_slot_number
            )
        }

        fn track_in_prometheus(&self) {
            static FINAL_SLOT: std::sync::LazyLock<sov_metrics::prometheus::IntGaugeVec> =
                std::sync::LazyLock::new(|| {
                    sov_metrics::prometheus::register_int_gauge_vec!(
                        "sov_prover_incentives_latest_verified_proof_final_slot_number",
                        "Final slot of the latest verified proof",
                        &["context"]
                    )
                    .unwrap()
                });
            FINAL_SLOT
                .with_label_values(&[self.execution_context])
                .set(self.final_slot_number as i64);
        }
    }

    #[derive(Debug)]
    struct RejectedProofMetric {
        execution_context: &'static str,
        reason: &'static str,
    }

    impl Metric for RejectedProofMetric {
        fn measurement_name(&self) -> &'static str {
            "sov_prover_incentives_rejected_proof"
        }

        fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
            write!(
                buffer,
                "{},context={},reason={} count=1i",
                self.measurement_name(),
                self.execution_context,
                self.reason,
            )
        }

        fn track_in_prometheus(&self) {
            static REJECTED: std::sync::LazyLock<sov_metrics::prometheus::IntCounterVec> =
                std::sync::LazyLock::new(|| {
                    sov_metrics::prometheus::register_int_counter_vec!(
                        "sov_prover_incentives_rejected_proof_total",
                        "Proofs rejected by the prover incentives module",
                        &["context", "reason"]
                    )
                    .unwrap()
                });
            REJECTED
                .with_label_values(&[self.execution_context, self.reason])
                .inc();
        }
    }

    #[cfg(test)]
    mod prometheus_tests {
        use sov_metrics::Metric;

        #[test]
        fn rejected_proof_is_counted_by_reason() {
            super::RejectedProofMetric {
                execution_context: "Node",
                reason: "InvalidProof",
            }
            .track_in_prometheus();

            let exposition = sov_metrics::prometheus::TextEncoder::new()
                .encode_to_string(&sov_metrics::prometheus::gather())
                .unwrap();
            let mut samples: Vec<_> = exposition
                .lines()
                .filter(|line| line.starts_with("sov_prover_incentives_rejected_proof_total{"))
                .collect();
            samples.sort_unstable();
            assert_eq!(
                samples,
                [
                    r#"sov_prover_incentives_rejected_proof_total{context="Node",reason="InvalidProof"} 1"#,
                ]
            );
        }
    }

    #[derive(Debug)]
    struct AdminUpgradeMetric {
        execution_context: &'static str,
        status: AdminUpgradeMetricStatus,
        reason: AdminUpgradeMetricReason,
        slot: u64,
    }

    impl Metric for AdminUpgradeMetric {
        fn measurement_name(&self) -> &'static str {
            "sov_prover_incentives_admin_upgrade"
        }

        fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
            write!(
                buffer,
                "{},context={},status={},reason={} count=1i,slot={}i",
                self.measurement_name(),
                self.execution_context,
                self.status.as_str(),
                self.reason.as_str(),
                self.slot,
            )
        }

        fn track_in_prometheus(&self) {
            static UPGRADES: std::sync::LazyLock<sov_metrics::prometheus::IntCounterVec> =
                std::sync::LazyLock::new(|| {
                    sov_metrics::prometheus::register_int_counter_vec!(
                        "sov_prover_incentives_admin_upgrade_total",
                        "Admin upgrade attempts in the prover incentives module",
                        &["context", "status", "reason"]
                    )
                    .unwrap()
                });
            static SLOT: std::sync::LazyLock<sov_metrics::prometheus::IntGaugeVec> =
                std::sync::LazyLock::new(|| {
                    sov_metrics::prometheus::register_int_gauge_vec!(
                        "sov_prover_incentives_admin_upgrade_slot",
                        "Slot of the latest admin upgrade attempt",
                        &["context"]
                    )
                    .unwrap()
                });
            UPGRADES
                .with_label_values(&[
                    self.execution_context,
                    self.status.as_str(),
                    self.reason.as_str(),
                ])
                .inc();
            SLOT.with_label_values(&[self.execution_context])
                .set(self.slot as i64);
        }
    }

    pub(super) fn track_latest_verified_proof(
        final_slot_number: SlotNumber,
        execution_context: ExecutionContext,
    ) {
        sov_metrics::track_metrics(|tracker| {
            tracker.submit(LatestVerifiedProofMetric {
                final_slot_number: final_slot_number.get(),
                execution_context: execution_context.str(),
            });
        });
    }

    pub(super) fn track_rejected_proof(
        execution_context: ExecutionContext,
        error: &ProcessProofError,
    ) {
        sov_metrics::track_metrics(|tracker| {
            tracker.submit(RejectedProofMetric {
                execution_context: execution_context.str(),
                reason: rejected_proof_reason(error),
            });
        });
    }

    pub(super) fn track_admin_upgrade(
        slot: SlotNumber,
        execution_context: ExecutionContext,
        status: AdminUpgradeMetricStatus,
        reason: AdminUpgradeMetricReason,
    ) {
        sov_metrics::track_metrics(|tracker| {
            tracker.submit(AdminUpgradeMetric {
                execution_context: execution_context.str(),
                status,
                reason,
                slot: slot.get(),
            });
        });
    }

    impl AdminUpgradeMetricStatus {
        fn as_str(&self) -> &'static str {
            match self {
                Self::Success => "success",
                Self::Failed => "failed",
            }
        }
    }

    impl AdminUpgradeMetricReason {
        fn as_str(&self) -> &'static str {
            match self {
                Self::Recorded => "recorded",
                Self::StaleAdminUpgrade => "stale",
                Self::InvalidAdminUpgradeVkeyHash => "bad_vkey",
                Self::ProverPenalized => "penalized",
            }
        }
    }

    fn rejected_proof_reason(error: &ProcessProofError) -> &'static str {
        match error {
            ProcessProofError::TransferFailure(_) => "transfer",
            ProcessProofError::ProverSlashedNoRevert(_) => "slashed",
            ProcessProofError::ProverPenalizedNoRevert(_) => "penalized",
            ProcessProofError::ProverNotBonded => "unbonded",
            ProcessProofError::BondNotHighEnough => "low_bond",
            ProcessProofError::StateAccessorError(_) => "state",
            ProcessProofError::InvalidOperatingMode => "bad_mode",
            ProcessProofError::ProofPrecedesLatestAdminUpgrade { .. } => "stale_proof",
        }
    }
}

#[cfg(not(feature = "native"))]
mod implementation {
    use sov_modules_api::ExecutionContext;
    use sov_rollup_interface::common::SlotNumber;

    use super::{AdminUpgradeMetricReason, AdminUpgradeMetricStatus};
    use crate::capabilities::ProcessProofError;

    pub(super) fn track_latest_verified_proof(
        final_slot_number: SlotNumber,
        execution_context: ExecutionContext,
    ) {
        let _ = (final_slot_number, execution_context);
    }

    pub(super) fn track_rejected_proof(
        execution_context: ExecutionContext,
        error: &ProcessProofError,
    ) {
        let _ = (execution_context, error);
    }

    pub(super) fn track_admin_upgrade(
        slot: SlotNumber,
        execution_context: ExecutionContext,
        status: AdminUpgradeMetricStatus,
        reason: AdminUpgradeMetricReason,
    ) {
        let _ = (slot, execution_context, status, reason);
    }
}
