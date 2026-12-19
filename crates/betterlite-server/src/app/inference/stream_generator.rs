pub mod hooks;
mod tests;
mod wrap;

use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_foundry::model_router::is_model_router_call;

use crate::api::responses_routes::stream::StreamState;
use crate::proxy_logging::deferred_stream::RequestParking;
use crate::proxy_logging::state::callbacks;
use crate::sse_data_generator::types::{SseDataGenerator, StreamCleanup};
use crate::state::ServerState;
use crate::stream_keepalive::KeepaliveRouter;
use hooks::ProxyStreamHooks;

// LiteLLM reads litellm.callbacks and llm_router when the generator starts, so both are read once per stream here
pub async fn stream_generator(
    state: &ServerState,
    cleanup: Arc<dyn StreamCleanup<UserAPIKeyAuth>>,
    parking: Option<Arc<RequestParking>>,
) -> SseDataGenerator<UserAPIKeyAuth> {
    let logging = Arc::clone(&state.shared.proxy_logging);
    let listed = callbacks::callbacks(&logging).await;
    let capabilities = logging.core.capability_cache.capabilities(&listed);
    let router = state
        .shared
        .router_views
        .current()
        .map(|view| -> Arc<dyn KeepaliveRouter> { Arc::new(view) });
    let sections = &state.config.sections;
    SseDataGenerator {
        hooks: Arc::new(ProxyStreamHooks {
            logging,
            capabilities,
            parking,
        }),
        // B937's state with the system clock and random response ids, as the Responses route builds it
        error_state: Arc::new(StreamState),
        cleanup,
        router,
        global_keepalive: sections
            .assistant_keepalive
            // ast-grep-ignore: no-long-names - the field keeps the name of LiteLLM's litellm_settings key, declared in betterlite-config
            .sse_keepalive_ping_interval_seconds
            .clone(),
        expose_fallback_errors: sections.fallback_errors.expose_to_caller,
        // _is_azure_model_router_request with the client's model and no response stamp
        is_model_router: |model| is_model_router_call(Some(model), None),
    }
}
