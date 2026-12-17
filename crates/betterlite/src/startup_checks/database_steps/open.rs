use super::lifecycle::postgres::probe_reader;
use super::lifecycle::{LifecycleDatabaseError, LifecycleInputs};
use super::settings;
use betterlite_db::database_replica::availability::Availability;
use betterlite_server_ops::database_startup::native::PoolInputs;
use betterlite_server_ops::database_startup::refresh::PoolCredentials;
use std::collections::BTreeMap;
use std::sync::Arc;

pub(super) fn pool_inputs(
    environment: &BTreeMap<String, String>,
    credentials: Option<Arc<dyn PoolCredentials>>,
    availability: &Arc<Availability>,
) -> PoolInputs {
    PoolInputs {
        credentials,
        reader_url: settings::environment_url(environment, "DATABASE_URL_READ_REPLICA"),
        availability: Arc::clone(availability),
    }
}

pub(super) struct LifecycleReader {
    pub(super) up: bool,
    pub(super) failure: Option<LifecycleDatabaseError>,
}

// with a reader URL the reader pool's own first session decides, so a lifecycle reader is probed only without one
pub(super) async fn probe_lifecycle_reader(
    inputs: &LifecycleInputs,
    pools: &PoolInputs,
) -> LifecycleReader {
    if pools.reader_url.is_some() {
        return LifecycleReader {
            up: false,
            failure: None,
        };
    }
    let generation = inputs.reader_generation.as_deref();
    let failure = probe_reader(inputs.reader.as_deref(), generation, &pools.availability).await;
    LifecycleReader {
        up: inputs.reader.is_some() && failure.is_none(),
        failure,
    }
}
