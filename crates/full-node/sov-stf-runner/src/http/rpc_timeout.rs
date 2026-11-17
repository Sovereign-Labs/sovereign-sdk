//! jsonrpsee middleware that limits how long a single JSON-RPC call or batch can run, over both
//! HTTP and WebSocket. When the limit is reached, the request future is dropped and the client
//! gets a timeout error. The remaining entries of a batch are not started.
//!
//! Subscription calls are not timed out. jsonrpsee sends the subscription's success response
//! straight to the connection, so a timeout error for the same call would give the client two
//! responses with the same id.
//!
//! Batches are always timed out, even when they contain a subscription call. Exempting them would
//! let any batch skip the timeout by including one. If such a batch times out, the client gets a
//! timeout error for the subscription call, but a subscription that was already accepted keeps
//! running until the connection closes.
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
use jsonrpsee::types::{ErrorObject, Id};

/// Error code for a call or batch that exceeds the timeout. Matches geth's `errcodeTimeout`.
pub(crate) const REQUEST_TIMEOUT_CODE: i32 = -32002;

/// A [`tower_layer::Layer`] producing [`RpcTimeoutService`], for use with
/// `jsonrpsee`'s `RpcServiceBuilder`.
#[derive(Clone)]
pub(crate) struct RpcTimeoutLayer {
    timeout: Duration,
    /// Used to find subscription methods, which are not timed out.
    methods: Methods,
    /// Size limit for the response to a batch that timed out.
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

/// Returns the ids of the calls in `batch`. Notifications get no response. Malformed entries are
/// left out, because their ids cannot be read without consuming them.
pub(crate) fn batch_call_ids(batch: &Batch<'_>) -> Vec<Id<'static>> {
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
pub(crate) fn error_batch_response(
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
        let id = request.id.clone().into_owned();
        let is_subscription = matches!(
            self.methods.method(request.method_name()),
            Some(MethodCallback::Subscription(_))
        );

        async move {
            if is_subscription {
                return inner.call(request).await;
            }
            match tokio::time::timeout(timeout, inner.call(request)).await {
                Ok(response) => response,
                Err(_) => MethodResponse::error(id, timeout_error(timeout)),
            }
        }
    }

    fn batch<'a>(
        &self,
        batch: Batch<'a>,
    ) -> impl std::future::Future<Output = Self::BatchResponse> + Send + 'a {
        let inner = self.inner.clone();
        let timeout = self.timeout;
        let max_response_body_size = self.max_response_body_size;
        // Batches that contain a subscription call are timed out too; see the module documentation.
        // Collected up front because the inner service consumes `batch`.
        let call_ids = batch_call_ids(&batch);

        async move {
            match tokio::time::timeout(timeout, inner.batch(batch)).await {
                Ok(response) => response,
                Err(_) => {
                    error_batch_response(call_ids, timeout_error(timeout), max_response_body_size)
                }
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
