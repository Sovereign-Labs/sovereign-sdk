use axum::routing::get;
use axum::Router;
use serde::Serialize;
use sov_modules_api::macros::config_value;
use sov_modules_api::{CHAIN_ID, CHAIN_NAME, HYPERLANE_BRIDGE_DOMAIN};
use sov_rest_utils::preconfigured_router_layers;

/// The response returned by the `/rollup/constants` endpoint.
///
/// For simplicity we currently only return a subset of constants that are useful
/// for clientside applications.
#[derive(Serialize)]
pub struct ConstantsResponse {
    chain_id: u64,
    chain_name: String,
    hyperlane_domain: u32,
    address_prefix: &'static str,
}

impl Default for ConstantsResponse {
    fn default() -> Self {
        Self {
            chain_id: *CHAIN_ID,
            chain_name: CHAIN_NAME.clone(),
            hyperlane_domain: *HYPERLANE_BRIDGE_DOMAIN,
            address_prefix: config_value!("ADDRESS_PREFIX"),
        }
    }
}

/// Returns an axum router configured to serve `/rollup/constants` requests.
pub fn axum_router() -> Router<()> {
    preconfigured_router_layers(Router::new().route(
        "/rollup/constants",
        get(|| async move { axum::Json(ConstantsResponse::default()) }),
    ))
}
