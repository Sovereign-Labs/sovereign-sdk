use std::collections::HashMap;
use std::marker::PhantomData;
use std::ops::Range;

use axum::extract::{Request, State, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{middleware, Extension};
use borsh::{BorshDeserialize, BorshSerialize};
use futures::StreamExt;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_with::serde_as;
use sov_db::schema::types::{BatchNumber, EventNumber, TxNumber};
use sov_modules_api::da::Time;
use sov_modules_api::rpc::LedgerStateProviderExt;
pub use sov_modules_api::ApiTxEffect as TxEffect;
use sov_modules_api::{EventModuleName, FullyBakedTx, RuntimeEventResponse};
use sov_rest_utils::errors::ReportableWsError;
use sov_rest_utils::errors::{
    self, database_error_response_500, internal_server_error_response_500, not_found_404,
};
use sov_rest_utils::{
    json_obj, preconfigured_router_layers, serve_generic_ws_subscription, ApiResult, ErrorObject,
    PageSelection, PaginatedResponse, Pagination, Path, Query, WsSubscriptionLimiter,
};
use sov_rollup_interface::common::{HexHash, HexString, SlotNumber};
use sov_rollup_interface::node::ledger_api::{
    AggregatedProofResponse, BatchIdAndOffset, BatchIdentifier, BatchResponse, EventIdentifier,
    FinalityStatus, IncludeChildren, ItemOrHash, LedgerStateProvider, QueryMode, SlotIdAndOffset,
    SlotIdentifier, SlotResponse, TxIdAndOffset, TxIdentifier, TxResponse,
};
use sov_rollup_interface::stf::{EventKey, TxReceiptContents};
use sov_shutdown::PrimaryShutdownController;

type PathMap = Path<HashMap<String, NumberOrHash>>;

/// Maximum value of `page[cursor]` accepted on the prefix path of `list_events`.
/// Bounds per-request work since the current implementation re-reads everything
/// from event 0 on every page. Until prefix iteration is pushed down into the
/// storage layer, deeper cursors are rejected with 400.
const PREFIX_MAX_START: u64 = 10_000;

/// Maximum cost of one prefix query on `list_events`. The cost is the number of
/// matching event keys multiplied by `page[cursor] + page[size]`, which is an
/// upper bound on the number of events read from the ledger for the request.
/// Requests with a larger cost are rejected with 400.
const PREFIX_MAX_EVENT_READS: u64 = 500;

/// Maximum number of transactions in a slot or batch returned with `children=1`.
/// Larger items are refused, so that the size of one response stays bounded.
const MAX_CHILDREN_TXS: u64 = 5_000;
/// Maximum number of events in a slot or batch returned with `children=1`.
const MAX_CHILDREN_EVENTS: u64 = 20_000;
/// Limits the `children=1` slot and batch reads that run at one time. Shared by
/// the REST routes and the slot WebSocket routes.
static CHILDREN_EXPANSION_PERMITS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// The number of transactions and events in a slot or batch.
#[derive(Debug, Clone, Copy)]
struct ChildrenCount {
    txs: u64,
    events: u64,
}

impl ChildrenCount {
    fn exceeds_limits(&self) -> bool {
        self.txs > MAX_CHILDREN_TXS || self.events > MAX_CHILDREN_EVENTS
    }
}

/// Error to be returned when our bespoke path captures parser fails.
fn bad_path_error(key: &str) -> Response {
    ErrorObject {
        status: StatusCode::BAD_REQUEST,
        message: "Bad request".to_string(),
        details: json_obj!({
            "error": format!("{} is missing or invalid", key),
        }),
    }
    .into_response()
}

/// Finds a specific path component in a [`PathMap`] of type [`NumberOrHash`].
#[allow(clippy::result_large_err)]
fn get_path_item(path_map: &PathMap, key: &str) -> Result<NumberOrHash, Response> {
    if let Some(value) = path_map.get(key) {
        Ok(*value)
    } else {
        Err(bad_path_error(key))
    }
}

/// Finds a specific path component in a [`PathMap`] of type [`u64`]. Used for
/// parsing offsets.
#[allow(clippy::result_large_err)]
fn get_path_number(path_map: &PathMap, key: &str) -> Result<u64, Response> {
    if let Some(value) = path_map.get(key).and_then(|value| value.as_u64()) {
        Ok(value)
    } else {
        Err(bad_path_error(key))
    }
}

/// Use [`LedgerRoutes::axum_router`] to instantiate an [`axum::Router`] for
/// a specific [`LedgerStateProvider`].
///
/// This `struct` simply serves as a grouping of generics to reduce code
/// verbosity.
pub struct LedgerRoutes<T, B, Tx, E> {
    phantom: PhantomData<(T, B, Tx, E)>,
}

#[derive(Clone)]
pub struct LedgerState<T: LedgerStateProvider + Clone + Send + Sync + 'static> {
    pub ledger: T,
    pub primary_shutdown: PrimaryShutdownController,
    pub ws_limiter: WsSubscriptionLimiter,
}

impl<T, B, TxReceipt, E> LedgerRoutes<T, B, TxReceipt, E>
where
    T: LedgerStateProviderExt + Clone + Send + Sync + 'static,
    B: serde::Serialize + DeserializeOwned + Clone + Send + Sync + 'static,
    TxReceipt: TxReceiptContents,
    E: EventModuleName
        + serde::Serialize
        + serde::de::DeserializeOwned
        + BorshSerialize
        + BorshDeserialize
        + Clone
        + Send
        + Sync
        + 'static,
{
    /// Returns an [`axum::Router`] that exposes ledger data.
    pub fn axum_router(
        ledger: T,
        primary_shutdown: PrimaryShutdownController,
        ws_limiter: WsSubscriptionLimiter,
    ) -> axum::Router<LedgerState<T>> {
        let state = LedgerState {
            ledger,
            primary_shutdown,
            ws_limiter,
        };
        let routes = axum::Router::<LedgerState<T>>::new()
            .route(
                "/aggregated-proofs/latest",
                get(Self::get_latest_aggregated_proof),
            )
            .route(
                "/aggregated-proofs/latest/ws",
                get(Self::subscribe_to_aggregated_proofs),
            )
            .route("/slots/latest/ws", get(Self::subscribe_to_head))
            .route("/slots/finalized/ws", get(Self::subscribe_to_finalized))
            .route(
                "/slots/latest/events/ws",
                get(Self::subscribe_to_slot_events),
            )
            .nest(
                "/slots/latest",
                Self::router_slot(state.clone()).route_layer(middleware::from_fn_with_state(
                    state.clone(),
                    Self::resolve_latest_slot,
                )),
            )
            .nest(
                "/slots/finalized",
                Self::router_slot(state.clone()).route_layer(middleware::from_fn_with_state(
                    state.clone(),
                    Self::resolve_finalized_slot,
                )),
            )
            .nest(
                "/slots/{slotId}",
                Self::router_slot(state.clone()).route_layer(middleware::from_fn_with_state(
                    state.clone(),
                    Self::resolve_slot_id,
                )),
            )
            .nest(
                "/batches/{batchId}",
                Self::router_batch(state.clone()).route_layer(middleware::from_fn_with_state(
                    state.clone(),
                    Self::resolve_batch_id,
                )),
            )
            .nest(
                "/txs/{txId}",
                Self::router_tx(state.clone()).route_layer(middleware::from_fn_with_state(
                    state.clone(),
                    Self::resolve_tx_id,
                )),
            )
            .route("/events", get(Self::list_events))
            .route("/events/by-key", get(Self::list_events_by_key))
            .route("/events/counts", get(Self::get_event_key_counts))
            .route("/events/latest", get(Self::get_latest_event))
            .nest(
                "/events/{eventId}",
                Self::router_event().route_layer(middleware::from_fn_with_state(
                    state,
                    Self::resolve_event_id,
                )),
            );
        preconfigured_router_layers(axum::Router::<LedgerState<T>>::new().nest("/ledger", routes))
    }

    // ROUTERS
    // -------
    // The following routers are not the typical routers that you'd find in
    // Axum examples. This is because they compose with each other through
    // nesting and layering to offer easy access to sub-resources using
    // nested routes, e.g.:
    //
    // - /slots/latest
    // - /slots/latest/batches/2
    // - /txs/0x1337/events/42

    fn router_slot(state: LedgerState<T>) -> axum::Router<LedgerState<T>> {
        axum::Router::new()
            .route("/", get(Self::get_slot))
            .nest(
                "/batches/{batchOffset}",
                Self::router_batch(state.clone()).layer(middleware::from_fn_with_state(
                    state.clone(),
                    Self::resolve_batch_offset,
                )),
            )
            .route("/events", get(Self::get_slot_events))
    }

    fn router_batch(state: LedgerState<T>) -> axum::Router<LedgerState<T>> {
        axum::Router::new().route("/", get(Self::get_batch)).nest(
            "/txs/{txOffset}",
            Self::router_tx(state.clone()).layer(middleware::from_fn_with_state(
                state.clone(),
                Self::resolve_tx_offset,
            )),
        )
    }

    fn router_tx(state: LedgerState<T>) -> axum::Router<LedgerState<T>> {
        axum::Router::new()
            .route("/", get(Self::get_tx))
            .route("/events", get(Self::get_tx_events))
            .nest(
                "/events/{eventOffset}",
                Self::router_event().layer(middleware::from_fn_with_state(
                    state,
                    Self::resolve_event_offset,
                )),
            )
    }

    fn router_event() -> axum::Router<LedgerState<T>> {
        axum::Router::new().route("/", get(Self::get_event))
    }

    // HANDLERS
    // --------
    // Most of these handlers rely on "extension" values set by the
    // middleware functions at different nesting levels. You'll need to
    // carefully inspect the routers to see how they are set.

    async fn get_slot(
        State(state): State<LedgerState<T>>,
        include_children_opt: Option<Query<IncludeChildren>>,
        Extension(slot_number): Extension<SlotNumber>,
    ) -> ApiResult<Slot<B, TxReceipt, E>> {
        let query_mode: QueryMode = include_children_opt.map(|q| q.0).unwrap_or_default().into();
        let _permit = if query_mode == QueryMode::Full {
            let count = Self::count_slot_children(&state.ledger, slot_number).await;
            Some(Self::rest_children_guard(count, "Slot", slot_number)?)
        } else {
            None
        };
        match state
            .ledger
            .get_slot_by_number::<B, TxReceipt, RuntimeEventResponse<E>>(slot_number, query_mode)
            .await
        {
            Ok(Some(slot_response)) => Ok(Slot::new(slot_response).into()),
            Ok(None) => Err(errors::not_found_404("Slot", slot_number)),
            Err(err) => Err(errors::database_error_response_500(err)),
        }
    }

    async fn get_slot_events(
        State(state): State<LedgerState<T>>,
        Extension(slot_number): Extension<SlotNumber>,
        event_key_prefix_opt: Option<Query<EventFilter>>,
    ) -> ApiResult<Vec<RuntimeEventResponse<E>>> {
        let filter = event_key_prefix_opt.map(|q| q.0.prefix.into());
        let events = state
            .ledger
            .get_filtered_slot_events::<B, TxReceipt, RuntimeEventResponse<E>>(
                &SlotIdentifier::Number(slot_number),
                filter,
            )
            .await
            .map_err(database_error_response_500)?;

        Ok(events.into())
    }

    async fn get_batch(
        State(state): State<LedgerState<T>>,
        include_children_opt: Option<Query<IncludeChildren>>,
        Extension(BatchNumber(batch_number)): Extension<BatchNumber>,
    ) -> ApiResult<Batch<B, TxReceipt, E>> {
        let query_mode: QueryMode = include_children_opt.map(|q| q.0).unwrap_or_default().into();
        let _permit = if query_mode == QueryMode::Full {
            let count =
                Self::count_batch_range_children(&state.ledger, batch_number, batch_number).await;
            Some(Self::rest_children_guard(count, "Batch", batch_number)?)
        } else {
            None
        };
        match state
            .ledger
            .get_batch_by_number::<B, TxReceipt, RuntimeEventResponse<E>>(batch_number, query_mode)
            .await
        {
            Ok(Some(batch_response)) => Ok(Batch::new(batch_response, batch_number).into()),
            Ok(None) => Err(errors::not_found_404("Batch", batch_number)),
            Err(err) => Err(errors::database_error_response_500(err)),
        }
    }

    /// Counts the transactions and events in batches `first..=last` with a fixed
    /// number of `Compact` reads. This works because transaction and event numbers
    /// are contiguous across the ledger. Returns `None` if an item is not found.
    async fn count_batch_range_children(
        ledger: &T,
        first: u64,
        last: u64,
    ) -> Result<Option<ChildrenCount>, T::Error> {
        let ids = [
            BatchIdentifier::Number(first),
            BatchIdentifier::Number(last),
        ];
        let batches = ledger
            .get_batches::<B, TxReceipt, RuntimeEventResponse<E>>(&ids, QueryMode::Compact)
            .await?;
        let [Some(first), Some(last)] = batches.as_slice() else {
            return Ok(None);
        };
        let txs = last.tx_range.end.saturating_sub(first.tx_range.start);
        if txs == 0 {
            return Ok(Some(ChildrenCount { txs, events: 0 }));
        }
        let ids = [
            TxIdentifier::Number(first.tx_range.start),
            TxIdentifier::Number(last.tx_range.end - 1),
        ];
        let txs_list = ledger
            .get_transactions::<TxReceipt, RuntimeEventResponse<E>>(&ids, QueryMode::Compact)
            .await?;
        let [Some(first_tx), Some(last_tx)] = txs_list.as_slice() else {
            return Ok(None);
        };
        let events = last_tx
            .event_range
            .end
            .saturating_sub(first_tx.event_range.start);
        Ok(Some(ChildrenCount { txs, events }))
    }

    /// Counts the transactions and events in a slot. Returns `None` if an item is not found.
    async fn count_slot_children(
        ledger: &T,
        slot_number: SlotNumber,
    ) -> Result<Option<ChildrenCount>, T::Error> {
        let Some(slot) = ledger
            .get_slot_by_number::<B, TxReceipt, RuntimeEventResponse<E>>(
                slot_number,
                QueryMode::Compact,
            )
            .await?
        else {
            return Ok(None);
        };
        if slot.batch_range.is_empty() {
            return Ok(Some(ChildrenCount { txs: 0, events: 0 }));
        }
        let range = slot.batch_range;
        Self::count_batch_range_children(ledger, range.start, range.end - 1).await
    }

    /// Refuses a `children=1` read of a slot or batch that is over the limits, or
    /// when all permits are in use. Otherwise returns a permit for the read.
    #[allow(clippy::result_large_err)]
    fn rest_children_guard(
        count: Result<Option<ChildrenCount>, T::Error>,
        resource: &str,
        id: impl std::fmt::Display,
    ) -> Result<tokio::sync::SemaphorePermit<'static>, Response> {
        let count = match count {
            Ok(Some(count)) => count,
            Ok(None) => return Err(not_found_404(resource, id)),
            Err(err) => return Err(database_error_response_500(err)),
        };
        if count.exceeds_limits() {
            return Err(errors::bad_request_400(
                "children=1 is not available for this item because it is too large. Request it without `children`.",
                format!(
                    "{resource} {id} has {} transactions and {} events; the limits are {MAX_CHILDREN_TXS} transactions and {MAX_CHILDREN_EVENTS} events",
                    count.txs, count.events
                ),
            ));
        }
        // The semaphore is never closed, so the only error is "no permit available".
        CHILDREN_EXPANSION_PERMITS.try_acquire().map_err(|_| {
            ErrorObject {
                status: StatusCode::SERVICE_UNAVAILABLE,
                message: "Too many children=1 requests are in progress. Try again, or request without `children`.".to_string(),
                details: json_obj!({}),
            }
            .into_response()
        })
    }

    /// Applies the `children=1` limits to one slot of a WebSocket subscription.
    /// Waits for a permit, because there is no request to refuse.
    async fn ws_children_guard(
        ledger: &T,
        slot_number: SlotNumber,
        query_mode: QueryMode,
    ) -> Result<Option<tokio::sync::SemaphorePermit<'static>>, WsLedgerError> {
        if query_mode != QueryMode::Full {
            return Ok(None);
        }
        let slot = slot_number.get();
        let count = match Self::count_slot_children(ledger, slot_number).await {
            Ok(Some(count)) => count,
            Ok(None) => return Err(WsLedgerError::SlotNotFound { slot }),
            Err(err) => {
                tracing::error!(error = %err, "Database error while counting slot children");
                return Err(WsLedgerError::SlotFetchFailed { slot });
            }
        };
        if count.exceeds_limits() {
            let (txs, events) = (count.txs, count.events);
            return Err(WsLedgerError::ChildrenLimitExceeded { slot, txs, events });
        }
        // The semaphore is never closed, so `acquire` does not fail and `ok()` drops no error.
        Ok(CHILDREN_EXPANSION_PERMITS.acquire().await.ok())
    }

    async fn get_tx(
        State(state): State<LedgerState<T>>,
        include_children_opt: Option<Query<IncludeChildren>>,
        Extension(TxNumber(tx_number)): Extension<TxNumber>,
    ) -> ApiResult<Transaction<TxReceipt, E>> {
        match state
            .ledger
            .get_tx_by_number::<TxReceipt, RuntimeEventResponse<E>>(
                tx_number,
                include_children_opt.map(|q| q.0).unwrap_or_default().into(),
            )
            .await
        {
            Ok(Some(tx_response)) => Ok(Transaction::new(tx_response, tx_number).into()),
            Ok(None) => Err(errors::not_found_404("Transaction", tx_number)),
            Err(err) => Err(errors::database_error_response_500(err)),
        }
    }

    async fn get_tx_events(
        State(state): State<LedgerState<T>>,
        Extension(TxNumber(tx_number)): Extension<TxNumber>,
        event_key_prefix_opt: Option<Query<EventFilter>>,
    ) -> ApiResult<Vec<RuntimeEventResponse<E>>> {
        match state
            .ledger
            .get_events_by_txn_number::<RuntimeEventResponse<E>>(tx_number)
            .await
        {
            Ok(events) => Ok(events
                .into_iter()
                .filter(|event| {
                    if let Some(prefix) = &event_key_prefix_opt {
                        event.key.starts_with(&prefix.prefix)
                    } else {
                        true
                    }
                })
                .collect::<Vec<_>>()
                .into()),
            Err(err) => Err(errors::database_error_response_500(err)),
        }
    }

    async fn get_event(
        State(state): State<LedgerState<T>>,
        Extension(EventNumber(event_number)): Extension<EventNumber>,
    ) -> ApiResult<RuntimeEventResponse<E>> {
        match state
            .ledger
            .get_event_by_number::<RuntimeEventResponse<E>>(event_number)
            .await
        {
            Ok(Some(event_response)) => Ok(event_response.into()),
            Ok(None) => Err(errors::not_found_404("Event", event_number)),
            Err(err) => Err(errors::database_error_response_500(err)),
        }
    }

    /// Events for one exact event key, oldest first.
    ///
    /// `EventByKey` is stored as `(EventKey, TxNumber, EventNumber)`, so an
    /// exact key is a contiguous range: this seeks once and reads only the page
    /// it returns. The `prefix` filter on `list_events` cannot do that — a
    /// string prefix is not a contiguous range, because the encoded key starts
    /// with its length — which is why that path needs a cursor bound and this
    /// one does not.
    ///
    /// `page[cursor]` is opaque: pass back the `next_cursor` of the previous
    /// page. It is the storage position of the first row not yet served, so
    /// resuming re-reads nothing and splits no transaction.
    async fn list_events_by_key(
        State(state): State<LedgerState<T>>,
        Query(query): Query<EventsByKeyQuery>,
    ) -> ApiResult<PaginatedResponse<RuntimeEventResponse<E>, String>> {
        let EventsByKeyQuery { key, pagination } = query;
        if key.is_empty() {
            return Err(errors::bad_request_400(
                "key must not be empty",
                "pass the exact event key, e.g. key=Bank/TokenTransferred",
            ));
        }
        let limit = pagination.size as usize;

        let cursor = match pagination.selection {
            PageSelection::First => None,
            PageSelection::Last => return Err(errors::not_implemented_501()),
            PageSelection::Next { cursor } => {
                // The store reports an undecodable cursor as an internal error
                // and answers a cursor issued for another key with an empty
                // page, so check both here and reject with 400 instead.
                const BAD_CURSOR: &str =
                    "page[cursor] must be the next_cursor of a previous page for this key";
                let bytes =
                    hex::decode(&cursor).map_err(|e| errors::bad_request_400(BAD_CURSOR, e))?;
                let (cursor_key, _, _): (EventKey, TxNumber, EventNumber) =
                    BorshDeserialize::try_from_slice(&bytes)
                        .map_err(|e| errors::bad_request_400(BAD_CURSOR, e))?;
                if cursor_key.inner().as_slice() != key.as_bytes() {
                    return Err(errors::bad_request_400(
                        BAD_CURSOR,
                        "the cursor was issued for a different key",
                    ));
                }
                Some(cursor)
            }
        };

        let page = state
            .ledger
            .get_events_by_key::<RuntimeEventResponse<E>>(&key, None, limit, cursor.as_deref())
            .await
            .map_err(errors::database_error_response_500)?;

        Ok(PaginatedResponse {
            items: page.events_response,
            next_cursor: page.next,
        }
        .into())
    }

    // TODO: we're going to want to start using range/iters
    // when retrieving events from ledger db.
    // With that in mind we're using cursor based pagination
    // so the implementation can be updated without changing the REST API interface.
    async fn list_events(
        State(state): State<LedgerState<T>>,
        pagination_opt: Option<Query<Pagination<String>>>,
        event_key_prefix_opt: Option<Query<EventFilter>>,
    ) -> ApiResult<Vec<RuntimeEventResponse<E>>> {
        let pagination = match pagination_opt {
            Some(Query(pagination)) => pagination,
            None => Default::default(),
        };
        let start = match pagination.selection {
            PageSelection::Next { cursor } => cursor
                .parse::<u64>()
                .map_err(|e| errors::bad_request_400("Cursor was not valid u64", e))?,
            PageSelection::First => 0,
            PageSelection::Last => return Err(errors::not_implemented_501()),
        };
        let limit = pagination.size as usize;

        if let Some(prefix) = event_key_prefix_opt
            .as_ref()
            .map(|q| q.0.prefix.as_str())
            .filter(|p| !p.is_empty())
        {
            // Bound the per-request work on the prefix path. Cost scales with
            // `start + limit` per matching key (see list_events_by_prefix), so an
            // unbounded cursor lets a client force the node to read and sort
            // arbitrarily large windows. Reject deep cursors until the prefix
            // iteration is pushed down into the storage layer.
            if start > PREFIX_MAX_START {
                return Err(errors::bad_request_400(
                    "prefix queries cannot paginate past this offset",
                    format!("page[cursor] must be <= {PREFIX_MAX_START} when prefix is set; use a more selective prefix to narrow results"),
                ));
            }
            let events = Self::list_events_by_prefix(&state.ledger, prefix, start, limit).await?;
            return Ok(events.into());
        }

        let end = start.saturating_add(limit as u64);
        let nums = (start..end)
            .map(EventIdentifier::Number)
            .collect::<Vec<_>>();
        let events = state
            .ledger
            .get_events::<RuntimeEventResponse<E>>(nums.as_slice())
            .await
            .map_err(errors::database_error_response_500)?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        Ok(events.into())
    }

    // Reads up to `start + limit` events for each event key that matches the
    // prefix, so the cost of a page is M * (start + limit) where M is the number of
    // matching keys. Requests with a cost above PREFIX_MAX_EVENT_READS return 400.
    // To serve deeper pages, push prefix iteration into LedgerStateProviderExt with
    // an opaque cursor so the cost becomes proportional to the answer size.
    async fn list_events_by_prefix(
        ledger: &T,
        prefix: &str,
        start: u64,
        limit: usize,
    ) -> Result<Vec<RuntimeEventResponse<E>>, Response> {
        let matching_keys = ledger
            .get_event_key_counts()
            .await
            .map_err(errors::database_error_response_500)?
            .into_iter()
            .map(|(key, _)| key)
            .filter(|key| key.starts_with(prefix))
            .collect::<Vec<_>>();

        let per_key_fetch = start.saturating_add(limit as u64);
        let cost = (matching_keys.len() as u64).saturating_mul(per_key_fetch);
        if cost > PREFIX_MAX_EVENT_READS {
            return Err(errors::bad_request_400(
                "prefix query reads too many events",
                format!(
                    "the prefix matches {} event keys and page[cursor] + page[size] is {per_key_fetch}; \
                     their product must be <= {PREFIX_MAX_EVENT_READS}; use a more selective prefix, \
                     a smaller page[size] or a smaller page[cursor]",
                    matching_keys.len()
                ),
            ));
        }

        let mut events = Vec::new();
        for event_key in matching_keys {
            let mut response = ledger
                .get_events_by_key::<RuntimeEventResponse<E>>(
                    &event_key,
                    None,
                    per_key_fetch as usize,
                    None,
                )
                .await
                .map_err(errors::database_error_response_500)?
                .events_response;
            events.append(&mut response);
        }

        events.sort_by_key(|event| event.number);
        let cut = events.partition_point(|event| event.number < start);
        events.drain(..cut);
        events.truncate(limit);
        Ok(events)
    }

    async fn get_latest_event(
        State(state): State<LedgerState<T>>,
    ) -> ApiResult<RuntimeEventResponse<E>> {
        let event_number = state
            .ledger
            .get_latest_event_number()
            .await
            .map_err(errors::database_error_response_500)?
            .ok_or_else(|| errors::not_found_404("Event", "latest"))?;
        let event = state
            .ledger
            .get_event_by_number::<RuntimeEventResponse<E>>(event_number)
            .await
            .map_err(errors::database_error_response_500)?
            .ok_or_else(|| errors::not_found_404("Event", event_number))?;
        Ok(event.into())
    }

    async fn get_event_key_counts(
        State(state): State<LedgerState<T>>,
    ) -> ApiResult<HashMap<String, u64>> {
        match state.ledger.get_event_key_counts().await {
            Ok(counts) => Ok(counts.into_iter().collect::<HashMap<_, _>>().into()),
            Err(err) => Err(errors::database_error_response_500(err)),
        }
    }

    // ENTITY ID RESOLVERS
    // -------------------
    // These are middleware functions that resolve the entity ID (i.e.
    // numbers) or the "root" entity, given its hash or number.

    async fn resolve_latest_slot(
        State(state): State<LedgerState<T>>,
        mut request: Request,
        next: Next,
    ) -> Result<Response, Response> {
        let latest_slot = state
            .ledger
            .get_head_slot_number()
            .await
            .map_err(database_error_response_500)?;

        request.extensions_mut().insert(latest_slot);
        Ok(next.run(request).await)
    }

    async fn resolve_finalized_slot(
        State(state): State<LedgerState<T>>,
        mut request: Request,
        next: Next,
    ) -> Result<Response, Response> {
        let finalized_slot = state
            .ledger
            .get_latest_finalized_slot_number()
            .await
            .map_err(database_error_response_500)?;

        request.extensions_mut().insert(finalized_slot);
        Ok(next.run(request).await)
    }

    async fn resolve_slot_id(
        State(state): State<LedgerState<T>>,
        path_values: PathMap,
        mut request: Request,
        next: Next,
    ) -> Result<Response, Response> {
        let identifier = match get_path_item(&path_values, "slotId")? {
            NumberOrHash::Number(number) => SlotIdentifier::Number(SlotNumber::new(number)),
            NumberOrHash::Hash(hash) => SlotIdentifier::Hash(hash.0),
        };

        let slot_number = state
            .ledger
            .resolve_slot_identifier(&identifier)
            .await
            .map_err(database_error_response_500)?
            // TODO: 404s should *NOT* be generated with entity IDs set to
            // "unknown", it's bad UX. Unfortunately, we need the identifier to
            // implement `ToString`, and the identifier types that we're using
            // at the time of writing don't. While we could map them into
            // `NumberOrHash` just for better error messaging, it will
            // complicate the code. Once we remove JSON-RPC identifier types, we
            // can remove this workaround and do the right thing.
            .ok_or_else(|| not_found_404("Slot", "unknown"))?;

        request.extensions_mut().insert(slot_number);
        Ok(next.run(request).await)
    }

    async fn resolve_batch_id(
        path_values: PathMap,
        State(state): State<LedgerState<T>>,
        mut request: Request,
        next: Next,
    ) -> Result<Response, Response> {
        let identifier = match get_path_item(&path_values, "batchId")? {
            NumberOrHash::Number(number) => BatchIdentifier::Number(number),
            NumberOrHash::Hash(hash) => BatchIdentifier::Hash(hash.0),
        };
        let batch_number = state
            .ledger
            .resolve_batch_identifier(&identifier)
            .await
            .map_err(database_error_response_500)?
            .ok_or_else(|| not_found_404("Batch", "unknown"))?;

        request.extensions_mut().insert(BatchNumber(batch_number));
        Ok(next.run(request).await)
    }

    async fn resolve_tx_id(
        State(state): State<LedgerState<T>>,
        path_values: PathMap,
        mut request: Request,
        next: Next,
    ) -> Result<Response, Response> {
        let identifier = match get_path_item(&path_values, "txId")? {
            NumberOrHash::Number(number) => TxIdentifier::Number(number),
            NumberOrHash::Hash(hash) => TxIdentifier::Hash(hash.0),
        };
        let tx_number = state
            .ledger
            .resolve_tx_identifier(&identifier)
            .await
            .map_err(database_error_response_500)?
            .ok_or_else(|| not_found_404("Transaction", "unknown"))?;

        request.extensions_mut().insert(TxNumber(tx_number));
        Ok(next.run(request).await)
    }

    async fn resolve_event_id(
        State(state): State<LedgerState<T>>,
        path_values: PathMap,
        mut request: Request,
        next: Next,
    ) -> Result<Response, Response> {
        // Events can't be resolved by hash, only by number.
        let identifier = EventIdentifier::Number(get_path_number(&path_values, "eventId")?);

        let event_number = state
            .ledger
            .resolve_event_identifier(&identifier)
            .await
            .map_err(database_error_response_500)?
            .ok_or_else(|| not_found_404("Event", "unknown"))?;

        request.extensions_mut().insert(EventNumber(event_number));
        Ok(next.run(request).await)
    }

    // ENTITY ID RESOLVERS BY OFFSET
    // -----------------------------
    // These are middleware functions that resolve some entity ID based on
    // the parent entity ID and the child's offset.
    //
    // No need for a resolved by offset for slots, because they have no
    // parent entity.

    async fn resolve_batch_offset(
        State(state): State<LedgerState<T>>,
        path_values: PathMap,
        Extension(slot_number): Extension<SlotNumber>,
        mut request: Request,
        next: Next,
    ) -> Result<Response, Response> {
        let batch_offset = get_path_number(&path_values, "batchOffset")?;

        let identifier = BatchIdentifier::SlotIdAndOffset(SlotIdAndOffset {
            slot_id: SlotIdentifier::Number(slot_number),
            offset: batch_offset,
        });
        let batch_number = state
            .ledger
            .resolve_batch_identifier(&identifier)
            .await
            .map_err(database_error_response_500)?
            .ok_or_else(|| not_found_404("Batch", batch_offset))?;

        request.extensions_mut().insert(BatchNumber(batch_number));
        Ok(next.run(request).await)
    }

    async fn resolve_tx_offset(
        State(state): State<LedgerState<T>>,
        path_values: PathMap,
        Extension(batch_number): Extension<BatchNumber>,
        mut request: Request,
        next: Next,
    ) -> Result<Response, Response> {
        let tx_offset = get_path_number(&path_values, "txOffset")?;
        let identifier = TxIdentifier::BatchIdAndOffset(BatchIdAndOffset {
            batch_id: BatchIdentifier::Number(batch_number.0),
            offset: tx_offset,
        });

        let tx_number = state
            .ledger
            .resolve_tx_identifier(&identifier)
            .await
            .map_err(database_error_response_500)?
            .ok_or_else(|| not_found_404("Transaction", tx_offset))?;

        request.extensions_mut().insert(TxNumber(tx_number));
        Ok(next.run(request).await)
    }

    async fn resolve_event_offset(
        State(state): State<LedgerState<T>>,
        path_values: PathMap,
        Extension(tx_number): Extension<TxNumber>,
        mut request: Request,
        next: Next,
    ) -> Result<Response, Response> {
        let event_offset = get_path_number(&path_values, "eventOffset")?;
        let identifier = EventIdentifier::TxIdAndOffset(TxIdAndOffset {
            tx_id: TxIdentifier::Number(tx_number.0),
            offset: event_offset,
        });
        let event_number = state
            .ledger
            .resolve_event_identifier(&identifier)
            .await
            .map_err(database_error_response_500)?
            .ok_or_else(|| not_found_404("Event", event_offset))?;

        request.extensions_mut().insert(EventNumber(event_number));
        Ok(next.run(request).await)
    }

    async fn get_latest_aggregated_proof(
        State(state): State<LedgerState<T>>,
    ) -> ApiResult<AggregatedProof> {
        let latest_proof: AggregatedProof = state
            .ledger
            .get_latest_aggregated_proof()
            .await
            .map_err(database_error_response_500)?
            .ok_or_else(|| not_found_404("Aggregated proof", "latest"))?
            .try_into()
            .map_err(internal_server_error_response_500)?;

        Ok(latest_proof.into())
    }

    // SUBSCRIPTIONS
    // -------------

    async fn subscribe_to_slot_events(
        State(state): State<LedgerState<T>>,
        event_key_prefix_opt: Option<Query<EventFilter>>,
        ws: WebSocketUpgrade,
    ) -> impl IntoResponse {
        ws.on_upgrade(|socket| async move {
            let subscription = state
                .ledger
                .subscribe_slots()
                .then(|slot_num| {
                    let ledger = state.ledger.clone();
                    let filter = event_key_prefix_opt
                        .as_ref()
                        .map(|q| q.0.prefix.as_bytes().to_vec());
                    async move {
                        let Ok(events) = ledger
                            .get_filtered_slot_events::<B, TxReceipt, RuntimeEventResponse<E>>(
                                &SlotIdentifier::Number(slot_num),
                                filter,
                            )
                            .await
                        else {
                            return Err(WsLedgerError::SlotFetchFailed {
                                slot: slot_num.get(),
                            });
                        };

                        Ok(SlotEvents {
                            slot_number: slot_num.get(),
                            events,
                        })
                    }
                })
                .boxed();

            serve_generic_ws_subscription(
                socket,
                subscription,
                state.primary_shutdown.clone(),
                &state.ws_limiter,
            )
            .await;
        })
    }

    async fn subscribe_to_aggregated_proofs(
        State(state): State<LedgerState<T>>,
        ws: WebSocketUpgrade,
    ) -> impl IntoResponse {
        ws.on_upgrade(|socket| async move {
            let subscription = state.ledger.subscribe_proof_saved().map(|data| {
                AggregatedProof::try_from(data).map_err(|e| {
                    tracing::error!(
                        error = %e,
                        "Error converting aggregated proof to REST API representation"
                    );
                    WsLedgerError::AggregatedProofConvertFailed
                })
            });
            serve_generic_ws_subscription(
                socket,
                subscription,
                state.primary_shutdown.clone(),
                &state.ws_limiter,
            )
            .await;
        })
    }

    async fn subscribe_to_head(
        State(state): State<LedgerState<T>>,
        maybe_query: Option<Query<IncludeChildren>>,
        ws: WebSocketUpgrade,
    ) -> impl IntoResponse {
        let query_mode: QueryMode = if let Some(mode) = maybe_query {
            mode.0.into()
        } else {
            QueryMode::Compact
        };
        let ledger = state.ledger;

        ws.on_upgrade(move |socket| async move {
            let subscription = ledger
                .subscribe_slots()
                .then(|slot_num| {
                    let ledger = ledger.clone();
                    async move {
                        let _permit =
                            Self::ws_children_guard(&ledger, slot_num, query_mode).await?;
                        let Ok(Some(slot)) = ledger
                            .get_slot_by_number::<B, TxReceipt, RuntimeEventResponse<E>>(
                                slot_num, query_mode,
                            )
                            .await
                        else {
                            return Err(WsLedgerError::SlotNotFound {
                                slot: slot_num.get(),
                            });
                        };
                        Ok(Slot::<B, TxReceipt, E>::new(slot))
                    }
                })
                .boxed();

            serve_generic_ws_subscription(
                socket,
                subscription,
                state.primary_shutdown.clone(),
                &state.ws_limiter,
            )
            .await;
        })
    }

    async fn subscribe_to_finalized(
        State(state): State<LedgerState<T>>,
        maybe_query: Option<Query<IncludeChildren>>,
        ws: WebSocketUpgrade,
    ) -> impl IntoResponse {
        let query_mode: QueryMode = if let Some(mode) = maybe_query {
            mode.0.into()
        } else {
            QueryMode::Compact
        };
        let ledger = state.ledger;

        ws.on_upgrade(move |socket| async move {
            let initial_slot = match ledger.get_latest_finalized_slot_number().await {
                Ok(s) => s,
                Err(error) => {
                    // There always should be the latest finalized slot number,
                    // Unless there's a problem with storage.
                    tracing::error!(
                        error = error.to_string(),
                        "Error fetch latest finalized slot number"
                    );
                    return;
                }
            };

            let subscription = ledger
                .subscribe_finalized_slots()
                .scan(
                    initial_slot,
                    move |last_notified_slot, incoming_slot_num| {
                        tracing::trace!(
                            %last_notified_slot,
                            %incoming_slot_num,
                            "Incoming finalized slot number in WebSocket handler"
                        );
                        let old_last = *last_notified_slot;
                        // Not ideal, since slot results with an error won't get re-notified.
                        // An incoming slot is going to be included in the notification.
                        *last_notified_slot = incoming_slot_num.saturating_add(1);

                        let ledger = ledger.clone();
                        async move {
                            tracing::trace!(
                                from = %old_last,
                                up_to_inc = %incoming_slot_num,
                                "Created lazy websocket notification stream for finalized slots"
                            );
                            Some(
                                futures::stream::iter(old_last.range_inclusive(incoming_slot_num))
                                    .then(move |slot_number| {
                                        let ledger = ledger.clone();
                                        async move {
                                            let _permit = Self::ws_children_guard(
                                                &ledger,
                                                slot_number,
                                                query_mode,
                                            )
                                            .await?;
                                            let slot_result = match ledger
                                                .get_slot_by_number::<
                                                    B,
                                                    TxReceipt,
                                                    RuntimeEventResponse<E>,
                                                >(slot_number, query_mode)
                                                .await
                                            {
                                                Ok(Some(slot)) => {
                                                    Ok(Slot::<B, TxReceipt, E>::new(slot))
                                                }
                                                Ok(None) => Err(WsLedgerError::SlotNotFound {
                                                    slot: slot_number.get(),
                                                }),
                                                Err(err) => {
                                                    tracing::error!(
                                                        error = %err,
                                                        "Database error while fetching slot by number"
                                                    );
                                                    Err(WsLedgerError::SlotFetchFailed {
                                                        slot: slot_number.get(),
                                                    })
                                                }
                                            };
                                            tracing::trace!(
                                                %slot_number,
                                                "Prepared slot result for sending to websocket"
                                            );
                                            slot_result
                                        }
                                    })
                                    .boxed(),
                            )
                        }
                    },
                )
                .flatten()
                .boxed();

            serve_generic_ws_subscription(
                socket,
                subscription,
                state.primary_shutdown.clone(),
                &state.ws_limiter,
            )
            .await;
        })
    }
}

#[derive(Debug)]
enum WsLedgerError {
    SlotFetchFailed { slot: u64 },
    AggregatedProofConvertFailed,
    SlotNotFound { slot: u64 },
    ChildrenLimitExceeded { slot: u64, txs: u64, events: u64 },
}

impl ReportableWsError for WsLedgerError {
    fn to_json(&self) -> String {
        serde_json::to_string(&match self {
            WsLedgerError::SlotFetchFailed { slot } => json_obj!({
                "error": "INTERNAL_SERVER_ERROR",
                "description": "Encountered an unexpected error while fetching slot data",
                "details": {
                    "slot_number": *slot,
                },
            }),
            WsLedgerError::AggregatedProofConvertFailed => json_obj!({
                "error": "INTERNAL_SERVER_ERROR",
                "description": "Failed to convert proof to REST API representation",
                "details": {},
            }),
            WsLedgerError::SlotNotFound { slot } => json_obj!({
                "error": "NOT_FOUND",
                "description": format!("Slot with number {slot} does not exist"),
                "details": {
                    "slot_number": *slot,
                },
            }),
            WsLedgerError::ChildrenLimitExceeded { slot, txs, events } => json_obj!({
                "error": "PAYLOAD_TOO_LARGE",
                "description": format!("Slot {slot} is too large to send with children=1. Request it without `children`."),
                "details": {
                    "slot_number": *slot,
                    "txs": *txs,
                    "events": *events,
                    "max_txs": MAX_CHILDREN_TXS,
                    "max_events": MAX_CHILDREN_EVENTS,
                },
            }),
        })
        .expect(
            "Failed to serialize WsLedgerError literal to JSON. This is a bug, please report it.",
        )
    }

    /// The subscription continues after a slot that is over the `children=1` limits.
    fn is_recoverable(&self) -> bool {
        matches!(self, WsLedgerError::ChildrenLimitExceeded { .. })
    }
}

#[derive(Deserialize)]
struct EventFilter {
    prefix: String,
}

/// Query string of `list_events_by_key`: the exact event key plus pagination.
///
/// Pagination is parsed only when a `page*` parameter is present, so a bare
/// `?key=...` gets the default first page while a malformed `page[size]` or a
/// `page=next` without a cursor is rejected. `Option<Query<Pagination>>` cannot
/// make that distinction: it maps every parse failure to `None`.
struct EventsByKeyQuery {
    key: String,
    pagination: Pagination<String>,
}

impl<'de> Deserialize<'de> for EventsByKeyQuery {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{Error, IntoDeserializer};

        let mut params = <HashMap<String, String> as Deserialize>::deserialize(deserializer)?;
        let key = params
            .remove("key")
            .ok_or_else(|| D::Error::missing_field("key"))?;
        let pagination = if params
            .keys()
            .any(|param| param == "page" || param.starts_with("page["))
        {
            <Pagination<String> as Deserialize>::deserialize(params.into_deserializer())
                .map_err(|e: serde::de::value::Error| D::Error::custom(e))?
        } else {
            Pagination::default()
        };
        Ok(Self { key, pagination })
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct SlotEvents<E> {
    slot_number: u64,
    events: Vec<RuntimeEventResponse<E>>,
}

#[serde_with::serde_as]
#[derive(
    Debug, Copy, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, derive_more::Display,
)]
#[serde(untagged)]
enum NumberOrHash {
    Number(#[serde_as(as = "serde_with::DisplayFromStr")] u64),
    Hash(HexHash),
}

impl NumberOrHash {
    fn as_u64(&self) -> Option<u64> {
        match self {
            NumberOrHash::Number(number) => Some(*number),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename = "slot",
    bound = "B: Serialize + DeserializeOwned, TxReceipt: TxReceiptContents, E: Serialize + DeserializeOwned"
)]
struct Slot<B, TxReceipt: TxReceiptContents, E> {
    pub number: u64,
    pub hash: HexHash,
    pub state_root: HexString,
    pub batch_range: Range<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batches: Option<Vec<Batch<B, TxReceipt, E>>>,
    pub finality_status: FinalityStatus,
    pub timestamp: Time,
}

impl<B, TxReceipt: TxReceiptContents, E> Slot<B, TxReceipt, E> {
    fn new(slot: SlotResponse<B, TxReceipt, RuntimeEventResponse<E>>) -> Self {
        let batches = match slot.batches {
            Some(batches) => {
                let mut output = vec![];
                let mut failed_conversion = false;
                for (offset, batch) in batches.into_iter().enumerate() {
                    if let ItemOrHash::Full(batch) = batch {
                        output.push(Batch::new(batch, slot.batch_range.start + offset as u64));
                    } else {
                        failed_conversion = true;
                        break;
                    }
                }
                if failed_conversion {
                    None
                } else {
                    Some(output)
                }
            }
            None => None,
        };

        Self {
            number: slot.number,
            hash: HexHash::new(slot.hash),
            state_root: HexString(slot.state_root),
            batch_range: slot.batch_range,
            batches,
            finality_status: slot.finality_status,
            timestamp: slot.timestamp,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename = "batch",
    bound = "B: Serialize + DeserializeOwned, TxReceipt: TxReceiptContents, E: Serialize + DeserializeOwned"
)]
struct Batch<B, TxReceipt: TxReceiptContents, E> {
    pub number: u64,
    pub hash: HexHash,
    pub tx_range: Range<u64>,
    pub receipt: B,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub txs: Option<Vec<Transaction<TxReceipt, E>>>,
    pub slot_number: SlotNumber,
}

impl<B, TxReceipt: TxReceiptContents, E> Batch<B, TxReceipt, E> {
    fn new(batch: BatchResponse<B, TxReceipt, RuntimeEventResponse<E>>, number: u64) -> Self {
        let txs = match batch.txs {
            Some(txs) => {
                let mut output = vec![];
                let mut failed_conversion = false;
                for (offset, tx) in txs.into_iter().enumerate() {
                    if let ItemOrHash::Full(tx) = tx {
                        output.push(Transaction::new(tx, batch.tx_range.start + offset as u64));
                    } else {
                        failed_conversion = true;
                        break;
                    }
                }
                if failed_conversion {
                    None
                } else {
                    Some(output)
                }
            }
            None => None,
        };
        Self {
            number,
            hash: HexHash::new(batch.hash),
            tx_range: batch.tx_range,
            receipt: batch.receipt,
            txs,
            slot_number: batch.slot_number,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename = "tx",
    bound = "TxReceipt: TxReceiptContents, E: Serialize + DeserializeOwned"
)]
struct Transaction<TxReceipt: TxReceiptContents, E> {
    pub number: u64,
    pub hash: HexHash,
    pub event_range: Range<u64>,
    pub body: FullyBakedTx,
    pub receipt: TxEffect<TxReceipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<Vec<RuntimeEventResponse<E>>>,
    pub batch_number: u64,
}

impl<TxReceipt: TxReceiptContents, E> Transaction<TxReceipt, E> {
    fn new(tx: TxResponse<TxReceipt, RuntimeEventResponse<E>>, number: u64) -> Self {
        Self {
            number,
            hash: HexHash::new(tx.hash),
            event_range: tx.event_range,
            body: tx.body.unwrap_or_default(),
            receipt: tx.receipt.into(),
            events: tx.events,
            batch_number: tx.batch_number,
        }
    }
}

// This type supplies the JSON API representation of [`AggregatedProofResponse`].
#[serde_as]
#[derive(Debug, PartialEq, Eq, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename = "aggregatedProof")]
struct AggregatedProof {
    #[serde_as(as = "serde_with::base64::Base64")]
    pub proof: Vec<u8>,
}

impl TryFrom<AggregatedProofResponse> for AggregatedProof {
    type Error = anyhow::Error;

    fn try_from(value: AggregatedProofResponse) -> Result<Self, Self::Error> {
        let proof: Vec<u8> = value.proof.raw_aggregated_proof.to_vec();
        Ok(Self { proof })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_or_hash_to_string() {
        assert_eq!(NumberOrHash::Number(0).to_string(), "0");
        assert_eq!(
            NumberOrHash::Hash(HexHash::new([0; 32])).to_string(),
            "0x0000000000000000000000000000000000000000000000000000000000000000",
        );
    }

    type TestRoutes = LedgerRoutes<
        sov_db::ledger_db::LedgerDb,
        i32,
        sov_test_utils::TestTxReceiptContents,
        sov_test_utils::runtime::TestOptimisticRuntimeEvent<sov_test_utils::TestSpec>,
    >;

    /// Builds a ledger with the simple test data. The routes are called directly, because
    /// these tests use the permits of this build of the crate.
    async fn simple_ledger_state(
        dir: &tempfile::TempDir,
    ) -> (LedgerState<sov_db::ledger_db::LedgerDb>, SlotNumber) {
        let mut storage_manager =
            sov_test_utils::storage::SimpleLedgerStorageManager::new(dir.path());
        let reader = storage_manager.create_ledger_storage();
        let ledger = sov_db::ledger_db::LedgerDb::with_reader(reader).unwrap();
        let data = sov_test_utils::ledger_db::materialize_simple_ledger_db_data(&ledger)
            .await
            .unwrap();
        ledger.send_notifications();
        storage_manager.commit(&data);
        let head = ledger.get_head_slot_number().await.unwrap();
        let state = LedgerState {
            ledger,
            primary_shutdown: PrimaryShutdownController::new(),
            ws_limiter: WsSubscriptionLimiter::default(),
        };
        (state, head)
    }

    fn children() -> Option<Query<IncludeChildren>> {
        Some(Query(IncludeChildren::new(true)))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_slot_with_children_returns_503_when_no_permit() {
        let dir = tempfile::tempdir().unwrap();
        let (state, head) = simple_ledger_state(&dir).await;
        let _all_permits = CHILDREN_EXPANSION_PERMITS.acquire_many(4).await.unwrap();

        let result = TestRoutes::get_slot(State(state), children(), Extension(head)).await;
        assert_eq!(
            result.err().map(|response| response.status()),
            Some(StatusCode::SERVICE_UNAVAILABLE)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_slot_without_children_needs_no_permit() {
        let dir = tempfile::tempdir().unwrap();
        let (state, head) = simple_ledger_state(&dir).await;
        let _all_permits = CHILDREN_EXPANSION_PERMITS.acquire_many(4).await.unwrap();

        let result = TestRoutes::get_slot(State(state), None, Extension(head)).await;
        assert_eq!(result.err().map(|response| response.status()), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_slot_with_children_releases_permit() {
        let dir = tempfile::tempdir().unwrap();
        let (state, head) = simple_ledger_state(&dir).await;

        let result = TestRoutes::get_slot(State(state), children(), Extension(head)).await;
        assert_eq!(result.err().map(|response| response.status()), None);
        assert_eq!(
            CHILDREN_EXPANSION_PERMITS.available_permits(),
            4,
            "The permit should be released when the request ends"
        );
    }

    #[test]
    fn children_limit_ws_error_is_recoverable() {
        let error = WsLedgerError::ChildrenLimitExceeded {
            slot: 1,
            txs: 5_001,
            events: 0,
        };
        assert!(
            error.is_recoverable(),
            "The subscription should continue after a slot that is over the limits"
        );
    }
}
