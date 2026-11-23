//! jsonrpsee middleware that limits the rate of JSON-RPC calls on one WebSocket connection, with a
//! token bucket. Each call, and each call in a batch, takes one token. When the bucket does not
//! have enough tokens, the call gets a "limit exceeded" error, and a batch gets one such error
//! for each call. A rejected call or batch takes no tokens.
//!
//! Unsubscription calls take no tokens and are never rejected, also in a rejected batch.
//! Otherwise a client over the limit could not close its subscriptions, which would keep
//! sending it notifications. jsonrpsee exempts unsubscription from its own limits for the same
//! reason. An unsubscription costs the server about as much as rejecting a call.
//!
//! jsonrpsee creates the middleware once for each WebSocket connection, so each connection has
//! its own bucket. Over HTTP, jsonrpsee creates it once for each request, so this middleware has
//! no effect there.
//!
//! These are not counted: notifications from the client, also in a batch, because jsonrpsee
//! does not execute them; malformed batch entries; and subscription notifications that the
//! server sends.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jsonrpsee::server::middleware::rpc::{
    Batch, BatchEntry, MethodResponse, Notification, Request, RpcServiceT,
};
use jsonrpsee::server::{BatchResponseBuilder, MethodCallback, Methods};
use jsonrpsee::types::ErrorObject;

/// Error code for a call or batch that exceeds the rate limit. EIP-1474 "Limit exceeded".
pub(crate) const RATE_LIMIT_CODE: i32 = -32005;

/// Number of token units in one token. Units let the bucket refill in steps smaller than one token
/// without float arithmetic: at `rate` tokens per second, the bucket gains `rate` units per
/// microsecond.
const UNITS_PER_TOKEN: u64 = 1_000_000;

/// A token bucket that starts full.
#[derive(Debug)]
struct TokenBucket {
    /// Tokens added per second.
    rate: u64,
    /// Maximum number of tokens, in units.
    capacity_units: u64,
    /// Current number of tokens, in units.
    units: u64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(rate: u64, burst: u64, now: Instant) -> Self {
        let capacity_units = burst.saturating_mul(UNITS_PER_TOKEN);
        Self {
            rate,
            capacity_units,
            units: capacity_units,
            last_refill: now,
        }
    }

    /// Takes `tokens` tokens and returns `true` if the bucket has that many. Otherwise, takes
    /// nothing and returns `false`.
    fn try_take(&mut self, tokens: u64, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last_refill);
        let elapsed_micros = elapsed.as_micros();
        let refill_units =
            u64::try_from(elapsed_micros.saturating_mul(u128::from(self.rate))).unwrap_or(u64::MAX);
        self.units = self
            .units
            .saturating_add(refill_units)
            .min(self.capacity_units);
        // The refill counts whole microseconds only. The rest of `elapsed` stays before
        // `last_refill`, so that the next refill counts it. Otherwise, calls that come less than
        // a microsecond apart would never refill the bucket.
        let uncounted = Duration::from_nanos(u64::from(elapsed.subsec_nanos() % 1_000));
        self.last_refill = now.checked_sub(uncounted).unwrap_or(now);

        let cost_units = tokens.saturating_mul(UNITS_PER_TOKEN);
        if self.units >= cost_units {
            self.units -= cost_units;
            true
        } else {
            false
        }
    }
}

/// Whether `method_name` is an unsubscription method, which is not rate-limited; see the
/// [module documentation](self).
fn is_unsubscription(methods: &Methods, method_name: &str) -> bool {
    matches!(
        methods.method(method_name),
        Some(MethodCallback::Unsubscription(_))
    )
}

/// Builds the response for a batch that is over the rate limit. Each call gets `error`, so that
/// clients that expect an array of responses get one. The exceptions are unsubscription calls,
/// which run, and malformed entries, which get their own error as in a batch that is not
/// rejected. Notifications get no response.
async fn reject_batch<S>(
    inner: &S,
    methods: &Methods,
    batch: Batch<'_>,
    error: ErrorObject<'static>,
    max_response_body_size: usize,
) -> MethodResponse
where
    S: RpcServiceT<MethodResponse = MethodResponse>,
{
    let mut responses = BatchResponseBuilder::new_with_limit(max_response_body_size);
    for entry in batch {
        let response = match entry {
            Ok(BatchEntry::Call(request)) if is_unsubscription(methods, request.method_name()) => {
                inner.call(request).await
            }
            Ok(BatchEntry::Call(request)) => {
                MethodResponse::error(request.id.clone().into_owned(), error.clone())
            }
            Ok(BatchEntry::Notification(_)) => continue,
            Err(entry_error) => {
                let (entry_error, id) = entry_error.into_parts();
                MethodResponse::error(id, entry_error)
            }
        };
        if let Err(too_big) = responses.append(response) {
            return too_big;
        }
    }
    // A rejected batch has at least one rate-limited call, so `responses` is not empty.
    MethodResponse::from_batch(responses.finish())
}

/// A [`tower_layer::Layer`] producing [`RpcRateLimitService`], for use with
/// `jsonrpsee`'s `RpcServiceBuilder`.
#[derive(Clone)]
pub(crate) struct RpcRateLimitLayer {
    calls_per_second: u64,
    burst: u64,
    /// Used to find unsubscription methods, which are not rate-limited.
    methods: Methods,
    /// Size limit for the response to a batch that was rejected.
    max_response_body_size: usize,
}

impl RpcRateLimitLayer {
    pub(crate) fn new(
        calls_per_second: u64,
        burst: u64,
        methods: Methods,
        max_response_body_size: u32,
    ) -> Self {
        Self {
            calls_per_second,
            burst,
            methods,
            max_response_body_size: max_response_body_size as usize,
        }
    }
}

impl<S> tower_layer::Layer<S> for RpcRateLimitLayer {
    type Service = RpcRateLimitService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RpcRateLimitService {
            inner,
            calls_per_second: self.calls_per_second,
            bucket: Arc::new(Mutex::new(TokenBucket::new(
                self.calls_per_second,
                self.burst,
                Instant::now(),
            ))),
            methods: self.methods.clone(),
            max_response_body_size: self.max_response_body_size,
        }
    }
}

/// The middleware service; see the [module documentation](self).
#[derive(Clone)]
pub(crate) struct RpcRateLimitService<S> {
    inner: S,
    calls_per_second: u64,
    /// Shared by the clones of this service, which all belong to one connection.
    bucket: Arc<Mutex<TokenBucket>>,
    methods: Methods,
    max_response_body_size: usize,
}

impl<S> RpcRateLimitService<S> {
    fn try_take(&self, tokens: u64) -> bool {
        // A poisoned lock can only come from a panic inside `try_take`, which leaves the bucket
        // in a valid state. So we keep using it.
        let mut bucket = self
            .bucket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        bucket.try_take(tokens, Instant::now())
    }

    fn rate_limit_error(&self) -> ErrorObject<'static> {
        ErrorObject::owned(
            RATE_LIMIT_CODE,
            format!(
                "rate limit exceeded: at most {} calls per second on one WebSocket connection",
                self.calls_per_second
            ),
            None::<()>,
        )
    }
}

impl<S> RpcServiceT for RpcRateLimitService<S>
where
    S: RpcServiceT<
            MethodResponse = MethodResponse,
            BatchResponse = MethodResponse,
            NotificationResponse = MethodResponse,
        > + Send
        + Sync
        + Clone
        + 'static,
{
    type MethodResponse = MethodResponse;
    type BatchResponse = MethodResponse;
    type NotificationResponse = MethodResponse;

    fn call<'a>(
        &self,
        request: Request<'a>,
    ) -> impl std::future::Future<Output = Self::MethodResponse> + Send + 'a {
        let inner = self.inner.clone();
        let limited = !is_unsubscription(&self.methods, request.method_name());
        let rejection = (limited && !self.try_take(1)).then(|| {
            tracing::debug!(method = %request.method_name(), "Rejected a WebSocket call over the rate limit");
            MethodResponse::error(request.id.clone().into_owned(), self.rate_limit_error())
        });

        async move {
            match rejection {
                Some(response) => response,
                None => inner.call(request).await,
            }
        }
    }

    fn batch<'a>(
        &self,
        batch: Batch<'a>,
    ) -> impl std::future::Future<Output = Self::BatchResponse> + Send + 'a {
        let inner = self.inner.clone();
        let methods = self.methods.clone();
        let max_response_body_size = self.max_response_body_size;
        let calls = batch
            .iter()
            .filter(|entry| match entry {
                Ok(BatchEntry::Call(request)) => {
                    !is_unsubscription(&methods, request.method_name())
                }
                Ok(BatchEntry::Notification(_)) | Err(_) => false,
            })
            .count();
        let calls = u64::try_from(calls).unwrap_or(u64::MAX);
        let rejection = (!self.try_take(calls)).then(|| {
            tracing::debug!(calls, "Rejected a WebSocket batch over the rate limit");
            self.rate_limit_error()
        });

        async move {
            match rejection {
                Some(error) => {
                    reject_batch(&inner, &methods, batch, error, max_response_body_size).await
                }
                None => inner.batch(batch).await,
            }
        }
    }

    fn notification<'a>(
        &self,
        notification: Notification<'a>,
    ) -> impl std::future::Future<Output = Self::NotificationResponse> + Send + 'a {
        // Notifications get no response and are not executed by jsonrpsee, so there is
        // nothing to limit.
        self.inner.notification(notification)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u64 = 100;
    const BURST: u64 = 1000;

    #[test]
    fn full_bucket_allows_burst_then_rejects() {
        let now = Instant::now();
        let mut bucket = TokenBucket::new(RATE, BURST, now);

        assert!(
            bucket.try_take(BURST, now),
            "A full bucket should allow a whole burst"
        );
        assert!(
            !bucket.try_take(1, now),
            "An empty bucket should reject a call"
        );
    }

    #[test]
    fn rejected_take_takes_no_tokens() {
        let now = Instant::now();
        let mut bucket = TokenBucket::new(RATE, BURST, now);

        assert!(
            !bucket.try_take(BURST + 1, now),
            "A take over the capacity should be rejected"
        );
        assert!(
            bucket.try_take(BURST, now),
            "A rejected take should leave the bucket full"
        );
    }

    #[test]
    fn bucket_refills_at_rate() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(RATE, BURST, start);
        assert!(bucket.try_take(BURST, start));

        // At 100 tokens per second, one token takes 10 ms.
        let almost_one_token = start + Duration::from_micros(9_999);
        assert!(
            !bucket.try_take(1, almost_one_token),
            "Less than one token should have refilled"
        );
        let one_token = start + Duration::from_millis(10);
        assert!(
            bucket.try_take(1, one_token),
            "One token should have refilled after 10 ms"
        );
        assert!(
            !bucket.try_take(1, one_token),
            "Only one token should have refilled"
        );
    }

    #[test]
    fn refill_keeps_time_under_one_microsecond() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(RATE, BURST, start);
        assert!(bucket.try_take(BURST, start));

        // At 100 tokens per second, one token takes 10 ms. This take is 500 ns too early.
        let almost_one_token = start + Duration::from_nanos(9_999_500);
        assert!(
            !bucket.try_take(1, almost_one_token),
            "Less than one token should have refilled"
        );
        assert!(
            bucket.try_take(1, start + Duration::from_millis(10)),
            "The 500 ns before the rejected take should count toward the refill"
        );
    }

    #[test]
    fn refill_stops_at_burst() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(RATE, BURST, start);
        assert!(bucket.try_take(BURST, start));

        let much_later = start + Duration::from_secs(3600);
        assert!(
            bucket.try_take(BURST, much_later),
            "The bucket should refill to the burst"
        );
        assert!(
            !bucket.try_take(1, much_later),
            "The bucket should not refill past the burst"
        );
    }
}
