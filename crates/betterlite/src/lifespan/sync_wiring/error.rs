use betterlite_cache::backend::BackendError;

use crate::db_config_overlay::error::OverlayError;

#[derive(Debug, thiserror::Error)]
pub enum SyncWiringError {
    #[error("the config param cache could not be built")]
    ConfigCache {
        #[source]
        source: BackendError,
    },
    #[error("the config file settings could not be loaded into the overlay")]
    Overlay {
        #[source]
        source: OverlayError,
    },
}
