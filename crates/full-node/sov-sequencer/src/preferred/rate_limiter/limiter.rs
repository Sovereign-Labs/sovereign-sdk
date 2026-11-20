use crate::preferred::rate_limiter::resource::LimitExceeded;
use crate::preferred::rate_limiter::resource::Resource;
use crate::preferred::rate_limiter::{DEBT_TTL_MULTIPLIER, TTL_MULTIPLIER};
use mini_moka::sync::Cache;
use mini_moka::sync::ConcurrentCacheExt;
use sov_metrics::RateLimiterMetrics;
use sov_modules_api::Gas;
use sov_modules_api::GasArray;
use sov_modules_api::Spec;
use std::collections::HashMap;
use std::fmt::Debug;
use std::hash::Hash;
use std::time::Duration;
use std::time::Instant;

/// Configuration for the rate limiter.
#[derive(Debug, Clone)]
pub(crate) struct RateLimiterConfig<S: Spec> {
    pub(crate) max_allowed_resources: TotalResources<S::Gas>,
    pub(crate) refill_rate: RefillRatePerMillis<S::Gas>,
}

/// The amount of resources used by a request that needs to be rate-limited.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ResourceUsed<G: Gas> {
    pub(crate) inner: Resource<G>,
}

impl<G: Gas> ResourceUsed<G> {
    pub(crate) fn new(
        req_counter: u64,
        tx_size_in_bytes: usize,
        execution_time_micros: u64,
        gas_used: G,
    ) -> Self {
        Self {
            inner: Resource {
                milli_req_counter: req_counter * 1000,
                // This cast is safe because a single transaction can never use more than u64::MAX bytes.
                space_in_bytes: tx_size_in_bytes
                    .try_into()
                    .expect("Allowed transactions size overflows u64::MAX"),
                execution_time_micros,
                gas_used,
            },
        }
    }
}

/// [`RefillRatePerMillis`] determines how quickly used resources are refilled.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RefillRatePerMillis<G: Gas> {
    pub(crate) token_resource_per_ms: Resource<G>,
}

impl<G: Gas> RefillRatePerMillis<G> {
    /// The total amount refilled is calculated as token_resource_per_ms multiplied by the time elapsed since the last refill.
    fn mul_by_millis(&self, since_last_refill: u64) -> Resource<G> {
        self.token_resource_per_ms
            .saturating_mul_by_scalar(since_last_refill)
    }
}

/// The total resource usage for a given key (see [`Throttler`] bellow).
#[derive(Debug, Clone, Copy)]
pub(crate) struct TotalResources<G: Gas> {
    pub(crate) inner: Resource<G>,
}

impl<G: Gas> TotalResources<G> {
    fn zero() -> Self {
        Self {
            inner: Resource::zero(),
        }
    }

    #[must_use]
    fn combine(&self, used: &ResourceUsed<G>) -> Option<Self> {
        Some(Self {
            inner: self.inner.checked_add(&used.inner)?,
        })
    }

    #[must_use]
    fn refill_tokens(&self, how_much_to_refill: &Resource<G>) -> Self {
        // In [`Throttler`] we track the resources used by a given key.
        // Therefore, refilling means decreasing the amount of resources used.
        Self {
            inner: self.inner.saturating_sub(how_much_to_refill),
        }
    }

    fn allow(&self, max: &Self) -> Result<(), LimitExceeded<G>> {
        self.inner.err_if_exceeding(&max.inner)
    }
}

/// Tracks the resources consumed for a given key (for example, an IP address),
/// as well as the last time `total_resource_used` was refilled.
///
/// The Throttler grants permission for requests as long as `total_resource_used`
/// remains below `max_allowed_resources`. Once it exceeds that threshold,
/// the Throttler stops granting permissions until `total_resource_used` drops
/// back below `max_allowed_resources`.
///
/// This decrease happens due to a constant stream of resource tokens that
/// continuously reduce `total_resource_used`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Throttler<G: Gas> {
    total_resource_used: TotalResources<G>,
    last_refill: Instant,
}

impl<G: Gas> Throttler<G> {
    /// Checks whether a new request can be processed and frees resources for the throttler
    /// proportional to the amount of time that has passed since the last refill.
    fn allow_request_and_refill_resource_used(
        &self,
        now: Instant,
        max_allowed_resources: &TotalResources<G>,
        refill_rate: &RefillRatePerMillis<G>,
    ) -> Result<Self, LimitExceeded<G>> {
        let how_much_to_fill = {
            let since_last_refill = now
                .duration_since(self.last_refill)
                .as_millis()
                .try_into()
                .expect("The throttler has not been evicted from the RateLimiter for more than u64::MAX milliseconds. This is a bug");

            refill_rate.mul_by_millis(since_last_refill)
        };

        let total_resource_used_after_refill =
            self.total_resource_used.refill_tokens(&how_much_to_fill);
        total_resource_used_after_refill.allow(max_allowed_resources)?;

        Ok(Throttler {
            total_resource_used: total_resource_used_after_refill,
            last_refill: now,
        })
    }

    /// Increase the resource used by a given throttler.
    #[must_use]
    fn throttle<K: Debug>(&self, resource_used: ResourceUsed<G>, key: &K) -> Self {
        let used = match self.total_resource_used.combine(&resource_used) {
            Some(used) => used,
            None => {
                // On overflow, we issue an error, but we won't panic.
                tracing::error!(
                    "Throttler for {:?} overflowed: Initial total resource used {:?}, resource increase {:?}",
                    key,
                    self.total_resource_used,
                    resource_used
                );
                TotalResources {
                    inner: Resource::max(),
                }
            }
        };

        Self {
            total_resource_used: used,
            last_refill: self.last_refill,
        }
    }
}

/// This is an adaptation of the token bucket algorithm with the following differences:
///
/// 1. The resource being tracked is multidimensional, not just a simple request counter.
///    (This is abstracted behind the [`Resource`] struct.)
/// 2. A request’s resource usage is unknown until execution finishes.
///
/// Therefore, we provide two methods:
/// a) `allow` — checks at the beginning of a request whether the key has not yet exceeded
///    its allowed resource budget.
/// b) `update` — updates the resource usage after the request has completed.
///
/// Due to this separation, it is possible for a key to exceed its resource limit *after*
/// `update` is called. When this happens, subsequent calls to `allow` will reject new
/// requests for that key until enough time has passed for resources to drain below
/// the allowed threshold.
///
/// More details about `allow`:
///  - Determines how much time has passed since the last refill.
///  - Calculates  `tokens_to_refill = refill_rate * time_since_last_refill``.
///  - Each token decreases `total_resource_used`.
///  - If `total_resource_used` is below `max_allowed_total_resource_used`, the request is allowed.
///  
/// EXAMPLE: (All requests are for the same key (IP address)):
///
/// Suppose we are only interested in `execution_time_micros`.
///
/// MAX_TOTAL_ALLOWED_EXECUTION_TIME_MICROS = 10 micros  
/// REFILL_RATE = 2micros/ms
///
/// Request1 consumes  8 micros  
/// Request2 consumes 15 micros  
/// Request3 consumes  3 micros
///
/// After Request 1:
///   total_resource_used = 8 micros
///
/// TIME_PASSED = 1 ms  
/// Request2 arrives
///
/// allow:
///   total_resource_used = 8 micros - REFILL_RATE * TIME_PASSED | 6 micros  
///   6 micros <= MAX_TOTAL_ALLOWED_EXECUTION_TIME_MICROS → Request2 is allowed
///
/// After Request2:
/// update:
///   total_resource_used = 6 micros + 15 micros = 21 mmicros
///
/// TIME_PASSED_SINCE_REQ2 = 1 ms  
/// Request3 arrives
///
/// allow:
///   total_resource_used = 21 ms - REFILL_RATE * TIME_PASSED_SINCE_REQ2 | 19 micros  
///   19 micros > MAX_TOTAL_ALLOWED_EXECUTION_TIME_MICROS → Request3 is *not* allowed
///
/// TIME_PASSED_SINCE_REQ2 = 20 ms  
/// Request 3 arrives again
///
/// allow:
///   total_resource_used = 19 micros - REFILL_RATE * TIME_PASSED_SINCE_REQ2 | 0 micros  // using saturating_sub  
///   0 micros <= MAX_TOTAL_ALLOWED_EXECUTION_TIME_MICROS → Request 3 is allowed
///
/// After Request 3:
/// update:
///   total_resource_used = 3 micros
pub(crate) struct RateLimiter<K, S: Spec> {
    limiter_type: &'static str,
    /// Approximate cap on the number of keys in `data`. New keys are rejected once it is
    /// reached, but keys in `special_configs` are always admitted, so `data` can exceed it
    /// by up to `special_configs.len()` entries.
    max_nb_of_concurrent_users: u64,
    data: Cache<K, Throttler<S::Gas>>,
    /// Keys whose execution-time use is at or above the limit. Kept longer than `data`, so the
    /// debt of a slow transaction is not forgotten when the `data` entry expires.
    exec_debt: Cache<K, Throttler<S::Gas>>,
    default_config: RateLimiterConfig<S>,
    special_configs: HashMap<K, RateLimiterConfig<S>>,
    metric_counter: u64,
}

impl<K: Hash + Eq + Clone + Debug + Send + Sync + 'static, S: Spec> RateLimiter<K, S> {
    pub(crate) fn new(
        limiter_type: &'static str,
        max_nb_of_concurrent_users: u64,
        ttl: Duration,
        default_config: RateLimiterConfig<S>,
        special_configs: HashMap<K, RateLimiterConfig<S>>,
    ) -> Self {
        let data: Cache<K, Throttler<<S as Spec>::Gas>> =
            Cache::builder().time_to_live(ttl).build();
        let debt_ttl = ttl
            .checked_mul(DEBT_TTL_MULTIPLIER / TTL_MULTIPLIER)
            .expect("Rate limiter TTL overflow when debt TTL multiplier applied");
        let exec_debt = Cache::builder()
            .time_to_live(debt_ttl)
            .max_capacity(max_nb_of_concurrent_users)
            .build();

        Self {
            limiter_type,
            max_nb_of_concurrent_users,
            data,
            exec_debt,
            default_config,
            special_configs,
            metric_counter: 0,
        }
    }

    pub(crate) fn allow(
        &mut self,
        now: Instant,
        key: &K,
    ) -> Result<Throttler<S::Gas>, LimitExceeded<S::Gas>> {
        let entry_count = self.data.entry_count();
        let limiter_type = self.limiter_type;

        if self.metric_counter.is_multiple_of(500) {
            // We don’t need precise real-time values for this metric, so we emit it once every 500 events
            // to reduce pressure on the observability stack.
            sov_metrics::track_metrics(|tracker| {
                tracker.submit(RateLimiterMetrics {
                    count: entry_count,
                    limiter_type,
                });
            });
        }

        self.metric_counter += 1;

        let existing = self.data.get(key).or_else(|| self.exec_debt.get(key));

        // The cap only limits how many new users can enter the cache. Users already in the
        // cache and keys with a special config are never rejected by it; otherwise anyone
        // could lock out every user by filling the cache with throwaway keys.
        if existing.is_none()
            && entry_count >= self.max_nb_of_concurrent_users
            && !self.special_configs.contains_key(key)
        {
            // data.entry_count() returns only approximate number of entries in this cache.
            // Once we hit the limit we sync to get the exact number of entries.
            self.data.sync();
            let entry_count = self.data.entry_count();
            if entry_count >= self.max_nb_of_concurrent_users {
                return Err(LimitExceeded::TooManyConcurrentUsers {
                    nb_of_users: entry_count,
                    max_allowed: self.max_nb_of_concurrent_users,
                });
            }
        }

        let throttler = match existing {
            Some(throttler) => throttler,
            None => Throttler {
                total_resource_used: TotalResources::zero(),
                last_refill: now,
            },
        };

        let config = self.get_config(key);
        throttler.allow_request_and_refill_resource_used(
            now,
            &config.max_allowed_resources,
            &config.refill_rate,
        )
    }

    pub(crate) fn update(
        &mut self,
        key: K,
        throttler: Throttler<S::Gas>,
        resource_used: ResourceUsed<S::Gas>,
    ) -> Throttler<S::Gas> {
        let throttler = throttler.throttle(resource_used, &key);
        let max_execution_time = self
            .get_config(&key)
            .max_allowed_resources
            .inner
            .execution_time_micros;
        if throttler.total_resource_used.inner.execution_time_micros >= max_execution_time {
            self.exec_debt.insert(key.clone(), throttler);
        } else {
            self.exec_debt.invalidate(&key);
        }
        self.data.insert(key, throttler);
        throttler
    }

    /// Checks that `declared_gas` fits in the gas bucket of `key`, on top of the gas that
    /// `throttler` (returned by [`Self::allow`]) already uses. Nothing is charged.
    pub(crate) fn check_declared_gas(
        &self,
        key: &K,
        throttler: &Throttler<S::Gas>,
        declared_gas: S::Gas,
    ) -> Result<(), LimitExceeded<S::Gas>> {
        let max_allowed = self.get_config(key).max_allowed_resources.inner.gas_used;
        let total = throttler
            .total_resource_used
            .inner
            .gas_used
            .checked_combine(declared_gas);
        match total {
            Some(total) if total.dim_is_less_or_eq(max_allowed) => Ok(()),
            _ => Err(LimitExceeded::Gas {
                total_accumulated: total.unwrap_or_else(S::Gas::max),
                max_allowed,
            }),
        }
    }

    fn get_config(&self, k: &K) -> &RateLimiterConfig<S> {
        self.special_configs.get(k).unwrap_or(&self.default_config)
    }

    #[inline]
    pub(crate) fn contains_special_config(&self, k: &K) -> bool {
        self.special_configs.contains_key(k)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use sov_modules_api::Spec;
    use sov_test_utils::TestSpec;
    use std::thread::sleep;

    type Gas = <TestSpec as Spec>::Gas;

    const MAX_REQ_COUNT: u64 = 10_000;
    const MAX_SPACE_IN_BYTES: u64 = 100_0000;
    const MAX_EXECUTION_TIME_MICROS: u64 = 1_000_000;
    const TTL: Duration = Duration::from_millis(1_000_000);
    const MAX_NB_OF_CONCURRENT_USERS: u64 = 10_000;

    #[test]
    fn test_rate_limiter_happy_path() {
        let resource_used_per_run = small_resource_used_per_run();
        let max_allowed_resources = max_allowed_resources();
        let refill_rate = refill_rate();

        let config = RateLimiterConfig::<TestSpec> {
            max_allowed_resources,
            refill_rate,
        };

        let mut rollup_simulator = Simulator::new(
            MAX_NB_OF_CONCURRENT_USERS,
            TTL,
            config,
            resource_used_per_run,
            Default::default(),
        );

        let addr = <TestSpec as Spec>::Address::from([1; 28]);
        let now = Instant::now();

        // After a single run, the rate limiter charged resource_used_per_run.
        {
            rollup_simulator
                .run_and_assert_limits(now, &addr, rollup_simulator.resource_used_per_run)
                .unwrap();
        }

        // After two runs, the rate limiter charged 2*resource_used_per_run.
        {
            let expected_rate_limiter_usage = rollup_simulator.resource_used_per_run.mul(2);
            rollup_simulator
                .run_and_assert_limits(now, &addr, expected_rate_limiter_usage)
                .unwrap();
        }

        // After three runs and some time passed, the rate limiter charged 3 * resource_used_per_run-time - refill_rate * time.
        {
            let time_passed_ms = 15;
            let now = now
                .checked_add(Duration::from_millis(time_passed_ms))
                .unwrap();

            let expected_rate_limiter_usage = rollup_simulator
                .resource_used_per_run
                .mul(3)
                .refill(&rollup_simulator.resource_tokens_to_refill(time_passed_ms, addr));

            rollup_simulator
                .run_and_assert_limits(now, &addr, expected_rate_limiter_usage)
                .unwrap();
        }

        // New address has fresh rate limiter throttler.
        let addr_2 = <TestSpec as Spec>::Address::from([2; 28]);
        let now = Instant::now();
        {
            rollup_simulator
                .run_and_assert_limits(now, &addr_2, rollup_simulator.resource_used_per_run)
                .unwrap();
        }
    }

    #[test]
    fn test_rate_limiter_happy_path_special_address() {
        let resource_used_per_run = small_resource_used_per_run();
        let default_config = RateLimiterConfig::<TestSpec> {
            max_allowed_resources: TotalResources {
                inner: Resource {
                    milli_req_counter: resource_used_per_run.inner.milli_req_counter + 1,
                    space_in_bytes: resource_used_per_run.inner.space_in_bytes + 1,
                    execution_time_micros: resource_used_per_run.inner.execution_time_micros + 1,
                    gas_used: Gas::from([0, 0]),
                },
            },
            refill_rate: RefillRatePerMillis::zero(),
        };

        let addr = <TestSpec as Spec>::Address::from([1; 28]);
        let special_addr = <TestSpec as Spec>::Address::from([2; 28]);

        let special_keys = HashMap::from([(
            special_addr,
            RateLimiterConfig::<TestSpec> {
                max_allowed_resources: max_allowed_resources(),
                refill_rate: RefillRatePerMillis::zero(),
            },
        )]);

        let mut rollup_simulator = Simulator::new(
            MAX_NB_OF_CONCURRENT_USERS,
            TTL,
            default_config,
            resource_used_per_run,
            special_keys,
        );

        let now = Instant::now();

        // After a single run, the rate limiter charged resource_used_per_run.
        {
            rollup_simulator
                .run_and_assert_limits(now, &addr, rollup_simulator.resource_used_per_run)
                .unwrap();

            rollup_simulator
                .run_and_assert_limits(now, &special_addr, rollup_simulator.resource_used_per_run)
                .unwrap();

            let expected_rate_limiter_usage = rollup_simulator.resource_used_per_run.mul(2);
            rollup_simulator
                .run_and_assert_limits(now, &addr, expected_rate_limiter_usage)
                .unwrap();

            rollup_simulator
                .run_and_assert_limits(now, &special_addr, expected_rate_limiter_usage)
                .unwrap();
        }

        // After two runs, the standard addr is rate limited but special_addr has higher limits.
        {
            let expected_rate_limiter_usage = rollup_simulator.resource_used_per_run.mul(3);
            rollup_simulator
                .run_and_assert_limits(now, &addr, expected_rate_limiter_usage)
                .unwrap_err();

            rollup_simulator
                .run_and_assert_limits(now, &special_addr, expected_rate_limiter_usage)
                .unwrap();
        }
    }

    #[test]
    fn test_rate_limiter_resources_exhausted() {
        let resource_used_per_run = big_resource_used_per_run();
        let max_allowed_resources = max_allowed_resources();
        let refill_rate = refill_rate();

        let config = RateLimiterConfig::<TestSpec> {
            max_allowed_resources,
            refill_rate,
        };

        let mut rollup_simulator = Simulator::new(
            MAX_NB_OF_CONCURRENT_USERS,
            TTL,
            config,
            resource_used_per_run,
            Default::default(),
        );

        let addr = <TestSpec as Spec>::Address::from([1; 28]);
        let now = Instant::now();

        let mut run_number = 1;

        // Make multiple runs until the rate limiting is triggered.
        let err = loop {
            let expected_rate_limiter_usage =
                rollup_simulator.resource_used_per_run.mul(run_number);

            let res =
                rollup_simulator.run_and_assert_limits(now, &addr, expected_rate_limiter_usage);

            if let Err(err) = res {
                break err;
            }
            run_number += 1;
            // The test is configured to trigger the rate limiting in less than 10 runs.
            assert!(run_number < 10, "Unable to exhaust the rate limiter");
        };

        // Rate limiting has been triggered.
        assert!(matches!(err, LimitExceeded::RequestCount { .. }));

        // Simulate a time pass of 3 ms. This will drain the total resources used in the rate limiter, but not enough to allow a new request.
        {
            let time_passed_ms = 3;
            let now = now
                .checked_add(Duration::from_millis(time_passed_ms))
                .unwrap();

            let expected_rate_limiter_usage = rollup_simulator
                .resource_used_per_run
                .mul(run_number)
                .refill(&rollup_simulator.resource_tokens_to_refill(time_passed_ms, addr));

            let err = rollup_simulator
                .run_and_assert_limits(now, &addr, expected_rate_limiter_usage)
                .unwrap_err();

            assert!(matches!(err, LimitExceeded::RequestCount { .. }));
        }

        // Simulate a time pass of 20 ms. This is enough to allow a new request.
        {
            let time_passed_ms = 20;
            let now = now
                .checked_add(Duration::from_millis(time_passed_ms))
                .unwrap();

            let expected_rate_limiter_usage = rollup_simulator
                .resource_used_per_run
                .mul(run_number)
                .refill(&rollup_simulator.resource_tokens_to_refill(time_passed_ms, addr));

            let res =
                rollup_simulator.run_and_assert_limits(now, &addr, expected_rate_limiter_usage);

            assert!(res.is_ok());
        }
    }

    #[test]
    fn test_rate_limiter_ttl() {
        let resource_used_per_run = big_resource_used_per_run();
        let max_allowed_resources = max_allowed_resources();
        let refill_rate = refill_rate();

        let config = RateLimiterConfig::<TestSpec> {
            max_allowed_resources,
            refill_rate,
        };

        let mut rollup_simulator = Simulator::new(
            MAX_NB_OF_CONCURRENT_USERS,
            Duration::from_millis(2),
            config,
            resource_used_per_run,
            Default::default(),
        );

        let addr = <TestSpec as Spec>::Address::from([1; 28]);
        let now = Instant::now();

        rollup_simulator
            .run_and_assert_limits(now, &addr, rollup_simulator.resource_used_per_run)
            .unwrap();

        // We configured the rate limiter with `ttl_in_millis = 2`. After 5 ms, the entry should be evicted.
        // Unfortunately, we cannot test this without using `sleep`.
        sleep(Duration::from_millis(5));

        let throttler = rollup_simulator.rate_limiter.data.get(&addr);
        assert!(throttler.is_none());
    }

    #[test]
    fn test_rate_limiter_max_concurrent_users() {
        let resource_used_per_run = big_resource_used_per_run();
        let max_allowed_resources = max_allowed_resources();
        let refill_rate = refill_rate();

        let config = RateLimiterConfig::<TestSpec> {
            max_allowed_resources,
            refill_rate,
        };

        let max_nb_of_concurrent_users = 5;
        let ttl_in_millis = 50;

        let mut rollup_simulator = Simulator::new(
            max_nb_of_concurrent_users,
            std::time::Duration::from_millis(2),
            config,
            resource_used_per_run,
            Default::default(),
        );

        // Attempt to insert 20 entries into the rate limiter.
        for i in 0..20 {
            let addr = <TestSpec as Spec>::Address::from([i; 28]);
            let now = Instant::now();

            let res = rollup_simulator.run_and_assert_limits(
                now,
                &addr,
                rollup_simulator.resource_used_per_run,
            );

            // mini-mocka does not track the exact number of entries. After about five entries, we should encounter a rate limiter error.
            if let Err(err) = res {
                if matches!(err, LimitExceeded::TooManyConcurrentUsers { .. }) {
                    // Wait for some entries to expire. At this point, we should be able to insert another entry.
                    sleep(Duration::from_millis(5 * ttl_in_millis));
                    rollup_simulator
                        .run_and_assert_limits(now, &addr, rollup_simulator.resource_used_per_run)
                        .unwrap();

                    return;
                }
            }
        }

        panic!(
            "Test failed: The rate limiter did not apply the max_nb_of_concurrent_users parameter."
        );
    }

    /// Builds a simulator whose user cache is full of `max_nb_of_concurrent_users` addresses
    /// (`[0; 28]`, `[1; 28]`, ...), and checks that a new address is rejected.
    fn full_simulator(
        max_nb_of_concurrent_users: u8,
        special_configs: HashMap<<TestSpec as Spec>::Address, RateLimiterConfig<TestSpec>>,
        now: Instant,
    ) -> Simulator {
        let config = RateLimiterConfig::<TestSpec> {
            max_allowed_resources: max_allowed_resources(),
            refill_rate: refill_rate(),
        };
        let mut simulator = Simulator::new(
            max_nb_of_concurrent_users.into(),
            TTL,
            config,
            small_resource_used_per_run(),
            special_configs,
        );
        for i in 0..max_nb_of_concurrent_users {
            let addr = <TestSpec as Spec>::Address::from([i; 28]);
            simulator
                .run_and_assert_limits(now, &addr, simulator.resource_used_per_run)
                .unwrap();
        }
        simulator.rate_limiter.data.sync();

        let new_addr = <TestSpec as Spec>::Address::from([u8::MAX; 28]);
        assert_eq!(
            simulator.rate_limiter.allow(now, &new_addr).unwrap_err(),
            LimitExceeded::TooManyConcurrentUsers {
                nb_of_users: max_nb_of_concurrent_users.into(),
                max_allowed: max_nb_of_concurrent_users.into(),
            },
            "A new user should be rejected once the cache is full"
        );
        simulator
    }

    #[test]
    fn test_rate_limiter_full_cache_allows_existing_user() {
        let now = Instant::now();
        let mut simulator = full_simulator(5, Default::default(), now);

        let existing_addr = <TestSpec as Spec>::Address::from([0; 28]);
        simulator
            .run_and_assert_limits(now, &existing_addr, simulator.resource_used_per_run.mul(2))
            .unwrap();
    }

    #[test]
    fn test_rate_limiter_full_cache_allows_special_config_user() {
        let now = Instant::now();
        let special_addr = <TestSpec as Spec>::Address::from([100; 28]);
        let special_configs = HashMap::from([(
            special_addr,
            RateLimiterConfig::<TestSpec> {
                max_allowed_resources: max_allowed_resources(),
                refill_rate: refill_rate(),
            },
        )]);
        let mut simulator = full_simulator(5, special_configs, now);

        simulator
            .run_and_assert_limits(now, &special_addr, simulator.resource_used_per_run)
            .unwrap();
    }

    const GAS_BUCKET: u64 = 0x1234_5678;

    /// A limiter for one address with a gas bucket of `GAS_BUCKET` in each dimension.
    fn gas_limiter(
        refill_rate: RefillRatePerMillis<Gas>,
    ) -> RateLimiter<<TestSpec as Spec>::Address, TestSpec> {
        let config = RateLimiterConfig::<TestSpec> {
            max_allowed_resources: TotalResources {
                inner: Resource {
                    gas_used: Gas::from([GAS_BUCKET, GAS_BUCKET]),
                    ..max_allowed_resources().inner
                },
            },
            refill_rate,
        };
        RateLimiter::new(
            "by_addr",
            MAX_NB_OF_CONCURRENT_USERS,
            TTL,
            config,
            Default::default(),
        )
    }

    fn gas_used(gas: [u64; 2]) -> ResourceUsed<Gas> {
        ResourceUsed {
            inner: Resource {
                gas_used: Gas::from(gas),
                ..Resource::zero()
            },
        }
    }

    fn execution_time_used(execution_time_micros: u64) -> ResourceUsed<Gas> {
        ResourceUsed {
            inner: Resource {
                execution_time_micros,
                ..Resource::zero()
            },
        }
    }

    /// Returns the result of `check_declared_gas` for an address that already used `used` gas.
    fn check_declared_gas_after_use(
        used: [u64; 2],
        declared: [u64; 2],
    ) -> Result<(), LimitExceeded<Gas>> {
        let mut limiter = gas_limiter(RefillRatePerMillis::zero());
        let addr = <TestSpec as Spec>::Address::from([1; 28]);
        let now = Instant::now();

        let throttler = limiter.allow(now, &addr).unwrap();
        limiter.update(addr, throttler, gas_used(used));

        let throttler = limiter.allow(now, &addr).unwrap();
        limiter.check_declared_gas(&addr, &throttler, Gas::from(declared))
    }

    #[test]
    fn declared_gas_above_bucket_is_refused_for_new_key() {
        let mut limiter = gas_limiter(RefillRatePerMillis::zero());
        let addr = <TestSpec as Spec>::Address::from([1; 28]);
        let throttler = limiter.allow(Instant::now(), &addr).unwrap();

        let declared = Gas::from([GAS_BUCKET + 1, GAS_BUCKET + 1]);
        assert_eq!(
            limiter.check_declared_gas(&addr, &throttler, declared),
            Err(LimitExceeded::Gas {
                total_accumulated: declared,
                max_allowed: Gas::from([GAS_BUCKET, GAS_BUCKET]),
            })
        );
    }

    #[test]
    fn declared_gas_is_added_to_gas_already_used() {
        assert_eq!(
            check_declared_gas_after_use([0x1000_0000; 2], [0x0300_0000; 2]),
            Err(LimitExceeded::Gas {
                total_accumulated: Gas::from([0x1300_0000; 2]),
                max_allowed: Gas::from([GAS_BUCKET, GAS_BUCKET]),
            }),
            "The declared gas must be checked on top of the gas the key already used"
        );
    }

    #[test]
    fn declared_gas_equal_to_remaining_bucket_is_admitted() {
        assert_eq!(
            check_declared_gas_after_use([0x1000_0000; 2], [0x0234_5678; 2]),
            Ok(())
        );
    }

    #[test]
    fn declared_gas_overflow_is_refused() {
        assert_eq!(
            check_declared_gas_after_use([0x1000; 2], [u64::MAX; 2]),
            Err(LimitExceeded::Gas {
                total_accumulated: Gas::from([u64::MAX; 2]),
                max_allowed: Gas::from([GAS_BUCKET, GAS_BUCKET]),
            })
        );
    }

    #[test]
    fn declared_gas_above_bucket_in_one_dimension_is_refused() {
        assert_eq!(
            check_declared_gas_after_use([0; 2], [0x0000_0400, GAS_BUCKET + 1]),
            Err(LimitExceeded::Gas {
                total_accumulated: Gas::from([0x0000_0400, GAS_BUCKET + 1]),
                max_allowed: Gas::from([GAS_BUCKET, GAS_BUCKET]),
            })
        );
    }

    #[test]
    fn execution_time_debt_survives_data_cache_expiry() {
        let mut limiter = gas_limiter(RefillRatePerMillis::zero());
        let addr = <TestSpec as Spec>::Address::from([1; 28]);
        let now = Instant::now();

        let throttler = limiter.allow(now, &addr).unwrap();
        limiter.update(
            addr,
            throttler,
            execution_time_used(3 * MAX_EXECUTION_TIME_MICROS),
        );
        // Simulates the expiry of the short-TTL entry.
        limiter.data.invalidate(&addr);

        assert_eq!(
            limiter.allow(now, &addr).unwrap_err(),
            LimitExceeded::ExecutionTime {
                total_accumulated: 3 * MAX_EXECUTION_TIME_MICROS,
                max_allowed: MAX_EXECUTION_TIME_MICROS,
            },
            "Execution-time debt must remain after the short-TTL entry is gone"
        );
    }

    #[test]
    fn key_without_execution_time_debt_is_not_kept_after_expiry() {
        let mut simulator = Simulator::new(
            MAX_NB_OF_CONCURRENT_USERS,
            TTL,
            RateLimiterConfig::<TestSpec> {
                max_allowed_resources: max_allowed_resources(),
                refill_rate: RefillRatePerMillis::zero(),
            },
            small_resource_used_per_run(),
            Default::default(),
        );
        let addr = <TestSpec as Spec>::Address::from([1; 28]);
        let now = Instant::now();

        simulator
            .run_and_assert_limits(now, &addr, simulator.resource_used_per_run)
            .unwrap();
        // Simulates the expiry of the short-TTL entry.
        simulator.rate_limiter.data.invalidate(&addr);

        // The usage of the first run is forgotten.
        simulator
            .run_and_assert_limits(now, &addr, simulator.resource_used_per_run)
            .unwrap();
    }

    #[test]
    fn exec_debt_entry_is_removed_when_debt_is_cleared() {
        let mut limiter = gas_limiter(refill_rate());
        let addr = <TestSpec as Spec>::Address::from([1; 28]);
        let now = Instant::now();

        let throttler = limiter.allow(now, &addr).unwrap();
        limiter.update(
            addr,
            throttler,
            execution_time_used(3 * MAX_EXECUTION_TIME_MICROS),
        );

        // After 6000 ms, 2_400_000 micros are refilled: the key is under the limit again.
        let later = now.checked_add(Duration::from_millis(6000)).unwrap();
        let throttler = limiter.allow(later, &addr).unwrap();
        limiter.update(addr, throttler, small_resource_used_per_run());
        // Simulates the expiry of the short-TTL entry.
        limiter.data.invalidate(&addr);

        let throttler = limiter.allow(later, &addr).unwrap();
        assert_eq!(
            throttler.total_resource_used.inner,
            Resource::zero(),
            "A cleared debt must not come back from the debt cache"
        );
    }

    struct Simulator {
        rate_limiter: RateLimiter<<TestSpec as Spec>::Address, TestSpec>,
        resource_used_per_run: ResourceUsed<Gas>,
    }

    impl Simulator {
        fn new(
            max_nb_of_concurrent_users: u64,
            ttl: Duration,
            config: RateLimiterConfig<TestSpec>,
            resource_used_per_run: ResourceUsed<Gas>,
            special_configs: HashMap<<TestSpec as Spec>::Address, RateLimiterConfig<TestSpec>>,
        ) -> Self {
            let rate_limiter = RateLimiter::new(
                "by_addr",
                max_nb_of_concurrent_users,
                ttl,
                config,
                special_configs,
            );
            Self {
                rate_limiter,
                resource_used_per_run,
            }
        }

        fn run_and_assert_limits(
            &mut self,
            now: Instant,
            addr: &<TestSpec as Spec>::Address,
            resource_used_so_far: ResourceUsed<Gas>,
        ) -> Result<(), LimitExceeded<Gas>> {
            let throttler = self.rate_limiter.allow(now, addr)?;

            let throttler = self
                .rate_limiter
                .update(*addr, throttler, self.resource_used_per_run);

            assert_eq!(
                throttler.total_resource_used.inner,
                resource_used_so_far.inner
            );

            Ok(())
        }

        fn resource_tokens_to_refill(
            &self,
            time_passed_ms: u64,
            addr: <TestSpec as Spec>::Address,
        ) -> Resource<Gas> {
            self.rate_limiter
                .get_config(&addr)
                .refill_rate
                .token_resource_per_ms
                .saturating_mul_by_scalar(time_passed_ms)
        }
    }

    impl ResourceUsed<Gas> {
        fn mul(&self, n: u64) -> Self {
            Self {
                inner: self.inner.saturating_mul_by_scalar(n),
            }
        }

        fn refill(&self, resource: &Resource<Gas>) -> Self {
            Self {
                inner: self.inner.saturating_sub(resource),
            }
        }
    }

    fn max_allowed_resources() -> TotalResources<Gas> {
        TotalResources {
            inner: Resource {
                milli_req_counter: MAX_REQ_COUNT,
                space_in_bytes: MAX_SPACE_IN_BYTES,
                execution_time_micros: MAX_EXECUTION_TIME_MICROS,
                gas_used: Gas::from([0, 0]),
            },
        }
    }

    fn small_resource_used_per_run() -> ResourceUsed<Gas> {
        ResourceUsed {
            inner: Resource {
                milli_req_counter: MAX_REQ_COUNT / 100,
                space_in_bytes: MAX_SPACE_IN_BYTES / 200,
                execution_time_micros: MAX_EXECUTION_TIME_MICROS / 300,
                gas_used: Gas::from([0, 0]),
            },
        }
    }

    fn big_resource_used_per_run() -> ResourceUsed<Gas> {
        ResourceUsed {
            inner: Resource {
                milli_req_counter: MAX_REQ_COUNT / 2 + 10,
                space_in_bytes: MAX_SPACE_IN_BYTES / 3,
                execution_time_micros: MAX_EXECUTION_TIME_MICROS / 4,
                gas_used: Gas::from([0, 0]),
            },
        }
    }

    fn refill_rate() -> RefillRatePerMillis<Gas> {
        RefillRatePerMillis {
            token_resource_per_ms: Resource {
                milli_req_counter: 2,
                space_in_bytes: 30,
                execution_time_micros: 400,
                gas_used: Gas::from([0, 0]),
            },
        }
    }

    impl RefillRatePerMillis<Gas> {
        pub(crate) fn zero() -> Self {
            Self {
                token_resource_per_ms: Resource::zero(),
            }
        }
    }
}
