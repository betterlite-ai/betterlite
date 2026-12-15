use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use crate::api::proxy_endpoint_support::DisconnectRelease;
use crate::proxy_logging::adapters::limiter::shared::HookShared;

// the disconnect release finds the request's stash by call id and frees only its parallel slot
#[derive(Clone, Default)]
pub struct V3Release {
    shared: Option<Arc<HookShared>>,
}

impl V3Release {
    #[must_use]
    pub(crate) const fn new(shared: Arc<HookShared>) -> Self {
        Self {
            shared: Some(shared),
        }
    }
}

impl DisconnectRelease for V3Release {
    type Failure = Infallible;

    fn release_on_disconnect(
        &self,
        _principal: &UserAPIKeyAuth,
        call_id: Option<&str>,
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send {
        let shared = self.shared.as_ref().map(Arc::clone);
        async move {
            if let Some(active_shared) = shared {
                let slot = active_shared.stashes.remove(call_id);
                active_shared
                    .settlement()
                    .release_slot_on_disconnect(&slot)
                    .await;
            }
            Ok(())
        }
    }
}
