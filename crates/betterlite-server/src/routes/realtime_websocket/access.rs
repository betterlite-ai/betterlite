use std::sync::Arc;

use async_trait::async_trait;
use axum::http::request::Parts;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_exception::ProxyException;

use crate::api::realtime_secret_routes::grants::RouteGrants;
use crate::api::realtime_websocket_route::RealtimeAccess;
use crate::auth::entity_model_access::EntityModelRule;

// B886's can_key_call_resolved_model over the rule the auth stage installed, as the realtime secret routes check it
pub(super) struct ServerAccess {
    pub(super) max_recurse_depth: i64,
}

#[async_trait]
impl RealtimeAccess for ServerAccess {
    // the oracle cases reach this server wiring; the route tests swap in their own grant
    #[cfg_attr(test, mutants::skip)]
    async fn authorize(
        &self,
        request: &Parts,
        key: &UserAPIKeyAuth,
        model: &str,
    ) -> Result<(), Box<ProxyException>> {
        let rule = request.extensions.get::<Arc<EntityModelRule>>().cloned();
        let grants = RouteGrants {
            rule: rule.as_deref(),
            token: Some(key),
            max_recurse_depth: self.max_recurse_depth,
        };
        grants.authorize_model(model).await
    }
}
