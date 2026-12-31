pub mod adapters;
mod callbacks;

mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use betterlite_http::user_url::validate::SystemResolver;
use betterlite_server_passthrough::langfuse_passthrough::LangfuseDeps;
use betterlite_server_passthrough::langfuse_passthrough::route::langfuse_router;

use self::adapters::{CallbackVarsAdapter, KeyAuthAdapter, SecretAdapter, UrlGuardAdapter};
use super::deps::PassThroughState;
use crate::app::pass_through::ports::vertex;

pub fn mount_public(router: Router, ps: &PassThroughState) -> Router {
    let secrets = SecretAdapter {
        secrets: Arc::clone(&ps.secrets),
        environment: Arc::clone(&ps.environment),
    };
    let callbacks = CallbackVarsAdapter::from_config(&ps.config, secrets.clone());
    let guard = UrlGuardAdapter::from_config(&ps.config, &ps.tls.verification, SystemResolver);
    let deps = LangfuseDeps {
        relay: Arc::<vertex::RelayAdapter>::clone(&ps.ports.relay),
        user_url_validation: ps.config.sections.user_url_policy.user_url_validation,
        environment: Arc::<BTreeMap<String, String>>::clone(&ps.environment),
        key_auth: Arc::new(KeyAuthAdapter {
            auth: Arc::<vertex::KeyAuthAdapter>::clone(&ps.ports.key_auth),
        }),
        logging_settings: Arc::new(callbacks),
        secrets: Arc::new(secrets),
        url_guard: Arc::new(guard),
    };
    router.merge(langfuse_router(deps))
}
