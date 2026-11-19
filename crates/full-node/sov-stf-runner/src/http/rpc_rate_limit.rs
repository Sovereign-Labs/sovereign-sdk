//! jsonrpsee middleware that limits the rate of JSON-RPC calls on one WebSocket connection, with a
//! token bucket. Each call, and each call in a batch, takes one token. When the bucket does not
//! have enough tokens, the call gets a "limit exceeded" error, and a batch gets one such error
//! for each call. A rejected call or batch takes no tokens.
//!
//! jsonrpsee creates the middleware once for each WebSocket connection, so each connection has
//! its own bucket. Over HTTP, jsonrpsee creates it once for each request, so this middleware has
//! no effect there.
//!
//! These are not counted: notifications from the client, also in a batch, because jsonrpsee
//! does not execute them; malformed batch entries; and subscription notifications that the
//! server sends.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use jsonrpsee::server::middleware::rpc::{
    Batch, BatchEntry, MethodResponse, Notification, Request, RpcServiceT,
};
use jsonrpsee::server::BatchResponseBuilder;
use jsonrpsee::types::{ErrorObject, Id};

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
        let elapsed_micros = now.saturating_duration_since(self.last_refill).as_micros();
        let refill_units =
            u64::try_from(elapsed_micros.saturating_mul(u128::from(self.rate))).unwrap_or(u64::MAX);
        self.units = self
            .units
            .saturating_add(refill_units)
            .min(self.capacity_units);
        self.last_refill = now;

        let cost_units = tokens.saturating_mul(UNITS_PER_TOKEN);
        if self.units >= cost_units {
            self.units -= cost_units;
            true
        } else {
            false
        }
    }
}

/// Returns the ids of the calls in `batch`. Notifications get no response. Malformed entries are
/// left out, because their ids cannot be read without consuming them.
fn batch_call_ids(batch: &Batch<'_>) -> Vec<Id<'static>> {
    batch
        .iter()
        .filter_map(|entry| match entry {
            Ok(BatchEntry::Call(request)) => Some(request.id.clone().into_owned()),
            Ok(BatchEntry::Notification(_)) | Err(_) => None,
        })
        .collect()
}

/// Builds the response for a batch that failed as a whole: one `error` for each call, so that
/// clients that expect an array of responses get one.
fn error_batch_response(
    call_ids: Vec<Id<'static>>,
    error: ErrorObject<'static>,
    max_response_body_size: usize,
) -> MethodResponse {
    let mut builder = BatchResponseBuilder::new_with_limit(max_response_body_size);
    for id in call_ids {
        if let Err(response) = builder.append(MethodResponse::error(id, error.clone())) {
            return response;
        }
    }
    MethodResponse::from_batch(builder.finish())
}

/// A [`tower_layer::Layer`] producing [`RpcRateLimitService`], for use with
/// `jsonrpsee`'s `RpcServiceBuilder`.
#[derive(Clone)]
pub(crate) struct RpcRateLimitLayer {
    calls_per_second: u64,
    burst: u64,
    /// Size limit for the response to a batch that was rejected.
    max_response_body_size: usize,
}

impl RpcRateLimitLayer {
    pub(crate) fn new(calls_per_second: u64, burst: u64, max_response_body_size: u32) -> Self {
        Self {
            calls_per_second,
            burst,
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
        let rejection = (!self.try_take(1)).then(|| {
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
        let calls = batch
            .iter()
            .filter(|entry| matches!(entry, Ok(BatchEntry::Call(_))))
            .count();
        let calls = u64::try_from(calls).unwrap_or(u64::MAX);
        let rejection = (!self.try_take(calls)).then(|| {
            tracing::debug!(calls, "Rejected a WebSocket batch over the rate limit");
            error_batch_response(
                batch_call_ids(&batch),
                self.rate_limit_error(),
                self.max_response_body_size,
            )
        });

        async move {
            match rejection {
                Some(response) => response,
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
    use std::time::Duration;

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
