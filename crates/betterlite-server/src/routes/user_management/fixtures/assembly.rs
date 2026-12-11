use crate::state::{ServerState, auth_key_lookup::Slot};
use axum::Router;
use std::sync::Arc;

impl ServerState {
    // Tests use the same auth installation and route assembly as server startup.
    pub(super) async fn creation_test_router(self: &Arc<Self>) -> Result<Router, KeyLookupError> {
        let _installed = Slot::install(self)
            .await
            .ok_or(KeyLookupError::NoDatabase)?;
        Ok(super::routes(self))
    }
}

use crate::state::auth_key_lookup::InstalledKeys;
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::auth_key_lookup::{KeyAuthenticator as _, KeyLookupOutcome};

impl ServerState {
    pub(super) async fn creation_test_authenticate(
        self: &Arc<Self>,
        presented: &str,
    ) -> Result<KeyLookupOutcome, KeyLookupError> {
        let keys = InstalledKeys {
            state: Arc::clone(self),
        };
        keys.authenticate(presented).await
    }
}
