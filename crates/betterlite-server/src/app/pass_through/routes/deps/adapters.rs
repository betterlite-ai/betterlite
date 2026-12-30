use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::pass_through_lifecycle::handler::PassThroughHandler;
use crate::passthrough_route_factory::FactoryParts;
use crate::passthrough_route_factory::ports::{
    AdapterAnswer, AdapterCall, Adapters, CompletionAdapter, CompletionRuntime, CompletionService,
    CustomHeaderCall, EnrichCall, RouterFacts,
};
use crate::passthrough_route_factory::sse::FirstByteSse;
use crate::passthrough_route_helpers::routes::HandlerRoutes;
use crate::state::ServerState;

const NO_ADAPTER: &str = "pass-through adapter targets are not supported; the target must be a URL";

// get_instance_fn imports a Python callable, and betterlite has none, so every target takes the URL branch.
pub struct UrlTargets;

impl Adapters for UrlTargets {
    fn resolve(
        &self,
        _value: &str,
        _config_file_path: Option<&str>,
    ) -> Option<Arc<dyn CompletionAdapter>> {
        None
    }

    fn install(&self, _adapter_id: &str, _adapter: Arc<dyn CompletionAdapter>) {}
}

// The adapter branch's runtime; resolve never answers an adapter, so a call here is a bug that answers 500.
#[async_trait]
impl CompletionRuntime for UrlTargets {
    async fn add_litellm_data(
        &self,
        _call: EnrichCall<'_>,
    ) -> Result<JsonMap, Box<ProxyException>> {
        Err(no_adapter())
    }

    async fn pre_call_hook(
        &self,
        _key: &UserAPIKeyAuth,
        _data: JsonMap,
        _call_type: &str,
    ) -> Result<JsonMap, Box<ProxyException>> {
        Err(no_adapter())
    }

    async fn post_call_failure_hook(
        &self,
        _key: &UserAPIKeyAuth,
        _error: &ProxyException,
        _data: &JsonMap,
    ) {
    }

    async fn update_request_status(&self, _litellm_call_id: &str, _status: &str) {}

    fn router(&self) -> Option<RouterFacts> {
        None
    }

    fn is_recognized_model(&self, _model: &str) -> bool {
        false
    }

    async fn adapter_completion(
        &self,
        _call: AdapterCall<'_>,
    ) -> Result<AdapterAnswer, Box<ProxyException>> {
        Err(no_adapter())
    }

    fn custom_headers(
        &self,
        _call: CustomHeaderCall<'_>,
    ) -> Result<HeaderMap, Box<ProxyException>> {
        Err(no_adapter())
    }
}

fn no_adapter() -> Box<ProxyException> {
    Box::new(ProxyException::new(ProxyExceptionInit {
        message: NO_ADAPTER.to_owned(),
        error_type: "internal_server_error".to_owned(),
        param: None,
        code: ExceptionCode::Status(500_i64),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    }))
}

// B3615's factory over the one handler, the first-byte SSE opener and the configured ping interval.
#[must_use]
pub fn handler_routes(state: &ServerState, handler: &Arc<PassThroughHandler>) -> HandlerRoutes {
    let shared = &state.shared;
    let keepalive = &state.config.sections.assistant_keepalive;
    let completion = CompletionService {
        runtime: Arc::new(UrlTargets),
        general_settings: JsonMap::new(),
        proxy_config: Arc::clone(&shared.proxy_config),
        cli: shared.cli.cli_overrides.clone(),
        user_model: shared.cli.user_model.clone(),
        version: None,
        model_alias_map: BTreeMap::new(),
    };
    HandlerRoutes {
        handler: Arc::clone(handler),
        completion: Arc::new(completion),
        adapters: Arc::new(UrlTargets),
        sse: Arc::new(FirstByteSse),
        // ast-grep-ignore: no-long-names
        ping_interval_seconds: keepalive.sse_keepalive_ping_interval_seconds.clone(),
    }
}

// the configured fallback moves its own request's handler and collaborators into its dispatch
#[must_use]
pub fn factory_parts(routes: HandlerRoutes) -> (Arc<PassThroughHandler>, FactoryParts) {
    let HandlerRoutes {
        handler,
        completion,
        adapters,
        sse,
        ping_interval_seconds,
    } = routes;
    let parts = FactoryParts {
        completion,
        adapters,
        sse,
        ping_interval_seconds,
    };
    (handler, parts)
}
