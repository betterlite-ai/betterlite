use crate::state::ServerState;
use crate::state::auth_key_lookup::{InstalledKeys, Slot};
use axum::Router;
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::auth_key_lookup::{KeyAuthenticator as _, KeyLookupOutcome};
use std::sync::Arc;

// Tests use the same auth installation and route assembly as server startup.
pub(super) async fn creation_test_router(
    state: &Arc<ServerState>,
) -> Result<Router, KeyLookupError> {
    let _installed = Slot::install(state)
        .await
        .ok_or(KeyLookupError::NoDatabase)?;
    Ok(super::super::routes(state))
}

pub(super) async fn creation_test_authenticate(
    state: &Arc<ServerState>,
    presented: &str,
) -> Result<KeyLookupOutcome, KeyLookupError> {
    let keys = InstalledKeys {
        state: Arc::clone(state),
    };
    keys.authenticate(presented).await
}
