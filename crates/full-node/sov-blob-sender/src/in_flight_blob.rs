use sov_modules_api::DaSpec;
use tokio::task::JoinHandle;

use crate::{BlobExecutionStatus, BlobInternalId};

#[derive(Debug)]
pub struct InFlightBlob<Da: DaSpec> {
    pub info: InFlightBlobInfo<Da>,
    pub handle: JoinHandle<()>,
}

#[derive(Debug, Clone)]
#[cfg_attr(not(feature = "influxdb"), allow(dead_code))]
pub struct InFlightBlobInfo<Da: DaSpec> {
    pub blob_iid: BlobInternalId,
    pub start_time: std::time::Instant,
    pub is_batch: bool,
    pub size_in_bytes: u64,
    pub was_resurrected: bool,
    pub last_known_state: BlobExecutionStatus<Da>,
}

#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(feature = "influxdb"), allow(dead_code))]
pub struct InFlightBlobsCount {
    pub batch: u64,
    pub proof: u64,
}
