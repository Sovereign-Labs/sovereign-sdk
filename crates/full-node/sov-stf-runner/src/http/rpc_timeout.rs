//! jsonrpsee middleware that limits how long a single JSON-RPC call or batch can run, over both
//! HTTP and WebSocket. When the limit is reached, the call future is dropped and the client gets
//! a timeout error.
//!
//! A batch has one deadline for all its entries. Entries that finished before the deadline keep
//! their real responses. The entry that is running at the deadline and the entries after it,
//! which are not started, get a timeout error each.
//!
//! Two kinds of calls are not timed out, on their own or as a batch entry (but a batch entry
//! whose turn comes after the deadline is still not started):
//! - Subscription calls. jsonrpsee sends the subscription's success response straight to the
//!   connection, so a timeout error for the same call would give the client two responses with
//!   the same id.
//! - Transaction submissions ([`TX_SUBMISSION_METHODS`]). The sequencer finishes accepting a
//!   transaction on its own task even if the call is dropped, so a timeout error would report a
//!   failure for a transaction that can still be included. Submission load is limited by the
//!   sequencer instead.
//!
//! Dropping the future only stops work at an `.await`. These are not cut off:
//! - synchronous methods (`register_method`), which run to completion before the timer starts;
//! - CPU-bound code between two `.await`s;
//! - work moved to another task, such as `spawn_blocking` (all `blocking` methods) or `tokio::spawn`.

use std::time::Duration;

use jsonrpsee::server::middleware::rpc::{
    Batch, BatchEntry, MethodResponse, Notification, Request, RpcServiceT,
};
use jsonrpsee::server::{BatchResponseBuilder, MethodCallback, Methods};
use jsonrpsee::types::ErrorObject;
use tokio::time::Instant;

/// Error code for a call that exceeds the timeout. Matches geth's `errcodeTimeout`.
pub(crate) const REQUEST_TIMEOUT_CODE: i32 = -32002;

/// Methods that submit a transaction to the sequencer. They are not timed out; see the
/// [module documentation](self).
const TX_SUBMISSION_METHODS: [&str; 4] = [
    "eth_sendRawTransaction",
    "eth_sendRawTransactionSync",
    "realtime_sendRawTransaction",
    // Registered only with the `local` feature of `sov-ethereum`.
    "eth_sendTransaction",
];

/// A [`tower_layer::Layer`] producing [`RpcTimeoutService`], for use with
/// `jsonrpsee`'s `RpcServiceBuilder`.
#[derive(Clone)]
pub(crate) struct RpcTimeoutLayer {
    timeout: Duration,
    /// Used to find subscription methods, which are not timed out.
    methods: Methods,
    /// Size limit for a batch response.
    max_response_body_size: usize,
}

impl RpcTimeoutLayer {
    pub(crate) fn new(timeout: Duration, methods: Methods, max_response_body_size: u32) -> Self {
        Self {
            timeout,
            methods,
            max_response_body_size: max_response_body_size as usize,
        }
    }
}

impl<S> tower_layer::Layer<S> for RpcTimeoutLayer {
    type Service = RpcTimeoutService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RpcTimeoutService {
            inner,
            timeout: self.timeout,
            methods: self.methods.clone(),
            max_response_body_size: self.max_response_body_size,
        }
    }
}

/// The middleware service; see the [module documentation](self).
#[derive(Clone)]
pub(crate) struct RpcTimeoutService<S> {
    inner: S,
    timeout: Duration,
    methods: Methods,
    max_response_body_size: usize,
}

fn timeout_error(timeout: Duration) -> ErrorObject<'static> {
    ErrorObject::owned(
        REQUEST_TIMEOUT_CODE,
        format!("request timed out after {} ms", timeout.as_millis()),
        None::<()>,
    )
}

/// The instant `timeout` from now, or `None` if `timeout` is too large to add to the current
/// time (`Instant + Duration` panics on overflow). With `None`, calls have no deadline.
fn deadline_after(timeout: Duration) -> Option<Instant> {
    Instant::now().checked_add(timeout)
}

/// Whether a call to `method_name` is cut off at the deadline; see the
/// [module documentation](self) for the exceptions.
fn is_timed(methods: &Methods, method_name: &str) -> bool {
    !TX_SUBMISSION_METHODS.contains(&method_name)
        && !matches!(
            methods.method(method_name),
            Some(MethodCallback::Subscription(_))
        )
}

/// Runs one call. A call that is not started before `deadline` fails with a timeout error, and
/// so does a `timed` call that is still running at `deadline`. Without a `deadline`, the call
/// runs to completion.
async fn call_until<S>(
    inner: &S,
    request: Request<'_>,
    timed: bool,
    deadline: Option<Instant>,
    timeout: Duration,
) -> MethodResponse
where
    S: RpcServiceT<MethodResponse = MethodResponse>,
{
    let id = request.id.clone().into_owned();
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return MethodResponse::error(id, timeout_error(timeout));
    }
    let Some(deadline) = deadline.filter(|_| timed) else {
        return inner.call(request).await;
    };
    match tokio::time::timeout_at(deadline, inner.call(request)).await {
        Ok(response) => response,
        Err(_) => MethodResponse::error(id, timeout_error(timeout)),
    }
}

impl<S> RpcServiceT for RpcTimeoutService<S>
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
        let timeout = self.timeout;
        let timed = is_timed(&self.methods, request.method_name());

        async move {
            let deadline = deadline_after(timeout);
            call_until(&inner, request, timed, deadline, timeout).await
        }
    }

    fn batch<'a>(
        &self,
        batch: Batch<'a>,
    ) -> impl std::future::Future<Output = Self::BatchResponse> + Send + 'a {
        let inner = self.inner.clone();
        let timeout = self.timeout;
        let methods = self.methods.clone();
        let mut responses = BatchResponseBuilder::new_with_limit(self.max_response_body_size);

        // Does the work of jsonrpsee's `RpcService::batch` instead of calling `inner.batch`,
        // which can only be dropped as a whole, losing the responses of the finished entries.
        // This skips the `batch` of any middleware inside this one (their `call` still runs).
        async move {
            let deadline = deadline_after(timeout);
            let mut got_notification = false;

            for entry in batch.into_iter() {
                let response = match entry {
                    Ok(BatchEntry::Call(request)) => {
                        let timed = is_timed(&methods, request.method_name());
                        call_until(&inner, request, timed, deadline, timeout).await
                    }
                    Ok(BatchEntry::Notification(notification)) => {
                        got_notification = true;
                        inner.notification(notification).await;
                        continue;
                    }
                    Err(error) => {
                        let (error, id) = error.into_parts();
                        MethodResponse::error(id, error)
                    }
                };
                if let Err(too_big) = responses.append(response) {
                    return too_big;
                }
            }

            // A batch of only notifications gets no response. An empty batch is an invalid
            // request, which `finish` reports.
            if responses.is_empty() && got_notification {
                MethodResponse::notification()
            } else {
                MethodResponse::from_batch(responses.finish())
            }
        }
    }

    fn notification<'a>(
        &self,
        notification: Notification<'a>,
    ) -> impl std::future::Future<Output = Self::NotificationResponse> + Send + 'a {
        // Notifications get no response and are not executed by jsonrpsee, so there is
        // nothing to time out.
        self.inner.notification(notification)
    }
}
