use std::convert::Infallible;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use crate::api::proxy_endpoint_support::DisconnectRelease;
use crate::proxy_logging::adapters::limiter::shared::HookShared;

// the disconnect release finds the request's stash by call id and frees only its parallel slot
#[derive(Clone)]
pub struct V3Release {
    pub(crate) shared: Arc<HookShared>,
}

impl DisconnectRelease for V3Release {
    type Failure = Infallible;

    async fn release_on_disconnect(
        &self,
        _principal: &UserAPIKeyAuth,
        call_id: Option<&str>,
    ) -> Result<(), Self::Failure> {
        let slot = self.shared.stashes.remove(call_id);
        self.shared
            .settlement()
            .release_slot_on_disconnect(&slot)
            .await;
        Ok(())
    }
}
