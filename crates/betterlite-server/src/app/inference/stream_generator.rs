mod error_state;
pub mod hooks;
pub(crate) mod native;
mod tests;
mod wrap;

use std::sync::{Arc, Mutex};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_foundry::model_router::is_model_router_call;

use crate::proxy_logging::deferred_stream::RequestParking;
use crate::proxy_logging::session_hooks::fields::CallerToolCallStore;
use crate::proxy_logging::state::callbacks;
use crate::sse_data_generator::types::{SseDataGenerator, StreamCleanup};
use crate::state::ServerState;
use crate::stream_keepalive::KeepaliveRouter;
use error_state::ResponsesErrors;
use hooks::ProxyStreamHooks;

// LiteLLM reads litellm.callbacks and llm_router when the generator starts, so both are read once per stream here
pub async fn stream_generator(
    state: &ServerState,
    cleanup: Arc<dyn StreamCleanup<UserAPIKeyAuth>>,
    parking: Option<Arc<RequestParking>>,
) -> SseDataGenerator<UserAPIKeyAuth> {
    let hooks = proxy_stream_hooks(state, parking).await;
    let router = state
        .shared
        .router_views
        .current()
        .map(|view| -> Arc<dyn KeepaliveRouter> { Arc::new(view) });
    let sections = &state.config.sections;
    SseDataGenerator {
        hooks: Arc::new(hooks),
        error_state: Arc::new(ResponsesErrors),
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

// ProxyLogging's stream hooks over the callbacks listed when the stream starts; the shared messages generator takes the same ones
pub async fn proxy_stream_hooks(
    state: &ServerState,
    parking: Option<Arc<RequestParking>>,
) -> ProxyStreamHooks {
    let logging = Arc::clone(&state.shared.proxy_logging);
    let listed = callbacks::callbacks(&logging).await;
    let capabilities = logging.core.capability_cache.capabilities(&listed);
    ProxyStreamHooks {
        logging,
        capabilities,
        parking,
        raised: Mutex::new(None),
        tool_calls: CallerToolCallStore::of_server(state),
    }
}
