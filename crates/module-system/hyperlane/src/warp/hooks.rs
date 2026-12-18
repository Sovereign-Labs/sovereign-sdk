use super::metrics::{RateLimiterCapacityMetrics, RateLimiterDirection};
use super::Warp;
use sov_modules_api::prelude::UnwrapInfallible as _;
use sov_modules_api::{BlockHooks, Spec, StateCheckpoint, VersionReader as _};

impl<S: Spec> BlockHooks for Warp<S> {
    type Spec = S;

    fn end_rollup_block_hook(&mut self, state: &mut StateCheckpoint<Self::Spec>) {
        self.emit_rate_limiter_metrics(state);
    }
}

impl<S: Spec> Warp<S> {
    fn emit_rate_limiter_metrics(&self, state: &mut StateCheckpoint<S>) {
        let monitored_routes = self.get_monitored_routes();
        let visible_slot = state.current_visible_slot_number();

        for monitored_route in monitored_routes {
            let Some(route) = self
                .warp_routes
                .get(&monitored_route.id, state)
                .unwrap_infallible()
            else {
                tracing::debug!(
                    route_id = %monitored_route.id,
                    route_name = %monitored_route.name,
                    "Monitored warp route not found; skipping rate limiter metrics",
                );
                continue;
            };

            for (direction, limiter) in [
                (RateLimiterDirection::Inbound, &route.inbound_rate_limiter),
                (RateLimiterDirection::Outbound, &route.outbound_rate_limiter),
            ] {
                RateLimiterCapacityMetrics {
                    max_capacity: limiter.max_limit(),
                    current_capacity: limiter.current_limit_with_replenishment(visible_slot),
                    replenishment_per_slot: limiter.limit_replenishment_per_slot(),
                    direction,
                    route_id: monitored_route.id,
                    route_name: monitored_route.name.clone(),
                    decimals: route.token_source.local_decimals(),
                }
                .submit(&route.enrolled_destinations);
            }
        }
    }
}
