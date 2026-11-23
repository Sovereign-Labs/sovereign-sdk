//! Basic request-response tests based on the ledger data supplied by
//! [`sov_test_utils::ledger_db::materialize_simple_ledger_db_data`].

use std::future::Future;
use std::str::FromStr;

use assert_json_diff::assert_json_eq;
use futures::StreamExt;
use sov_api_spec::types;
use sov_api_spec::types::IntOrHash;
use sov_test_utils::ledger_db::{LedgerTestService, LedgerTestServiceData};
use utils::ledger_response_body;

#[tokio::test(flavor = "multi_thread")]
async fn get_latest_slot() {
    let slot = ledger_response_body(|client| async move {
        client.get_latest_slot(None).await.unwrap().into_inner()
    })
    .await;

    // Check for regressions in the response format.
    insta::with_settings!({sort_maps => true}, {
        insta::assert_json_snapshot!(&slot);
    });

    // By number.
    let rollup_height = slot["number"].as_u64().unwrap();
    assert_json_eq!(
        slot,
        ledger_response_body(move |client| async move {
            client
                .get_slot_by_id(&IntOrHash::Integer(rollup_height), None)
                .await
                .unwrap()
                .into_inner()
        })
        .await
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_latest_slot_include_children() {
    let slot = ledger_response_body(|client| async move {
        client
            .get_latest_slot(Some(types::GetLatestSlotChildren::X1))
            .await
            .unwrap()
            .into_inner()
    })
    .await;

    // Check for regressions in the response format.
    insta::with_settings!({sort_maps => true}, {
        insta::assert_json_snapshot!(&slot);
    });

    // By number.
    let rollup_height = slot["number"].as_u64().unwrap();
    assert_json_eq!(
        slot,
        ledger_response_body(move |client| async move {
            client
                .get_slot_by_id(
                    &IntOrHash::Integer(rollup_height),
                    Some(types::GetSlotByIdChildren::X1),
                )
                .await
                .unwrap()
                .into_inner()
        })
        .await
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_finalized_slot() {
    let slot = ledger_response_body(|client| async move {
        client.get_finalized_slot(None).await.unwrap().into_inner()
    })
    .await;

    // Check for regressions in the response format.
    insta::with_settings!({sort_maps => true}, {
        insta::assert_json_snapshot!(&slot);
    });

    // By number.
    let rollup_height = slot["number"].as_u64().unwrap();
    assert_json_eq!(
        slot,
        ledger_response_body(move |client| async move {
            client
                .get_slot_by_id(&IntOrHash::Integer(rollup_height), None)
                .await
                .unwrap()
                .into_inner()
        })
        .await
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_finalized_slot_include_children() {
    let slot = ledger_response_body(|client| async move {
        client
            .get_finalized_slot(Some(types::GetFinalizedSlotChildren::X1))
            .await
            .unwrap()
            .into_inner()
    })
    .await;

    // Check for regressions in the response format.
    insta::with_settings!({sort_maps => true}, {
        insta::assert_json_snapshot!(&slot);
    });

    // By number.
    let rollup_height = slot["number"].as_u64().unwrap();
    assert_json_eq!(
        slot,
        ledger_response_body(move |client| async move {
            client
                .get_slot_by_id(
                    &IntOrHash::Integer(rollup_height),
                    Some(types::GetSlotByIdChildren::X1),
                )
                .await
                .unwrap()
                .into_inner()
        })
        .await
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_batch() {
    let batch = ledger_response_body(|client| async move {
        client
            .get_batch_by_id(&IntOrHash::Integer(3), None)
            .await
            .unwrap()
            .into_inner()
    })
    .await;

    // Check for regressions in the response format.
    insta::with_settings!({sort_maps => true}, {
        insta::assert_json_snapshot!(&batch);
    });

    // By hash.
    let hash = types::Hash::from_str(batch["hash"].as_str().unwrap()).unwrap();
    assert_json_eq!(
        batch,
        ledger_response_body(|client| async move {
            client
                .get_batch_by_id(&IntOrHash::Hash(hash), None)
                .await
                .unwrap()
                .into_inner()
        })
        .await
    );

    // By slot offset.
    assert_json_eq!(
        batch,
        ledger_response_body(|client| async move {
            client
                .get_batch_by_slot_id_and_offset(&IntOrHash::Integer(1), 1, None)
                .await
                .unwrap()
                .into_inner()
        })
        .await
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_batch_include_children() {
    let batch = ledger_response_body(|client| async move {
        client
            .get_batch_by_id(
                &IntOrHash::Integer(3),
                Some(types::GetBatchByIdChildren::X1),
            )
            .await
            .unwrap()
            .into_inner()
    })
    .await;

    // Check for regressions in the response format.
    insta::with_settings!({sort_maps => true}, {
        insta::assert_json_snapshot!(&batch);
    });

    // By hash.
    let hash = types::Hash::from_str(batch["hash"].as_str().unwrap()).unwrap();
    assert_json_eq!(
        batch,
        ledger_response_body(|client| async move {
            client
                .get_batch_by_id(
                    &IntOrHash::Hash(hash),
                    Some(types::GetBatchByIdChildren::X1),
                )
                .await
                .unwrap()
                .into_inner()
        })
        .await
    );

    // By slot offset.
    assert_json_eq!(
        batch,
        ledger_response_body(|client| async move {
            client
                .get_batch_by_slot_id_and_offset(
                    &IntOrHash::Integer(1),
                    1,
                    Some(types::GetBatchBySlotIdAndOffsetChildren::X1),
                )
                .await
                .unwrap()
                .into_inner()
        })
        .await
    );
}

/// All ways of getting a transaction should return the same transaction data.
#[tokio::test(flavor = "multi_thread")]
async fn get_tx() {
    let tx = ledger_response_body(|client| async move {
        client
            .get_tx_by_id(&IntOrHash::Integer(7), None)
            .await
            .unwrap()
            .into_inner()
    })
    .await;

    // Check for regressions in the response format.
    insta::with_settings!({sort_maps => true}, {
        insta::assert_json_snapshot!(&tx);
    });

    // By number.
    assert_json_eq!(
        tx,
        ledger_response_body(|client| async move {
            client
                .get_tx_by_id(&IntOrHash::Integer(7), None)
                .await
                .unwrap()
                .into_inner()
        })
        .await
    );

    // By hash.
    let hash = types::Hash::from_str(tx["hash"].as_str().unwrap()).unwrap();
    assert_json_eq!(
        tx,
        ledger_response_body(|client| async move {
            client
                .get_tx_by_id(&IntOrHash::Hash(hash), None)
                .await
                .unwrap()
                .into_inner()
        })
        .await
    );

    // By slot offset.
    assert_json_eq!(
        tx,
        ledger_response_body(|client| async move {
            client
                .get_tx_by_slot_id_and_offset(&IntOrHash::Integer(1), 1, 1, None)
                .await
                .unwrap()
                .into_inner()
        })
        .await
    );

    // By batch offset.
    assert_json_eq!(
        tx,
        ledger_response_body(|client| async move {
            client
                .get_tx_by_batch_id_and_offset(&IntOrHash::Integer(3), 1, None)
                .await
                .unwrap()
                .into_inner()
        })
        .await
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_tx_include_children() {
    let tx = ledger_response_body(|client| async move {
        client
            .get_tx_by_id(&IntOrHash::Integer(7), Some(types::GetTxByIdChildren::X1))
            .await
            .unwrap()
            .into_inner()
    })
    .await;

    // Check for regressions in the response format.
    insta::with_settings!({sort_maps => true}, {
        insta::assert_json_snapshot!(&tx);
    });

    // By number.
    assert_json_eq!(
        tx,
        ledger_response_body(|client| async move {
            client
                .get_tx_by_id(&IntOrHash::Integer(7), Some(types::GetTxByIdChildren::X1))
                .await
                .unwrap()
                .into_inner()
        })
        .await
    );

    // By hash.
    let hash = types::Hash::from_str(tx["hash"].as_str().unwrap()).unwrap();
    assert_json_eq!(
        tx,
        ledger_response_body(|client| async move {
            client
                .get_tx_by_id(&IntOrHash::Hash(hash), Some(types::GetTxByIdChildren::X1))
                .await
                .unwrap()
                .into_inner()
        })
        .await
    );

    // By slot offset.
    assert_json_eq!(
        tx,
        ledger_response_body(|client| async move {
            client
                .get_tx_by_slot_id_and_offset(
                    &IntOrHash::Integer(1),
                    1,
                    1,
                    Some(types::GetTxBySlotIdAndOffsetChildren::X1),
                )
                .await
                .unwrap()
                .into_inner()
        })
        .await
    );

    // By batch offset.
    assert_json_eq!(
        tx,
        ledger_response_body(|client| async move {
            client
                .get_tx_by_batch_id_and_offset(
                    &IntOrHash::Integer(3),
                    1,
                    Some(types::GetTxByBatchIdAndOffsetChildren::X1),
                )
                .await
                .unwrap()
                .into_inner()
        })
        .await
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_event() {
    let ledger_service = LedgerTestService::new(LedgerTestServiceData::Simple)
        .await
        .unwrap();
    let client = ledger_service.axum_client;

    let response = client.get_event_by_id(1).await.unwrap();

    assert_eq!(response.status(), 200);
    insta::with_settings!({sort_maps => true}, {
        insta::assert_json_snapshot!(*response);
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn list_events_respects_page_size() {
    let ledger_service = LedgerTestService::new(LedgerTestServiceData::Simple)
        .await
        .unwrap();
    let addr = ledger_service.axum_handle.listening().await.unwrap();

    let events: serde_json::Value = reqwest::get(format!(
        "http://{addr}/ledger/events?page=first&page[size]=1"
    ))
    .await
    .unwrap()
    .json()
    .await
    .unwrap();

    let events = events.as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["number"].as_u64(), Some(0));
    assert_eq!(events[0]["key"].as_str(), Some("foo0"));
}

#[tokio::test(flavor = "multi_thread")]
async fn list_events_prefix_reads_past_first_raw_page() {
    let ledger_service = LedgerTestService::new(LedgerTestServiceData::Complex)
        .await
        .unwrap();
    let addr = ledger_service.axum_handle.listening().await.unwrap();

    let events: serde_json::Value =
        reqwest::get(format!("http://{addr}/ledger/events?prefix=foo100"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

    let events = events.as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["number"].as_u64(), Some(200));
    assert_eq!(events[0]["key"].as_str(), Some("foo100"));
}

#[tokio::test(flavor = "multi_thread")]
async fn list_events_prefix_rejects_deep_cursor() {
    let ledger_service = LedgerTestService::new(LedgerTestServiceData::Complex)
        .await
        .unwrap();
    let addr = ledger_service.axum_handle.listening().await.unwrap();

    let response = reqwest::get(format!(
        "http://{addr}/ledger/events?prefix=foo&page=next&page[cursor]=10001&page[size]=10"
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn list_events_prefix_paginates() {
    let ledger_service = LedgerTestService::new(LedgerTestServiceData::Complex)
        .await
        .unwrap();
    let addr = ledger_service.axum_handle.listening().await.unwrap();

    // Complex fixture emits foo{N} at event number 2N for N in 0..266.
    // `foo10` matches foo10 and foo100..foo109.
    let page1: serde_json::Value = reqwest::get(format!(
        "http://{addr}/ledger/events?prefix=foo10&page=first&page[size]=1"
    ))
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let page1 = page1.as_array().unwrap();
    let page1_numbers = page1
        .iter()
        .map(|e| e["number"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(page1_numbers, vec![20]);

    let next_cursor = page1_numbers.last().unwrap() + 1;
    let page2: serde_json::Value = reqwest::get(format!(
        "http://{addr}/ledger/events?prefix=foo10&page=next&page[cursor]={next_cursor}&page[size]=1"
    ))
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let page2 = page2.as_array().unwrap();
    let page2_numbers = page2
        .iter()
        .map(|e| e["number"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(page2_numbers, vec![200]);
}

#[tokio::test(flavor = "multi_thread")]
async fn list_events_prefix_rejects_broad_prefix_over_read_budget() {
    let ledger_service = LedgerTestService::new(LedgerTestServiceData::Complex)
        .await
        .unwrap();
    let addr = ledger_service.axum_handle.listening().await.unwrap();

    // `foo` matches 266 event keys, so a page of 100 needs 266 * 100 reads.
    let response = reqwest::get(format!(
        "http://{addr}/ledger/events?prefix=foo&page=first&page[size]=100"
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn list_events_prefix_rejects_single_key_cursor_over_read_budget() {
    let ledger_service = LedgerTestService::new(LedgerTestServiceData::Complex)
        .await
        .unwrap();
    let addr = ledger_service.axum_handle.listening().await.unwrap();

    // One matching key, but page[cursor] + page[size] = 501.
    let response = reqwest::get(format!(
        "http://{addr}/ledger/events?prefix=foo100&page=next&page[cursor]=401&page[size]=100"
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn list_events_prefix_accepts_cursor_at_read_budget() {
    let ledger_service = LedgerTestService::new(LedgerTestServiceData::Complex)
        .await
        .unwrap();
    let addr = ledger_service.axum_handle.listening().await.unwrap();

    // One matching key and page[cursor] + page[size] = 500, equal to the limit.
    let response = reqwest::get(format!(
        "http://{addr}/ledger/events?prefix=foo100&page=next&page[cursor]=400&page[size]=100"
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), 200);
}

/// Starts a ledger service with one slot of one batch and returns its `/ledger` URL.
async fn single_batch_service(txs: u64, events_per_tx: u64) -> (LedgerTestService, String) {
    let service = LedgerTestService::new(LedgerTestServiceData::SingleBatch { txs, events_per_tx })
        .await
        .unwrap();
    let addr = service.axum_handle.listening().await.unwrap();
    (service, format!("http://{addr}/ledger"))
}

#[tokio::test(flavor = "multi_thread")]
async fn get_slot_with_children_rejects_too_many_txs() {
    let (_service, url) = single_batch_service(5_001, 0).await;

    let response = reqwest::get(format!("{url}/slots/latest?children=1"))
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_batch_with_children_rejects_too_many_txs() {
    let (_service, url) = single_batch_service(5_001, 0).await;

    let response = reqwest::get(format!("{url}/batches/0?children=1"))
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_slot_with_children_rejects_too_many_events() {
    let (_service, url) = single_batch_service(2, 10_001).await;

    let response = reqwest::get(format!("{url}/slots/latest?children=1"))
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_slot_with_children_error_names_the_limit() {
    let (_service, url) = single_batch_service(5_001, 0).await;

    let body: serde_json::Value = reqwest::get(format!("{url}/slots/latest?children=1"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        body["details"]["error"],
        "Slot 0 has 5001 transactions and 0 events; the limits are 5000 transactions and 20000 events"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_slot_without_children_ignores_limit() {
    let (_service, url) = single_batch_service(5_001, 0).await;

    let response = reqwest::get(format!("{url}/slots/latest")).await.unwrap();
    assert_eq!(response.status(), 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_slot_with_children_allows_exact_tx_limit() {
    let (_service, url) = single_batch_service(5_000, 0).await;

    let body: serde_json::Value = reqwest::get(format!("{url}/slots/latest?children=1"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        body["batches"][0]["txs"].as_array().map(Vec::len),
        Some(5_000),
        "A slot with exactly the maximum number of transactions should be returned in full"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn finalized_ws_with_children_reports_too_large_slot() {
    let (service, _url) = single_batch_service(5_001, 0).await;

    let (_sink, mut stream) = service
        .axum_client
        .connect_to_ws::<serde_json::Value>("/ledger/slots/finalized/ws?children=1")
        .await
        .unwrap();
    // The finalized slot subscription sends the current finalized slot (slot 0) on connect.
    let frame = tokio::time::timeout(std::time::Duration::from_secs(30), stream.next())
        .await
        .expect("No frame received for the current finalized slot")
        .unwrap()
        .unwrap();
    assert_eq!(frame["error"], "PAYLOAD_TOO_LARGE");
}

#[tokio::test(flavor = "multi_thread")]
async fn get_latest_aggregated_proof() {
    let response = ledger_response_body(|client| async move {
        client
            .get_latest_aggregated_proof()
            .await
            .unwrap()
            .into_inner()
    })
    .await;

    insta::with_settings!({sort_maps => true}, {
        insta::assert_json_snapshot!(response);
    });
}

mod utils {
    use super::*;

    pub async fn ledger_response_body<T, F, Fut>(api_call: F) -> serde_json::Value
    where
        F: FnOnce(sov_api_spec::Client) -> Fut + Send + Sync + 'static,
        T: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static,
        Fut: Future<Output = T> + Send + Sync + 'static,
    {
        let ledger_service = LedgerTestService::new(LedgerTestServiceData::Complex)
            .await
            .unwrap();
        let client = ledger_service.axum_client;

        let response_data = api_call(client).await;
        serde_json::to_value(&response_data)
            .expect("Failed test; the API response can't be serialized as JSON... this is a bug")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn list_events_by_key_paginates_without_gaps_or_duplicates() {
    use sov_test_utils::ledger_db::{
        REPEATED_EVENTS_PER_TX, REPEATED_EVENT_COUNT, REPEATED_EVENT_KEY,
    };

    let ledger_service = LedgerTestService::new(LedgerTestServiceData::RepeatedEventKey)
        .await
        .unwrap();
    let addr = ledger_service.axum_handle.listening().await.unwrap();

    // Page boundaries must fall inside a transaction, so that a cursor has to
    // resume mid-transaction rather than at the next transaction.
    let page_size: u64 = 10;
    assert_ne!(page_size % REPEATED_EVENTS_PER_TX, 0);

    let mut seen = Vec::new();
    let mut url = format!(
        "http://{addr}/ledger/events/by-key?key={REPEATED_EVENT_KEY}\
         &page=first&page[size]={page_size}"
    );
    // A cursor that fails to advance would otherwise loop forever.
    let max_pages = REPEATED_EVENT_COUNT.div_ceil(page_size) + 1;
    let mut reached_end = false;
    for _ in 0..max_pages {
        let response = reqwest::get(&url).await.unwrap();
        assert_eq!(response.status(), 200);
        let page: serde_json::Value = response.json().await.unwrap();
        for event in page["items"].as_array().unwrap() {
            assert_eq!(event["key"].as_str(), Some(REPEATED_EVENT_KEY));
            seen.push(event["number"].as_u64().unwrap());
        }
        match page["next_cursor"].as_str() {
            Some(cursor) => {
                url = format!(
                    "http://{addr}/ledger/events/by-key?key={REPEATED_EVENT_KEY}\
                     &page=next&page[cursor]={cursor}&page[size]={page_size}"
                );
            }
            None => {
                reached_end = true;
                break;
            }
        }
    }

    assert!(
        reached_end,
        "next_cursor never became null within {max_pages} pages"
    );
    // The fixture is the only data in the ledger, so its events are numbered
    // from zero: every event exactly once, in order.
    assert_eq!(seen, (0..REPEATED_EVENT_COUNT).collect::<Vec<_>>());
}

#[tokio::test(flavor = "multi_thread")]
async fn list_events_by_key_rejects_empty_key() {
    let ledger_service = LedgerTestService::new(LedgerTestServiceData::RepeatedEventKey)
        .await
        .unwrap();
    let addr = ledger_service.axum_handle.listening().await.unwrap();

    let response = reqwest::get(format!("http://{addr}/ledger/events/by-key?key="))
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn list_events_by_key_rejects_malformed_cursor() {
    use sov_test_utils::ledger_db::REPEATED_EVENT_KEY;

    let ledger_service = LedgerTestService::new(LedgerTestServiceData::RepeatedEventKey)
        .await
        .unwrap();
    let addr = ledger_service.axum_handle.listening().await.unwrap();

    let response = reqwest::get(format!(
        "http://{addr}/ledger/events/by-key?key={REPEATED_EVENT_KEY}&page=next&page[cursor]=abc"
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn list_events_by_key_rejects_cursor_issued_for_another_key() {
    use sov_test_utils::ledger_db::REPEATED_EVENT_KEY;

    let ledger_service = LedgerTestService::new(LedgerTestServiceData::RepeatedEventKey)
        .await
        .unwrap();
    let addr = ledger_service.axum_handle.listening().await.unwrap();

    let first_page: serde_json::Value = reqwest::get(format!(
        "http://{addr}/ledger/events/by-key?key={REPEATED_EVENT_KEY}&page=first&page[size]=1"
    ))
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let cursor = first_page["next_cursor"].as_str().unwrap();

    // Reusing it under another key would otherwise yield a silently empty page.
    let response = reqwest::get(format!(
        "http://{addr}/ledger/events/by-key?key=Nope/Nope&page=next&page[cursor]={cursor}"
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn list_events_by_key_rejects_invalid_pagination() {
    use sov_test_utils::ledger_db::REPEATED_EVENT_KEY;

    let ledger_service = LedgerTestService::new(LedgerTestServiceData::RepeatedEventKey)
        .await
        .unwrap();
    let addr = ledger_service.axum_handle.listening().await.unwrap();

    // Malformed pagination is an error, not a silent fall-back to the default
    // first page (which would make a client following `next_cursor` loop).
    let response = reqwest::get(format!(
        "http://{addr}/ledger/events/by-key?key={REPEATED_EVENT_KEY}\
         &page=next&page[cursor]=0&page[size]=100000"
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn list_events_by_key_unknown_key_is_empty() {
    let ledger_service = LedgerTestService::new(LedgerTestServiceData::RepeatedEventKey)
        .await
        .unwrap();
    let addr = ledger_service.axum_handle.listening().await.unwrap();

    let page: serde_json::Value =
        reqwest::get(format!("http://{addr}/ledger/events/by-key?key=Nope/Nope"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert!(page["items"].as_array().unwrap().is_empty());
    assert!(page["next_cursor"].is_null());
}
