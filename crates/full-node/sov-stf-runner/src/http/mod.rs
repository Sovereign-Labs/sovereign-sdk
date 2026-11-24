use crate::http::id_provider::HexIdProvider;
use crate::CorsConfiguration;
use axum::body::HttpBody;
use axum::error_handling::HandleErrorLayer;
use axum::extract::{ConnectInfo, FromRequest, MatchedPath, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::IntoResponse;
use axum::serve::ListenerExt;
use axum::ServiceExt;
use jsonrpsee::server::middleware::rpc::RpcServiceBuilder;
use jsonrpsee::server::{
    stop_channel, BatchRequestConfig, Methods, ServerBuilder, ServerConfig, ServerHandle,
    StopHandle, TowerService,
};
use jsonrpsee::types::{ErrorCode, ErrorObject};
use jsonrpsee::RpcModule;
use sov_metrics::{track_metrics, HttpMetrics, RpcAggregationConfig, RpcStatsAggregator};
use sov_shutdown::{BackgroundHandle, RunnerShutdownController};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tower::BoxError;
use tower_http::cors::CorsLayer;
use tower_http::normalize_path::NormalizePathLayer;
use tower_http::timeout::RequestBodyTimeoutLayer;
use tower_layer::{Identity, Layer, Stack};
mod id_provider;
mod rpc_metrics;
mod rpc_rate_limit;
mod rpc_timeout;
use rpc_metrics::RpcMetricsLayer;
use rpc_rate_limit::RpcRateLimitLayer;
use rpc_timeout::RpcTimeoutLayer;
use sov_rest_utils::get_client_ip;
use sov_rest_utils::GetIPResult;
use sov_rest_utils::SealedBlocksOnly;

/// Maximum number of calls in one JSON-RPC batch, for HTTP and WebSocket. Same as geth's
/// default `BatchRequestLimit`. jsonrpsee rejects a larger batch with one error.
const MAX_BATCH_LEN: u32 = 1000;
/// Maximum size in bytes of one WebSocket message. A transaction of `MAX_TX_SIZE` (1 MiB by
/// default) is 2 MiB when hex-encoded, so this leaves room for it and the JSON-RPC envelope.
const MAX_WS_MESSAGE_SIZE: u32 = 3 * 1024 * 1024;
/// Number of WebSocket messages (single calls or batches) that one connection can have in
/// flight. jsonrpsee also uses it as the size of the connection's outgoing message buffer, which
/// subscription notifications share. While all of them are in flight, the server stops reading
/// from the connection. This occurs when the calls are slow, or when the client does not read
/// its responses. While the server does not read, it also does not answer the client's WebSocket
/// pings. Thus a connection that does not read holds at most about
/// `2 * WS_MESSAGE_BUFFER_CAPACITY * max_response_body_size` bytes of responses: 640 MiB with
/// the default `max_response_body_size` of 10 MiB.
const WS_MESSAGE_BUFFER_CAPACITY: u32 = 32;
/// Sustained number of JSON-RPC calls per second on one WebSocket connection. Each batch entry
/// counts as one call.
const WS_CALLS_PER_SECOND: u64 = 100;
/// Number of calls a WebSocket connection can make at once before [`WS_CALLS_PER_SECOND`]
/// applies. Equal to [`MAX_BATCH_LEN`], so that a batch of the maximum size can pass.
const WS_CALL_BURST: u64 = MAX_BATCH_LEN as u64;

// Middleware to inject SocketAddr from axum's ConnectInfo (and the `SealedBlocksOnly` marker) into the request extensions
// so that jsonrpsee RPC handlers can access it via the Extensions parameter
#[derive(Clone)]
struct InjectSocketAddrLayer;

impl<S> Layer<S> for InjectSocketAddrLayer {
    type Service = InjectSocketAddrService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        InjectSocketAddrService { inner }
    }
}

#[derive(Clone)]
struct InjectSocketAddrService<S> {
    inner: S,
}

impl<S, B> tower::Service<axum::http::Request<B>> for InjectSocketAddrService<S>
where
    S: tower::Service<axum::http::Request<B>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: axum::http::Request<B>) -> Self::Future {
        // Extract SocketAddr from axum's ConnectInfo and insert it directly
        // into extensions so jsonrpsee can access it
        let headers = req.headers();
        let connect_info = req.extensions().get::<ConnectInfo<SocketAddr>>();

        let maybe_ip = get_client_ip(headers.clone(), connect_info);
        let sealed_blocks_only = SealedBlocksOnly::from_headers(headers);
        req.extensions_mut().insert(GetIPResult {
            maybe_ip: Arc::new(maybe_ip),
        });
        // Lets the EVM RPC handlers hide synthetic blocks from clients that ask for it.
        if let Some(marker) = sealed_blocks_only {
            req.extensions_mut().insert(marker);
        }

        self.inner.call(req)
    }
}

pub struct HttpServerStart {
    pub http_server_handle: BackgroundHandle<anyhow::Result<()>>,
    pub rpc_metrics_flush_handle: BackgroundHandle<anyhow::Result<()>>,
}

/// Starts the HTTP server and the RPC metrics flush task, returning both
/// join handles so callers can observe either task's termination.
pub(crate) async fn start_http_server(
    axum_listener: TcpListener,
    router: axum::Router<()>,
    methods: RpcModule<()>,
    shutdown: RunnerShutdownController,
    cors_configuration: CorsConfiguration,
    max_rpc_response_body_size: u32,
    request_timeout: Duration,
    rpc_aggregation: RpcAggregationConfig,
) -> anyhow::Result<HttpServerStart> {
    let rest_address = axum_listener.local_addr()?;
    let (rpc_router, server_handle, aggregator) = rpc_module_to_router(
        methods,
        cors_configuration,
        max_rpc_response_body_size,
        request_timeout,
        rpc_aggregation,
    );

    // Drives the aggregator until the RPC server has fully stopped; the final
    // flush then captures calls that completed during graceful shutdown.
    let server_stopped = server_handle.clone();
    let flush_handle = BackgroundHandle::spawn("rpc-metrics-flush", async move {
        aggregator
            .run_flush_loop(async move { server_stopped.stopped().await })
            .await;
        anyhow::Ok(())
    });

    let handle = BackgroundHandle::spawn("http-server", async move {
        tracing::info!(%rest_address, "Starting HTTP server");
        // Applied before `/rpc` is nested, so it covers only the REST routes. JSON-RPC calls have
        // their own timeout in `rpc_module_to_router`, which returns a JSON-RPC error.
        let mut router = router
            .layer(axum::middleware::from_fn_with_state(
                request_timeout,
                rest_timeout,
            ))
            .layer(axum::middleware::from_fn(measure_time));
        if let CorsConfiguration::Permissive = cors_configuration {
            router = router.layer(CorsLayer::permissive());
        }
        let router = router.nest("/rpc", rpc_router);
        let router = NormalizePathLayer::trim_trailing_slash().layer(router);

        // TODO: Is there a way to have max_connections and other params for axum::serve?
        let axum_listener = axum_listener.tap_io(|tcp| {
            let _ = tcp.set_nodelay(true);
        });
        let result = axum::serve(
            axum_listener,
            ServiceExt::<axum::extract::Request>::into_make_service_with_connect_info::<SocketAddr>(
                router,
            ),
        )
        .with_graceful_shutdown(async move {
            shutdown.wait_for_shutdown().await.ok();
        })
        .await
        .map_err(|e| anyhow::anyhow!(e));

        if let Err(error) = server_handle.stop() {
            // It could've been stopped already by axum shutdown.
            tracing::trace!(%error, "Failed to stop RPC server");
        };
        // Wait till it actually stopped
        server_handle.stopped().await;

        result
    });
    Ok(HttpServerStart {
        http_server_handle: handle,
        rpc_metrics_flush_handle: flush_handle,
    })
}

/// Build [`axum::Router`] from [`jsonrpsee::RpcModule`] with support of websocket.
///
/// Also returns the per-call statistics aggregator wired into the RPC
/// services. The caller must drive [`RpcStatsAggregator::run_flush_loop`]
/// (typically via `tokio::spawn`, observing the task) for aggregated metrics
/// to be emitted; without it, recorded events are silently discarded once the
/// aggregator's internal channel fills up, channel-overflow warnings are never
/// logged, and individual slow-call points — which initially work, since they
/// are emitted directly from the recording path — stop permanently once the
/// per-window cap fills, because the cap is only reset at flush time.
pub fn rpc_module_to_router(
    methods: RpcModule<()>,
    cors_config: CorsConfiguration,
    max_response_body_size: u32,
    request_timeout: Duration,
    rpc_aggregation: RpcAggregationConfig,
) -> (axum::Router, ServerHandle, Arc<RpcStatsAggregator>) {
    let (stop_handle, server_handle) = stop_channel();
    let cors_layer = match cors_config {
        CorsConfiguration::Permissive => CorsLayer::permissive(),
        // New does not set any CORS headers
        CorsConfiguration::Restrictive => CorsLayer::new(),
    };

    // Per-call metrics are aggregated in-process and flushed periodically; see
    // `sov_metrics::RpcStatsAggregator`. The registered method names seed the
    // cardinality guard for the `method` tag.
    let methods: Methods = methods.into();
    let aggregator = Arc::new(RpcStatsAggregator::new(
        rpc_aggregation,
        methods.method_names(),
    ));

    let ws_service = ws_service(
        methods.clone(),
        stop_handle.clone(),
        RpcMetricsLayer::new(aggregator.clone(), true),
        RpcTimeoutLayer::new(request_timeout, methods.clone(), max_response_body_size),
        max_response_body_size,
    );
    let http_service = http_service(
        methods.clone(),
        stop_handle,
        RpcMetricsLayer::new(aggregator.clone(), false),
        RpcTimeoutLayer::new(request_timeout, methods, max_response_body_size),
        max_response_body_size,
    );
    let error_layer = HandleErrorLayer::new(|error: BoxError| async move {
        let error = ErrorObject::owned(
            ErrorCode::InternalError.code(),
            error.to_string(),
            None::<()>,
        );
        (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
    });

    let http_service = error_layer.layer(http_service);
    let ws_service = error_layer.layer(ws_service);

    // Wrap services with the SocketAddr injection layer
    let inject_addr_layer = InjectSocketAddrLayer;
    let http_service = inject_addr_layer.layer(http_service);
    let ws_service = inject_addr_layer.layer(ws_service);

    // jsonrpsee reads the whole request body before any RPC middleware runs, so the call
    // timeout does not cover the upload. This limits the time between two received body chunks
    // (not the total upload time). A stalled upload fails with an internal error.
    let http_service = RequestBodyTimeoutLayer::new(request_timeout).layer(http_service);

    let router = axum::routing::get_service(ws_service)
        .post_service(http_service)
        .layer(cors_layer);
    (
        axum::Router::new().route("/", router),
        server_handle,
        aggregator,
    )
}

fn http_service(
    methods: Methods,
    stop_handle: StopHandle,
    metrics: RpcMetricsLayer,
    timeout: RpcTimeoutLayer,
    max_response_body_size: u32,
) -> TowerService<Stack<RpcTimeoutLayer, Stack<RpcMetricsLayer, Identity>>, Identity> {
    // TODO: Into config.toml
    let config = ServerConfig::builder()
        .http_only()
        .max_connections(10_000)
        .max_response_body_size(max_response_body_size)
        .set_batch_request_config(BatchRequestConfig::Limit(MAX_BATCH_LEN))
        .build();

    ServerBuilder::with_config(config)
        // Metrics wrap the timeout, so timed-out calls are recorded with their error code.
        // The timeout must stay the innermost layer: it runs batches itself, so the `batch` of
        // a layer placed inside it would never be called.
        .set_rpc_middleware(RpcServiceBuilder::new().layer(metrics).layer(timeout))
        .to_service_builder()
        .build(methods, stop_handle)
}

/// The JSON-RPC middleware of [`ws_service`]: metrics, then the rate limit, then the timeout.
type WsRpcMiddleware =
    Stack<RpcTimeoutLayer, Stack<RpcRateLimitLayer, Stack<RpcMetricsLayer, Identity>>>;

fn ws_service(
    methods: Methods,
    stop_handle: StopHandle,
    metrics: RpcMetricsLayer,
    timeout: RpcTimeoutLayer,
    max_response_body_size: u32,
) -> TowerService<WsRpcMiddleware, Identity> {
    let rate_limit = RpcRateLimitLayer::new(
        WS_CALLS_PER_SECOND,
        WS_CALL_BURST,
        methods.clone(),
        max_response_body_size,
    );
    // TODO: Into config.toml
    let config = ServerConfig::builder()
        .set_id_provider(HexIdProvider::default())
        .ws_only()
        .max_connections(10_000)
        .max_subscriptions_per_connection(100)
        .max_response_body_size(max_response_body_size)
        .max_request_body_size(MAX_WS_MESSAGE_SIZE)
        .set_batch_request_config(BatchRequestConfig::Limit(MAX_BATCH_LEN))
        .set_message_buffer_capacity(WS_MESSAGE_BUFFER_CAPACITY)
        .build();
    ServerBuilder::with_config(config)
        // Metrics wrap the rate limit and the timeout, so rejected and timed-out calls are
        // recorded with their error code. The rate limit wraps the timeout, so a rejected call
        // does not start a timer.
        // The timeout must stay the innermost layer: it runs batches itself, so the `batch` of
        // a layer placed inside it would never be called.
        .set_rpc_middleware(
            RpcServiceBuilder::new()
                .layer(metrics)
                .layer(rate_limit)
                .layer(timeout),
        )
        .to_service_builder()
        .build(methods, stop_handle)
}

/// Matched path of the REST route that submits a transaction to the sequencer (with `POST`).
const TX_SUBMISSION_PATH: &str = "/sequencer/txs";

/// Fails a REST request with HTTP 504 if its handler takes longer than `timeout` to respond.
///
/// Transaction submissions are not timed out. The sequencer finishes accepting a transaction on
/// its own task even if the handler is dropped, so a 504 would report a failure for a
/// transaction that can still be included. Submission load is limited by the sequencer instead.
/// Only the wait for the handler is exempt: the whole request body of a submission must arrive
/// within `timeout`, before the handler starts.
async fn rest_timeout(
    State(timeout): State<Duration>,
    matched_path: Option<MatchedPath>,
    req: Request,
    next: Next,
) -> axum::response::Response {
    let is_tx_submission = req.method() == Method::POST
        && matched_path.is_some_and(|path| path.as_str() == TX_SUBMISSION_PATH);
    if is_tx_submission {
        // The `Bytes` extractor applies the same size limit as the handler's `Json` extractor:
        // the `DefaultBodyLimit` in the request extensions, or 2 MB if there is none. A
        // `DefaultBodyLimit` layer added to the router before this middleware is not visible
        // here, because it runs inside this middleware.
        let (parts, body) = req.into_parts();
        let body = axum::body::Bytes::from_request(Request::from_parts(parts.clone(), body), &());
        let bytes = match tokio::time::timeout(timeout, body).await {
            Ok(Ok(bytes)) => bytes,
            // HTTP 413 if the body is over the size limit, HTTP 400 for other read errors.
            Ok(Err(rejection)) => {
                return sov_rest_utils::ErrorObject {
                    status: rejection.status(),
                    message: rejection.body_text(),
                    details: sov_rest_utils::JsonObject::new(),
                }
                .into_response();
            }
            // HTTP 408, not 504: the body did not arrive, so the transaction was not submitted.
            // A 504 would tell the client that the status of the transaction is unknown. Some
            // clients, such as browsers, send the request again after a 408, which is safe here.
            Err(_) => {
                return timeout_error(
                    StatusCode::REQUEST_TIMEOUT,
                    "Timed out waiting for the request body",
                    timeout,
                );
            }
        };
        return next
            .run(Request::from_parts(parts, axum::body::Body::from(bytes)))
            .await;
    }
    match tokio::time::timeout(timeout, next.run(req)).await {
        Ok(response) => response,
        Err(_) => timeout_error(StatusCode::GATEWAY_TIMEOUT, "Request timed out", timeout),
    }
}

/// A REST timeout error, with the same JSON body as other REST errors.
fn timeout_error(status: StatusCode, message: &str, timeout: Duration) -> axum::response::Response {
    sov_rest_utils::ErrorObject {
        status,
        message: message.to_string(),
        details: sov_rest_utils::json_obj!({
            "timeout_ms": u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)
        }),
    }
    .into_response()
}

async fn measure_time(
    matched_path: Option<MatchedPath>,
    req: Request,
    next: Next,
) -> impl IntoResponse {
    let method = req.method().clone();
    let start = std::time::Instant::now();

    let response = next.run(req).await;
    let duration = start.elapsed();

    // Skip metrics for unmatched routes (404s) to avoid cardinality explosion
    // from arbitrary paths hitting the server.
    if let Some(matched_path) = matched_path {
        let body = response.body();
        let status = response.status();
        let size_hint = body.size_hint();
        let exact_or_lower = size_hint.exact().unwrap_or_else(|| size_hint.lower());

        track_metrics(|tracker| {
            let point = HttpMetrics {
                request_method: method,
                request_path: matched_path.as_str().to_owned(),
                response_status: status,
                response_body_size: exact_or_lower,
                handler_processing_time: duration,
                is_ws: false,
            };
            tracker.submit_known_metric(point);
        });
    }

    response
}

#[cfg(test)]
mod tests {
    use futures_util::sink::SinkExt;
    use futures_util::stream::StreamExt;
    use jsonrpsee::core::client::{ClientT, SubscriptionClientT};
    use jsonrpsee::core::JsonRawValue;
    use jsonrpsee::ws_client::WsClientBuilder;
    use tokio_tungstenite::connect_async;
    use tokio_tungstenite::tungstenite::Message as TungsteniteMessage;

    use super::*;

    const RPC_READ_METHOD: &str = "test_hello";
    const RPC_SUBSCRIBE_METHOD: &str = "subscribe_numbers";
    const RPC_UNSUBSCRIBE_METHOD: &str = "unsubscribe_numbers";
    const RPC_SLOW_METHOD: &str = "test_slow";
    /// Registered under the name of a real transaction submission method, which is not timed out.
    const RPC_SLOW_TX_SUBMISSION_METHOD: &str = "eth_sendRawTransaction";
    const RPC_SLOW_ACCEPT_SUBSCRIBE_METHOD: &str = "subscribe_slow_accept";
    const RPC_SLOW_ACCEPT_UNSUBSCRIBE_METHOD: &str = "unsubscribe_slow_accept";
    const RPC_PARKED_METHOD: &str = "test_parked";
    /// Number of calls to [`RPC_PARKED_METHOD`] that have started.
    static PARKED_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    /// Calls to [`RPC_PARKED_METHOD`] wait until this semaphore has a permit.
    static PARKED_CALLS_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);
    /// How long the slow-accept subscription and the transaction submission handlers wait before
    /// they respond. Longer than the request timeout in the tests that use them.
    const SLOW_ACCEPT_DELAY: Duration = Duration::from_millis(300);
    /// Longer than any request timeout used in these tests.
    const SLOW_HANDLER_DURATION: Duration = Duration::from_secs(60);

    fn build_test_json_rpc() -> RpcModule<()> {
        let mut module = RpcModule::new(());

        module
            .register_method(RPC_READ_METHOD, |_, _, _| {
                tracing::info!("Regular method '{}' called", RPC_READ_METHOD);
                "hi"
            })
            .unwrap();

        module
            .register_async_method(RPC_SLOW_METHOD, |_, _, _| async {
                tokio::time::sleep(SLOW_HANDLER_DURATION).await;
                "too late"
            })
            .unwrap();

        module
            .register_async_method(RPC_SLOW_TX_SUBMISSION_METHOD, |_, _, _| async {
                tokio::time::sleep(SLOW_ACCEPT_DELAY).await;
                "accepted"
            })
            .unwrap();

        module
            .register_async_method(RPC_PARKED_METHOD, |_, _, _| async {
                PARKED_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _permit = PARKED_CALLS_GATE.acquire().await;
                "released"
            })
            .unwrap();

        module
            .register_subscription(
                RPC_SLOW_ACCEPT_SUBSCRIBE_METHOD,
                RPC_SLOW_ACCEPT_SUBSCRIBE_METHOD,
                RPC_SLOW_ACCEPT_UNSUBSCRIBE_METHOD,
                |_, pending, _, _| async move {
                    tokio::time::sleep(SLOW_ACCEPT_DELAY).await;
                    let sub = pending.accept().await?;
                    sub.send(JsonRawValue::from_string("1".to_string())?)
                        .await?;
                    // Keep the subscription open until the client unsubscribes.
                    sub.closed().await;
                    Ok(())
                },
            )
            .unwrap();

        module
            .register_subscription(
                RPC_SUBSCRIBE_METHOD,
                RPC_SUBSCRIBE_METHOD,
                RPC_UNSUBSCRIBE_METHOD,
                |params, pending, _tx, _| {
                    tracing::info!(
                        "Subscription '{}' requested with params: {:?}",
                        RPC_SUBSCRIBE_METHOD,
                        params
                    );

                    async move {
                        tracing::info!("Starting subscription handler execution");
                        match pending.accept().await {
                            Ok(sub) => {
                                tracing::info!("Subscription accepted successfully");
                                let _method = sub.method_name();
                                let _sub_id = sub.subscription_id();
                                for i in 0..usize::MAX {
                                    let r = JsonRawValue::from_string(i.to_string()).unwrap();
                                    if sub.send(r).await.is_err() {
                                        break;
                                    };
                                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                                }
                                tracing::info!("Completed sending all notifications");
                            }
                            Err(e) => tracing::error!(error = %e, "Failed to accept subscription"),
                        }

                        Ok(())
                    }
                },
            )
            .unwrap();

        module
    }

    fn build_test_axum_router() -> axum::Router<()> {
        axum::Router::new()
            .route("/", axum::routing::get(|| async { "hi" }))
            .route(
                "/slow",
                axum::routing::get(|| async {
                    tokio::time::sleep(SLOW_HANDLER_DURATION).await;
                    "too late"
                }),
            )
            .route(
                TX_SUBMISSION_PATH,
                // Reads the request body before it starts, as the real handler does.
                axum::routing::post(|_body: axum::body::Bytes| async {
                    tokio::time::sleep(SLOW_ACCEPT_DELAY).await;
                    "accepted"
                }),
            )
    }

    // Returns the shutdown controller used to stop the server.
    async fn build_and_start_test_server() -> (SocketAddr, RunnerShutdownController) {
        start_test_server_with_timeout(Duration::from_secs(30)).await
    }

    async fn start_test_server_with_timeout(
        request_timeout: Duration,
    ) -> (SocketAddr, RunnerShutdownController) {
        start_test_server(request_timeout, 10 * 1024 * 1024).await
    }

    async fn start_test_server(
        request_timeout: Duration,
        max_rpc_response_body_size: u32,
    ) -> (SocketAddr, RunnerShutdownController) {
        let methods = build_test_json_rpc();
        let axum_router = build_test_axum_router();
        let shutdown = RunnerShutdownController::new();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _ = start_http_server(
            listener,
            axum_router,
            methods,
            shutdown.clone(),
            CorsConfiguration::Restrictive,
            max_rpc_response_body_size,
            request_timeout,
            RpcAggregationConfig::standard(),
        )
        .await
        .unwrap();

        (addr, shutdown)
    }

    /// Posts a raw JSON-RPC request body over HTTP and returns the body of the response.
    async fn post_raw_rpc(addr: SocketAddr, body: &str) -> anyhow::Result<String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        stream
            .write_all(
                format!(
                    "POST /rpc HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await?;
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
            .await
            .expect("The server should answer the request before the test timeout")?;
        let (_headers, response_body) = response
            .split_once("\r\n\r\n")
            .ok_or_else(|| anyhow::anyhow!("Malformed HTTP response: {response}"))?;
        Ok(response_body.to_string())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_request_response() -> anyhow::Result<()> {
        let (addr, shutdown) = build_and_start_test_server().await;

        let ws_client = WsClientBuilder::default()
            .build(&format!("ws://{addr}/rpc"))
            .await?;

        for _ in 0..10 {
            let response = ws_client
                .request::<String, [u8; 0]>(RPC_READ_METHOD, [])
                .await?;

            assert_eq!(response, "hi");
        }
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_rpc_call_times_out() -> anyhow::Result<()> {
        let (addr, shutdown) = start_test_server_with_timeout(Duration::from_millis(100)).await;

        let ws_client = WsClientBuilder::default()
            .build(&format!("ws://{addr}/rpc"))
            .await?;

        let error = ws_client
            .request::<String, [u8; 0]>(RPC_SLOW_METHOD, [])
            .await
            .unwrap_err();
        let jsonrpsee::core::client::Error::Call(error) = error else {
            panic!("Expected a JSON-RPC error response, got: {error:?}");
        };
        assert_eq!(
            error.code(),
            rpc_timeout::REQUEST_TIMEOUT_CODE,
            "A call that runs past the request timeout should fail with the timeout error code"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_http_rpc_call_times_out() -> anyhow::Result<()> {
        let (addr, shutdown) = start_test_server_with_timeout(Duration::from_millis(100)).await;

        let http_client = jsonrpsee::http_client::HttpClientBuilder::default()
            .build(format!("http://{addr}/rpc"))?;

        let error = http_client
            .request::<String, [u8; 0]>(RPC_SLOW_METHOD, [])
            .await
            .unwrap_err();
        let jsonrpsee::core::client::Error::Call(error) = error else {
            panic!("Expected a JSON-RPC error response, got: {error:?}");
        };
        assert_eq!(
            error.code(),
            rpc_timeout::REQUEST_TIMEOUT_CODE,
            "An HTTP call that runs past the request timeout should fail with the timeout error code"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_rpc_call_with_huge_timeout() -> anyhow::Result<()> {
        // Too large to add to the current time.
        let (addr, shutdown) = start_test_server_with_timeout(Duration::MAX).await;

        let http_client = jsonrpsee::http_client::HttpClientBuilder::default()
            .build(format!("http://{addr}/rpc"))?;

        let response = http_client
            .request::<String, [u8; 0]>(RPC_READ_METHOD, [])
            .await?;
        assert_eq!(
            response, "hi",
            "A call should be served when the request timeout is too large to compute a deadline"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_http_rpc_batch_times_out_only_unfinished_calls() -> anyhow::Result<()> {
        let (addr, shutdown) = start_test_server_with_timeout(Duration::from_millis(100)).await;

        let http_client = jsonrpsee::http_client::HttpClientBuilder::default()
            .build(format!("http://{addr}/rpc"))?;
        let mut batch = jsonrpsee::core::params::BatchRequestBuilder::new();
        batch.insert(RPC_READ_METHOD, jsonrpsee::rpc_params![])?;
        batch.insert(RPC_SLOW_METHOD, jsonrpsee::rpc_params![])?;
        batch.insert(RPC_READ_METHOD, jsonrpsee::rpc_params![])?;

        let responses = http_client.batch_request::<String>(batch).await?;
        let results: Vec<Result<String, i32>> = responses
            .into_iter()
            .map(|entry| entry.map_err(|error| error.code()))
            .collect();
        assert_eq!(
            results,
            vec![
                Ok("hi".to_string()),
                Err(rpc_timeout::REQUEST_TIMEOUT_CODE),
                Err(rpc_timeout::REQUEST_TIMEOUT_CODE)
            ],
            "A batch that runs past the request timeout should keep the responses of finished calls and fail the others with the timeout error code"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_http_rpc_batch_tx_submission_is_not_timed_out() -> anyhow::Result<()> {
        let (addr, shutdown) = start_test_server_with_timeout(Duration::from_millis(100)).await;

        let http_client = jsonrpsee::http_client::HttpClientBuilder::default()
            .build(format!("http://{addr}/rpc"))?;
        let mut batch = jsonrpsee::core::params::BatchRequestBuilder::new();
        batch.insert(RPC_SLOW_TX_SUBMISSION_METHOD, jsonrpsee::rpc_params![])?;

        let responses = http_client.batch_request::<String>(batch).await?;
        let results: Vec<Result<String, i32>> = responses
            .into_iter()
            .map(|entry| entry.map_err(|error| error.code()))
            .collect();
        assert_eq!(
            results,
            vec![Ok("accepted".to_string())],
            "A transaction submission in a batch that runs past the request timeout should still get its response"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_http_rpc_batch_reports_malformed_entry() -> anyhow::Result<()> {
        let (addr, shutdown) = build_and_start_test_server().await;

        let response = post_raw_rpc(
            addr,
            r#"[{"foo":1},{"jsonrpc":"2.0","method":"test_hello","params":[],"id":1}]"#,
        )
        .await?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&response)?,
            serde_json::json!([
                { "jsonrpc": "2.0", "id": null, "error": { "code": -32600, "message": "Invalid request" } },
                { "jsonrpc": "2.0", "id": 1, "result": "hi" }
            ]),
            "A malformed batch entry should get an Invalid Request error, next to the responses of the other entries"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_http_rpc_batch_of_notifications_gets_no_responses() -> anyhow::Result<()> {
        let (addr, shutdown) = build_and_start_test_server().await;

        let response = post_raw_rpc(
            addr,
            r#"[{"jsonrpc":"2.0","method":"test_hello","params":[]},{"jsonrpc":"2.0","method":"test_hello","params":[]}]"#,
        )
        .await?;
        assert_eq!(
            response, "null",
            "A batch of only notifications should be acknowledged with `null`, not with a response for any entry"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_http_rpc_empty_batch_is_invalid_request() -> anyhow::Result<()> {
        let (addr, shutdown) = build_and_start_test_server().await;

        let response = post_raw_rpc(addr, "[]").await?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&response)?,
            serde_json::json!(
                { "jsonrpc": "2.0", "id": null, "error": { "code": -32600, "message": "Invalid request" } }
            ),
            "An empty batch should get a single Invalid Request error"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_http_rpc_batch_response_over_size_limit_fails() -> anyhow::Result<()> {
        // One response to `test_hello` is under 100 bytes, but four of them are over.
        let (addr, shutdown) = start_test_server(Duration::from_secs(30), 100).await;

        let response = post_raw_rpc(
            addr,
            r#"[{"jsonrpc":"2.0","method":"test_hello","params":[],"id":1},{"jsonrpc":"2.0","method":"test_hello","params":[],"id":2},{"jsonrpc":"2.0","method":"test_hello","params":[],"id":3},{"jsonrpc":"2.0","method":"test_hello","params":[],"id":4}]"#,
        )
        .await?;
        let response = serde_json::from_str::<serde_json::Value>(&response)?;
        assert_eq!(
            response["error"]["code"],
            serde_json::json!(jsonrpsee::types::error::TOO_BIG_BATCH_RESPONSE_CODE),
            "A batch whose responses exceed the response size limit should fail as a whole"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_rpc_tx_submission_is_not_timed_out() -> anyhow::Result<()> {
        let (addr, shutdown) = start_test_server_with_timeout(Duration::from_millis(100)).await;

        let http_client = jsonrpsee::http_client::HttpClientBuilder::default()
            .build(format!("http://{addr}/rpc"))?;

        let response = http_client
            .request::<String, [u8; 0]>(RPC_SLOW_TX_SUBMISSION_METHOD, [])
            .await?;
        assert_eq!(
            response, "accepted",
            "A transaction submission that runs past the request timeout should still get its response"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_slow_subscription_accept_is_not_timed_out() -> anyhow::Result<()> {
        let (addr, shutdown) = start_test_server_with_timeout(Duration::from_millis(100)).await;

        let ws_client = WsClientBuilder::default()
            .build(&format!("ws://{addr}/rpc"))
            .await?;

        let mut subscription = ws_client
            .subscribe::<u64, [u8; 0]>(
                RPC_SLOW_ACCEPT_SUBSCRIBE_METHOD,
                [],
                RPC_SLOW_ACCEPT_UNSUBSCRIBE_METHOD,
            )
            .await?;
        let first = tokio::time::timeout(Duration::from_secs(3), subscription.next())
            .await?
            .unwrap()?;
        assert_eq!(
            first, 1,
            "A subscription that accepts after the request timeout should still deliver notifications"
        );

        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_stalled_rpc_body_times_out() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (addr, shutdown) = start_test_server_with_timeout(Duration::from_millis(100)).await;

        // Announce a 100-byte body but send only part of it, and then stall.
        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        stream
            .write_all(
                b"POST /rpc HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"jsonrpc\":",
            )
            .await?;
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
            .await
            .expect("The server should answer a stalled body before the test timeout")?;

        let status_line = response.lines().next().unwrap_or_default();
        assert_eq!(
            status_line, "HTTP/1.1 500 Internal Server Error",
            "A JSON-RPC request whose body stalls past the request timeout should fail"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_rest_request_times_out() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (addr, shutdown) = start_test_server_with_timeout(Duration::from_millis(100)).await;

        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        stream
            .write_all(b"GET /slow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await?;
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
            .await
            .expect("The server should answer a slow REST request before the test timeout")?;

        let status_line = response.lines().next().unwrap_or_default();
        assert_eq!(
            status_line, "HTTP/1.1 504 Gateway Timeout",
            "A REST request that runs past the request timeout should fail with 504"
        );
        let body = response.split("\r\n\r\n").nth(1).unwrap_or_default();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(body)?,
            serde_json::json!({ "status": 504, "message": "Request timed out", "details": { "timeout_ms": 100 } }),
            "A REST timeout should use the same JSON error body as other REST errors"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_rest_tx_submission_is_not_timed_out() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (addr, shutdown) = start_test_server_with_timeout(Duration::from_millis(100)).await;

        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        stream
            .write_all(
                format!("POST {TX_SUBMISSION_PATH} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await?;
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
            .await
            .expect(
                "The server should answer the transaction submission before the test timeout",
            )?;

        let status_line = response.lines().next().unwrap_or_default();
        assert_eq!(
            status_line, "HTTP/1.1 200 OK",
            "A transaction submission that runs past the request timeout should still get its response"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_stalled_rest_tx_submission_body_times_out() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (addr, shutdown) = start_test_server_with_timeout(Duration::from_millis(100)).await;

        // Announce a 100-byte body but send only part of it, and then stall.
        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        stream
            .write_all(
                format!("POST {TX_SUBMISSION_PATH} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{{\"body\":")
                    .as_bytes(),
            )
            .await?;
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
            .await
            .expect("The server should answer a stalled body before the test timeout")?;

        let status_line = response.lines().next().unwrap_or_default();
        assert_eq!(
            status_line, "HTTP/1.1 408 Request Timeout",
            "A transaction submission whose body stalls past the request timeout should fail"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_slow_rest_tx_submission_body_times_out() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (addr, shutdown) = start_test_server_with_timeout(Duration::from_millis(100)).await;

        // Announce a large body and send it one byte at a time, more often than the request
        // timeout. The body never stalls for the timeout, but it cannot finish before the test
        // timeout.
        let stream = tokio::net::TcpStream::connect(addr).await?;
        let (mut reader, mut writer) = stream.into_split();
        writer
            .write_all(
                format!("POST {TX_SUBMISSION_PATH} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n{{")
                    .as_bytes(),
            )
            .await?;
        let trickle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(20));
            loop {
                interval.tick().await;
                // The server closes the connection after it responds, so a write can fail.
                if writer.write_all(b" ").await.is_err() {
                    break;
                }
            }
        });

        // Read until the server closes the connection. A write after the close can reset the
        // connection, so keep the bytes received before a read error.
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut buf = [0u8; 1024];
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => response.extend_from_slice(&buf[..n]),
                }
            }
        })
        .await
        .expect("The server should answer a slow body before the test timeout");
        trickle.abort();

        let response = String::from_utf8(response)?;
        let status_line = response.lines().next().unwrap_or_default();
        assert_eq!(
            status_line, "HTTP/1.1 408 Request Timeout",
            "A transaction submission whose body takes longer than the request timeout to arrive should fail with 408"
        );
        let body = response.split("\r\n\r\n").nth(1).unwrap_or_default();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(body)?,
            serde_json::json!({ "status": 408, "message": "Timed out waiting for the request body", "details": { "timeout_ms": 100 } }),
            "A body timeout should use the same JSON error body as other REST errors"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_rest_tx_submission_body_over_size_limit_fails() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        /// The default body size limit of axum extractors.
        const AXUM_DEFAULT_BODY_LIMIT: usize = 2 * 1024 * 1024;
        let (addr, shutdown) = build_and_start_test_server().await;

        // Send the whole body, so the server reads all of it before it responds.
        let body = vec![b' '; AXUM_DEFAULT_BODY_LIMIT + 1];
        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        stream
            .write_all(
                format!("POST {TX_SUBMISSION_PATH} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())
                    .as_bytes(),
            )
            .await?;
        stream.write_all(&body).await?;
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
            .await
            .expect("The server should answer an oversized body before the test timeout")?;

        let status_line = response.lines().next().unwrap_or_default();
        assert_eq!(
            status_line, "HTTP/1.1 413 Payload Too Large",
            "A transaction submission whose body is over the body size limit should fail with 413"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_subscription() -> anyhow::Result<()> {
        let (addr, shutdown) = build_and_start_test_server().await;

        let ws_client = WsClientBuilder::default()
            .build(&format!("ws://{addr}/rpc"))
            .await?;

        let mut subscription = ws_client
            .subscribe::<u64, [u8; 0]>(RPC_SUBSCRIBE_METHOD, [], RPC_UNSUBSCRIBE_METHOD)
            .await?;

        let numbers = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut numbers: Vec<u64> = vec![];
            for _ in 0..10 {
                let number: u64 = subscription.next().await.unwrap().unwrap();
                numbers.push(number);
            }
            numbers
        })
        .await?;
        subscription.unsubscribe().await?;
        assert_eq!(numbers, (0..10).collect::<Vec<u64>>());

        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_subscription_outlives_request_timeout() -> anyhow::Result<()> {
        let (addr, shutdown) = start_test_server_with_timeout(Duration::from_millis(100)).await;

        let ws_client = WsClientBuilder::default()
            .build(&format!("ws://{addr}/rpc"))
            .await?;

        let mut subscription = ws_client
            .subscribe::<u64, [u8; 0]>(RPC_SUBSCRIBE_METHOD, [], RPC_UNSUBSCRIBE_METHOD)
            .await?;

        // Notifications arrive every 10 ms, so 30 of them span about 3x the request timeout.
        let numbers = tokio::time::timeout(Duration::from_secs(3), async {
            let mut numbers: Vec<u64> = vec![];
            for _ in 0..30 {
                let number: u64 = subscription.next().await.unwrap().unwrap();
                numbers.push(number);
            }
            numbers
        })
        .await?;
        subscription.unsubscribe().await?;
        assert_eq!(
            numbers,
            (0..30).collect::<Vec<u64>>(),
            "The request timeout should not end a subscription"
        );

        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_binary_frames() -> anyhow::Result<()> {
        let (addr, shutdown) = build_and_start_test_server().await;

        // Connect using raw tungstenite client to send binary frames
        let (ws_stream, _) = connect_async(format!("ws://{addr}/rpc"))
            .await
            .expect("Failed to connect");
        let (mut write, mut read) = ws_stream.split();

        // Send a JSON-RPC request as binary frame
        let request = r#"{"jsonrpc":"2.0","method":"test_hello","params":[],"id":1}"#;
        write
            .send(TungsteniteMessage::Binary(
                request.as_bytes().to_vec().into(),
            ))
            .await?;

        // jsonrpsee accepts binary frames but responds in text format: https://github.com/paritytech/jsonrpsee/pull/374
        let response = read.next().await.expect("No response")?;
        let TungsteniteMessage::Text(response) = response else {
            panic!("Expected text response, got: {response:?}");
        };
        assert!(response.contains("\"result\":\"hi\""));

        shutdown.shutdown();
        Ok(())
    }

    /// Returns a JSON-RPC batch with `len` calls to [`RPC_READ_METHOD`].
    fn read_batch(len: usize) -> String {
        let calls: Vec<String> = (0..len)
            .map(|id| {
                format!(r#"{{"jsonrpc":"2.0","method":"{RPC_READ_METHOD}","params":[],"id":{id}}}"#)
            })
            .collect();
        format!("[{}]", calls.join(","))
    }

    /// Sends one text message on a new WebSocket connection and returns the error code of the
    /// response.
    async fn ws_error_code(addr: SocketAddr, message: String) -> anyhow::Result<i64> {
        let (ws_stream, _) = connect_async(format!("ws://{addr}/rpc")).await?;
        let (mut write, mut read) = ws_stream.split();
        write.send(TungsteniteMessage::Text(message.into())).await?;
        let response = read.next().await.expect("No response")?;
        let response: serde_json::Value = serde_json::from_str(response.to_text()?)?;
        Ok(response["error"]["code"]
            .as_i64()
            .unwrap_or_else(|| panic!("Expected an error response, got: {response}")))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_ws_batch_over_limit_is_rejected() -> anyhow::Result<()> {
        let (addr, shutdown) = build_and_start_test_server().await;

        let code = ws_error_code(addr, read_batch(MAX_BATCH_LEN as usize + 1)).await?;
        assert_eq!(
            code,
            i64::from(jsonrpsee::types::error::TOO_BIG_BATCH_REQUEST_CODE),
            "A WebSocket batch with more calls than the limit should be rejected"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_http_batch_over_limit_is_rejected() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (addr, shutdown) = build_and_start_test_server().await;

        let body = read_batch(MAX_BATCH_LEN as usize + 1);
        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        stream
            .write_all(
                format!(
                    "POST /rpc HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await?;
        let mut response = String::new();
        stream.read_to_string(&mut response).await?;
        let (_, response_body) = response
            .split_once("\r\n\r\n")
            .expect("The response should have a body");
        let response_body: serde_json::Value = serde_json::from_str(response_body)?;

        assert_eq!(
            response_body["error"]["code"].as_i64(),
            Some(i64::from(
                jsonrpsee::types::error::TOO_BIG_BATCH_REQUEST_CODE
            )),
            "An HTTP batch with more calls than the limit should be rejected"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_ws_message_over_size_limit_is_rejected() -> anyhow::Result<()> {
        let (addr, shutdown) = build_and_start_test_server().await;

        let message = " ".repeat(MAX_WS_MESSAGE_SIZE as usize + 1);
        let code = ws_error_code(addr, message).await?;
        assert_eq!(
            code,
            i64::from(jsonrpsee::types::error::OVERSIZED_REQUEST_CODE),
            "A WebSocket message larger than the limit should be rejected"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_ws_calls_in_flight_are_capped() -> anyhow::Result<()> {
        use std::sync::atomic::Ordering;

        let (addr, shutdown) = build_and_start_test_server().await;
        let cap = WS_MESSAGE_BUFFER_CAPACITY as usize;

        let (mut ws_stream, _) = connect_async(format!("ws://{addr}/rpc")).await?;
        for id in 0..cap * 2 {
            let call = format!(
                r#"{{"jsonrpc":"2.0","method":"{RPC_PARKED_METHOD}","params":[],"id":{id}}}"#
            );
            ws_stream
                .send(TungsteniteMessage::Text(call.into()))
                .await?;
        }

        tokio::time::timeout(Duration::from_secs(5), async {
            while PARKED_CALLS.load(Ordering::SeqCst) < cap {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("The server should start calls up to the in-flight cap");
        // We must wait to show that no more calls start. Without the cap, the remaining calls
        // start within milliseconds.
        tokio::time::sleep(Duration::from_millis(500)).await;

        assert_eq!(
            PARKED_CALLS.load(Ordering::SeqCst),
            cap,
            "A WebSocket connection should not start more calls than the in-flight cap"
        );

        // When the parked calls finish, the server reads the remaining calls and answers all.
        PARKED_CALLS_GATE.add_permits(cap * 2);
        for _ in 0..cap * 2 {
            let response = tokio::time::timeout(Duration::from_secs(5), ws_stream.next())
                .await?
                .expect("No response")?;
            let response: serde_json::Value = serde_json::from_str(response.to_text()?)?;
            assert_eq!(
                response["result"].as_str(),
                Some("released"),
                "Each call should succeed after the in-flight calls finish"
            );
        }
        assert_eq!(
            PARKED_CALLS.load(Ordering::SeqCst),
            cap * 2,
            "The server should start the remaining calls when in-flight calls finish"
        );
        shutdown.shutdown();
        Ok(())
    }

    /// Sends `message` on `ws_stream` and returns the parsed response.
    async fn ws_request(
        ws_stream: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        message: String,
    ) -> anyhow::Result<serde_json::Value> {
        ws_stream
            .send(TungsteniteMessage::Text(message.into()))
            .await?;
        let response = ws_stream.next().await.expect("No response")?;
        Ok(serde_json::from_str(response.to_text()?)?)
    }

    /// Returns the error code of each entry in a batch response.
    fn batch_error_codes(response: &serde_json::Value) -> Vec<Option<i64>> {
        response
            .as_array()
            .unwrap_or_else(|| panic!("Expected a batch response, got: {response}"))
            .iter()
            .map(|entry| entry["error"]["code"].as_i64())
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_ws_calls_over_rate_limit_are_rejected() -> anyhow::Result<()> {
        let (addr, shutdown) = build_and_start_test_server().await;
        let burst = WS_CALL_BURST as usize;

        let (mut ws_stream, _) = connect_async(format!("ws://{addr}/rpc")).await?;
        let first = ws_request(&mut ws_stream, read_batch(burst)).await?;
        assert_eq!(
            batch_error_codes(&first),
            vec![None; burst],
            "A batch the size of the burst should pass on a new connection"
        );
        // Refilling a whole burst takes 10 s, which is much longer than this test.
        let second = ws_request(&mut ws_stream, read_batch(burst)).await?;
        assert_eq!(
            batch_error_codes(&second),
            vec![Some(i64::from(rpc_rate_limit::RATE_LIMIT_CODE)); burst],
            "Each call of a batch over the rate limit should get the rate-limit error"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_ws_single_calls_over_rate_limit_are_rejected() -> anyhow::Result<()> {
        let (addr, shutdown) = build_and_start_test_server().await;
        let calls = 200;

        let (mut ws_stream, _) = connect_async(format!("ws://{addr}/rpc")).await?;
        ws_request(&mut ws_stream, read_batch(WS_CALL_BURST as usize)).await?;
        // One call refills every 10 ms, so the first of these calls can pass. We send them all
        // before we read a response, so all of them pass only if the server takes 2 s for them.
        for id in 0..calls {
            let call = format!(
                r#"{{"jsonrpc":"2.0","method":"{RPC_READ_METHOD}","params":[],"id":{id}}}"#
            );
            ws_stream
                .send(TungsteniteMessage::Text(call.into()))
                .await?;
        }
        let mut codes = Vec::with_capacity(calls);
        for _ in 0..calls {
            let response = ws_stream.next().await.expect("No response")?;
            let response: serde_json::Value = serde_json::from_str(response.to_text()?)?;
            codes.push(response["error"]["code"].as_i64());
        }

        assert!(
            codes.contains(&Some(i64::from(rpc_rate_limit::RATE_LIMIT_CODE))),
            "Single calls after the burst is spent should get the rate-limit error, got: {codes:?}"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_ws_notifications_are_not_rate_limited() -> anyhow::Result<()> {
        let (addr, shutdown) = build_and_start_test_server().await;
        let burst = WS_CALL_BURST as usize;
        let notification =
            format!(r#"{{"jsonrpc":"2.0","method":"{RPC_READ_METHOD}","params":[]}}"#);

        let (mut ws_stream, _) = connect_async(format!("ws://{addr}/rpc")).await?;
        // A batch of only notifications gets no response.
        ws_stream
            .send(TungsteniteMessage::Text(
                format!("[{}]", vec![notification; burst].join(",")).into(),
            ))
            .await?;
        let response = ws_request(&mut ws_stream, read_batch(burst)).await?;

        assert_eq!(
            batch_error_codes(&response),
            vec![None; burst],
            "Notifications should leave the whole burst for the calls after them"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_ws_unsubscription_in_rate_limited_batch_runs() -> anyhow::Result<()> {
        let (addr, shutdown) = build_and_start_test_server().await;
        let burst = WS_CALL_BURST as usize;

        let (mut ws_stream, _) = connect_async(format!("ws://{addr}/rpc")).await?;
        let subscribe = format!(
            r#"{{"jsonrpc":"2.0","method":"{RPC_SLOW_ACCEPT_SUBSCRIBE_METHOD}","params":[],"id":"subscribe"}}"#
        );
        let subscription_id = ws_request(&mut ws_stream, subscribe).await?["result"].clone();
        // The subscription sends one notification.
        ws_stream.next().await.expect("No notification")?;
        ws_request(&mut ws_stream, read_batch(burst)).await?;

        // Refilling the calls of this batch takes almost 10 s, which is much longer than this
        // test.
        let unsubscribe = format!(
            r#"{{"jsonrpc":"2.0","method":"{RPC_SLOW_ACCEPT_UNSUBSCRIBE_METHOD}","params":[{subscription_id}],"id":"unsubscribe"}}"#
        );
        let batch = read_batch(burst - 1).replacen('[', &format!("[{unsubscribe},"), 1);
        let response = ws_request(&mut ws_stream, batch).await?;

        let mut expected = vec![Some(i64::from(rpc_rate_limit::RATE_LIMIT_CODE)); burst];
        expected[0] = None;
        assert_eq!(
            batch_error_codes(&response),
            expected,
            "The unsubscription should run in a batch whose other calls are over the rate limit"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_ws_rate_limited_batch_reports_malformed_entry() -> anyhow::Result<()> {
        let (addr, shutdown) = build_and_start_test_server().await;
        let burst = WS_CALL_BURST as usize;

        let (mut ws_stream, _) = connect_async(format!("ws://{addr}/rpc")).await?;
        ws_request(&mut ws_stream, read_batch(burst)).await?;
        // Refilling the calls of this batch takes almost 10 s, which is much longer than this
        // test.
        let batch = read_batch(burst - 1).replacen('[', r#"[{"foo":1},"#, 1);
        let response = ws_request(&mut ws_stream, batch).await?;

        let mut expected = vec![Some(i64::from(rpc_rate_limit::RATE_LIMIT_CODE)); burst];
        expected[0] = Some(i64::from(jsonrpsee::types::error::INVALID_REQUEST_CODE));
        assert_eq!(
            batch_error_codes(&response),
            expected,
            "A malformed entry should get an Invalid Request error in a batch over the rate limit"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_ws_rate_limit_is_per_connection() -> anyhow::Result<()> {
        let (addr, shutdown) = build_and_start_test_server().await;
        let burst = WS_CALL_BURST as usize;

        let (mut first_stream, _) = connect_async(format!("ws://{addr}/rpc")).await?;
        ws_request(&mut first_stream, read_batch(burst)).await?;
        // A shared bucket would need 10 s to refill a whole burst for this connection.
        let (mut second_stream, _) = connect_async(format!("ws://{addr}/rpc")).await?;
        let response = ws_request(&mut second_stream, read_batch(burst)).await?;

        assert_eq!(
            batch_error_codes(&response),
            vec![None; burst],
            "A connection should not use the rate limit of another connection"
        );
        shutdown.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_ws_duplex() -> anyhow::Result<()> {
        tokio::time::timeout(std::time::Duration::from_secs(3), test_ws_duplex_inner()).await?
    }

    async fn test_ws_duplex_inner() -> anyhow::Result<()> {
        let (addr, shutdown) = build_and_start_test_server().await;

        let ws_client = WsClientBuilder::default()
            .build(&format!("ws://{addr}/rpc"))
            .await?;

        let mut subscription = ws_client
            .subscribe::<u64, [u8; 0]>(RPC_SUBSCRIBE_METHOD, [], RPC_UNSUBSCRIBE_METHOD)
            .await?;

        let number: u64 = subscription.next().await.unwrap().unwrap();
        assert_eq!(number, 0);

        let response = ws_client
            .request::<String, [u8; 0]>(RPC_READ_METHOD, [])
            .await?;
        assert_eq!(response, "hi");

        let number: u64 = subscription.next().await.unwrap().unwrap();
        assert_eq!(number, 1);

        let response = ws_client
            .request::<String, [u8; 0]>(RPC_READ_METHOD, [])
            .await?;
        assert_eq!(response, "hi");

        shutdown.shutdown();

        Ok(())
    }
}
