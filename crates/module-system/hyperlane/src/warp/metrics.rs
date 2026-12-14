use sov_modules_api::Amount;
use std::io::Write;

use super::WarpRouteId;

/// Direction of the rate limiter (inbound or outbound).
#[derive(Debug, Clone, Copy)]
pub enum RateLimiterDirection {
    /// Inbound transfers (receiving from remote chains).
    Inbound,
    /// Outbound transfers (sending to remote chains).
    Outbound,
}

impl std::fmt::Display for RateLimiterDirection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RateLimiterDirection::Inbound => write!(f, "inbound"),
            RateLimiterDirection::Outbound => write!(f, "outbound"),
        }
    }
}

/// Core capacity metrics for a rate limiter.
#[derive(Debug)]
pub struct RateLimiterCapacityMetrics {
    /// The maximum capacity of tokens that can be transferred.
    pub max_capacity: Amount,
    /// Current available tokens that can be transferred.
    pub current_capacity: Amount,
    /// The rate at which the capacity is replenished per slot.
    pub replenishment_per_slot: Amount,
    /// Direction of the rate limiter (inbound or outbound).
    pub direction: RateLimiterDirection,
    /// The route ID for tagging specific routes.
    pub route_id: WarpRouteId,
    /// The remote domain for tagging specific destinations.
    pub remote_domain: u32,
    /// Operator-supplied human-readable name of the route.
    pub route_name: String,
    /// Decimals of the route's local token, used to scale the raw capacities.
    pub decimals: u8,
}

impl sov_metrics::Metric for RateLimiterCapacityMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_hyperlane_rate_limiter_capacity"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        // measurement name & tags
        write!(
            buffer,
            "{},direction={},route_id={},remote_domain={},route_name={}",
            self.measurement_name(),
            self.direction,
            self.route_id,
            self.remote_domain,
            sov_metrics::safe_telegraf_string(&self.route_name),
        )?;

        // fields
        write!(
            buffer,
            " max_capacity={},current_capacity={},replenishment_per_slot={}",
            scale(self.max_capacity, self.decimals),
            scale(self.current_capacity, self.decimals),
            scale(self.replenishment_per_slot, self.decimals),
        )?;

        Ok(())
    }

    // Routes and destinations come from the operator's monitoring config, so the labels are bounded.
    fn track_in_prometheus(&self) {
        static CAPACITY: std::sync::LazyLock<[sov_metrics::prometheus::GaugeVec; 3]> =
            std::sync::LazyLock::new(|| {
                [
                    (
                        "max_capacity",
                        "Maximum tokens the rate limiter lets through",
                    ),
                    (
                        "current_capacity",
                        "Tokens the rate limiter currently lets through",
                    ),
                    (
                        "replenishment_per_slot",
                        "Tokens added to the rate limiter's capacity per slot",
                    ),
                ]
                .map(|(field, help)| {
                    sov_metrics::prometheus::register_gauge_vec!(
                        format!("sov_hyperlane_rate_limiter_capacity_{field}"),
                        help,
                        &["direction", "route_id", "remote_domain", "route_name"]
                    )
                    .unwrap()
                })
            });
        let labels = [
            self.direction.to_string(),
            self.route_id.to_string(),
            self.remote_domain.to_string(),
            self.route_name.clone(),
        ];
        for (gauge, amount) in CAPACITY.iter().zip([
            self.max_capacity,
            self.current_capacity,
            self.replenishment_per_slot,
        ]) {
            gauge
                .with_label_values(&labels)
                .set(scale(amount, self.decimals));
        }
    }
}

/// Scales a raw token amount to whole-token units using the token's decimals
/// (e.g. `742500000` with 6 decimals -> `742.5`). Lossy for amounts beyond
/// f64's precision, which is acceptable for a metric gauge.
#[allow(
    clippy::float_arithmetic,
    reason = "lossy scaling is fine for a metric gauge"
)]
fn scale(amount: Amount, decimals: u8) -> f64 {
    amount.0 as f64 / 10f64.powi(i32::from(decimals))
}

#[cfg(test)]
mod tests {
    use sov_metrics::Metric as _;

    use super::*;

    fn sample(route_name: &str, decimals: u8) -> RateLimiterCapacityMetrics {
        RateLimiterCapacityMetrics {
            max_capacity: Amount(1_000_000_000),
            current_capacity: Amount(742_500_000),
            replenishment_per_slot: Amount(11_500),
            direction: RateLimiterDirection::Inbound,
            route_id: WarpRouteId::from([0xab; 32]),
            remote_domain: 0x1234,
            route_name: route_name.to_string(),
            decimals,
        }
    }

    fn serialize(metrics: &RateLimiterCapacityMetrics) -> String {
        let mut buffer = Vec::new();
        metrics.serialize_for_telegraf(&mut buffer).unwrap();
        String::from_utf8(buffer).unwrap()
    }

    #[test]
    fn scales_raw_amounts_by_token_decimals() {
        let line = serialize(&sample("USDC", 6));

        assert!(
            line.contains("max_capacity=1000,current_capacity=742.5,replenishment_per_slot=0.0115"),
            "amounts should be scaled to whole tokens: {line}"
        );
    }

    #[test]
    fn escapes_route_name_tag() {
        let line = serialize(&sample("USDC eth,v2", 0));

        assert!(
            line.contains(r"route_name=USDC\ eth\,v2"),
            "spaces and commas in tag values must be escaped: {line}"
        );
    }

    #[test]
    fn capacity_is_tracked_per_route_and_direction() {
        sample("USDC", 6).track_in_prometheus();

        let exposition = sov_metrics::prometheus::TextEncoder::new()
            .encode_to_string(&sov_metrics::prometheus::gather())
            .unwrap();
        let samples: Vec<_> = exposition
            .lines()
            .filter(|line| {
                line.starts_with("sov_hyperlane_rate_limiter_capacity_current_capacity{")
            })
            .collect();
        assert_eq!(
            samples,
            [format!(
                r#"sov_hyperlane_rate_limiter_capacity_current_capacity{{direction="inbound",remote_domain="4660",route_id="{}",route_name="USDC"}} 742.5"#,
                WarpRouteId::from([0xab; 32])
            )]
        );
    }
}
