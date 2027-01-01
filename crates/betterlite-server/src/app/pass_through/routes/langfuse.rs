pub mod adapters;
mod callbacks;
mod intake;

mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::middleware::from_fn_with_state;
use betterlite_http::user_url::validate::{Resolve, SystemResolver};
use betterlite_server_passthrough::langfuse_passthrough::LangfuseDeps;
use betterlite_server_passthrough::langfuse_passthrough::route::langfuse_router;
use tokio::sync::Semaphore;

use self::adapters::{CallbackVarsAdapter, KeyAuthAdapter, SecretAdapter, UrlGuardAdapter};
use super::deps::PassThroughState;
use crate::app::pass_through::ports::vertex;
use crate::vertex_passthrough_routes::deps::VertexKeyAuth;

pub fn mount_public(router: Router, ps: &PassThroughState) -> Router {
    let deps = dependencies(
        ps,
        Arc::<vertex::KeyAuthAdapter>::clone(&ps.ports.key_auth),
        SystemResolver,
    );
    let workers = intake::Workers {
        tasks: ps.ports.allowlists.tasks.clone(),
        slots: Arc::new(Semaphore::new(32)),
    };
    let langfuse_routes =
        langfuse_router(deps).route_layer(from_fn_with_state(workers, intake::run));
    router.merge(langfuse_routes)
}

fn dependencies<R>(ps: &PassThroughState, auth: Arc<dyn VertexKeyAuth>, resolver: R) -> LangfuseDeps
where
    R: Resolve + 'static,
{
    let secrets = Arc::new(SecretAdapter {
        secrets: Arc::clone(&ps.secrets),
        environment: Arc::clone(&ps.environment),
    });
    let callbacks = CallbackVarsAdapter::from_config(&ps.config, Arc::clone(&secrets));
    let guard = UrlGuardAdapter::from_config(&ps.config, &ps.tls.verification, resolver);
    LangfuseDeps {
        relay: Arc::<vertex::RelayAdapter>::clone(&ps.ports.relay),
        user_url_validation: ps.config.sections.user_url_policy.user_url_validation,
        environment: Arc::<BTreeMap<String, String>>::clone(&ps.environment),
        key_auth: Arc::new(KeyAuthAdapter { auth }),
        logging_settings: Arc::new(callbacks),
        secrets,
        url_guard: Arc::new(guard),
    }
}
