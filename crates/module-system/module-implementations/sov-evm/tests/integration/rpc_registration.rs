use std::sync::Arc;

use jsonrpsee::MethodCallback;
use sov_evm::Evm;
use sov_modules_api::__rpc_macros_private::ModuleWithRpcServer;
use sov_modules_api::capabilities::mocks::MockKernel;
use sov_modules_api::rest::ApiState;
use sov_modules_api::{ConcurrentStateCheckpoint, StateCheckpoint};
use sov_test_utils::storage::SimpleStorageManager;

use crate::runtime::S;

/// The state reads in these methods must run on the blocking thread pool, not on an async
/// worker thread. jsonrpsee registers `blocking` methods as async callbacks that use
/// `spawn_blocking`, and other methods as sync callbacks that run inline.
#[test]
fn state_read_methods_are_registered_as_blocking() {
    let storage_manager = SimpleStorageManager::new();
    let storage = storage_manager.create_storage();
    let (_sender, receiver) =
        tokio::sync::watch::channel(Arc::new(ConcurrentStateCheckpoint::from_state_checkpoint(
            StateCheckpoint::new(storage, &MockKernel::<S>::default()),
        )));
    let api_state = ApiState::build(
        Arc::new(()),
        receiver,
        Arc::new(MockKernel::<S>::default()),
        None,
        Default::default(),
    );
    let rpc_module = ModuleWithRpcServer::rpc_methods(&Evm::<S>::default(), api_state);

    let names = [
        "eth_getBalance",
        "eth_getStorageAt",
        "eth_getTransactionCount",
        "eth_getCode",
    ];
    let kinds: Vec<(&str, &str)> = names
        .iter()
        .map(|name| {
            let kind = match rpc_module.method(name) {
                Some(MethodCallback::Sync(_)) => "sync",
                Some(MethodCallback::Async(_)) => "async",
                Some(_) => "other",
                None => "missing",
            };
            (*name, kind)
        })
        .collect();

    assert_eq!(
        kinds,
        names
            .iter()
            .map(|name| (*name, "async"))
            .collect::<Vec<_>>(),
        "State read methods must run on the blocking thread pool"
    );
}
