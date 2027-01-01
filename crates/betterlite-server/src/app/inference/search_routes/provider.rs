use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::tls::{TlsPolicy, TlsPolicyError};
use betterlite_context::core_settings::{CoreSettings, SettingsError};
use betterlite_core::search::live::{LiveSearch, asearch_live};
use betterlite_core::search::{SearchOptions, SearchRequest, SearchTransport};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_http::proxy::pool::ClientPool;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::TracingSink;
use betterlite_models::decisions::Json;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_router::search_tool_routing::attempt::SearchAttempt;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use betterlite_sdk::router_completion::types::RouterError;
use betterlite_vertex::genai::session::logging_env;
use serde::de::DeserializeOwned;

use crate::state::ServerState;

mod tests;

pub(super) struct SearchClient {
    pub(super) server: Arc<ServerState>,
    pub(super) pool: ClientPool,
    pub(super) tls: Result<TlsPolicy, TlsPolicyError>,
    pub(super) settings: Result<CoreSettings, SettingsError>,
}

impl SearchClient {
    pub(super) async fn direct(&self, mut params: RequestMap) -> Result<Json, RouterError> {
        let search_provider =
            parameter(&mut params, "search_provider")?.ok_or_else(|| invalid("search_provider"))?;
        let api_key = parameter(&mut params, "api_key")?;
        // A direct call may use the proxy's CLI base or the provider's environment, never a body URL.
        let api_base = self.server.shared.cli.cli_overrides.api_base.clone();
        if parameter::<String>(&mut params, "api_base")?.is_some() && api_base.is_none() {
            return Err(invalid("api_base"));
        }
        params.shift_remove("model");
        self.send(SearchAttempt {
            search_provider,
            api_key,
            api_base,
            params,
        })
        .await
    }

    // The search adapter already discarded every caller credential and bound the selected tool's values.
    async fn selected(&self, mut params: RequestMap) -> Result<Json, RouterError> {
        let attempt = SearchAttempt {
            search_provider: parameter(&mut params, "search_provider")?
                .ok_or_else(|| invalid("search_provider"))?,
            api_key: parameter(&mut params, "api_key")?,
            api_base: parameter(&mut params, "api_base")?,
            params,
        };
        self.send(attempt).await
    }

    pub(super) async fn send(&self, attempt: SearchAttempt) -> Result<Json, RouterError> {
        let request = arguments(attempt)?;
        let shared = &self.server.shared;
        let redactor = &self.server.executor.redactor;
        let Some(Json::Text(id)) = request.kwargs.get("litellm_call_id") else {
            return Err(RouterError::from(
                "the search pre-call step omitted the call id",
            ));
        };
        let mut state = logging_state(
            redactor,
            "asearch",
            &request.search_provider,
            id,
            &request.kwargs,
        )
        .map_err(|error| RouterError::from(error.to_string()))?;
        let env = logging_env(redactor, &TracingSink);
        let mut log = LogContext {
            state: &mut state,
            env: &env,
        };
        let live = LiveSearch {
            secrets: &shared.live_secrets,
            environment: &shared.environment,
            transport: self.transport()?,
        };
        let response = Box::pin(asearch_live(&request, &live, &mut log))
            .await
            .map_err(|failure| RouterError::from(failure.class))?;
        serde_json::to_value(response)
            .and_then(serde_json::from_value)
            .map_err(RouterError::from)
    }

    fn transport(&self) -> Result<SearchTransport<'_>, RouterError> {
        Ok(SearchTransport {
            pool: &self.pool,
            tls: self
                .tls
                .as_ref()
                .map_err(|error| RouterError::from(error.to_string()))?,
            proxy: &self.server.shared.client.policy,
            core: self
                .settings
                .as_ref()
                .map_err(|error| RouterError::from(error.to_string()))?,
            network_mock: self.server.shared.client.network_mock,
        })
    }
}

fn arguments(attempt: SearchAttempt) -> Result<SearchRequest, RouterError> {
    let mut params = attempt.params;
    let query = params
        .shift_remove("query")
        .ok_or_else(|| invalid("query"))?;
    let timeout = parameter(&mut params, "timeout")?
        .map(Duration::try_from_secs_f64)
        .transpose()
        .map_err(|_out_of_range| invalid("timeout"))?;
    let options = SearchOptions {
        max_results: parameter(&mut params, "max_results")?,
        search_domain_filter: parameter(&mut params, "search_domain_filter")?,
        max_tokens_per_page: parameter(&mut params, "max_tokens_per_page")?,
        country: parameter(&mut params, "country")?,
    };
    let extra_headers = parameter(&mut params, "extra_headers")?.unwrap_or_default();
    // The fallback walk keeps its bookkeeping alongside kwargs. These names must never reach a provider.
    for field in [
        ATTEMPTED_TARGETS,
        "__b8630_retry_skipped",
        "original_function",
        "original_generic_function",
        "specific_deployment",
        "user_config",
        "router_settings_override",
        "model_group_retry_policy",
        "include_fallback_errors",
        "context_window_fallbacks",
        "content_policy_fallbacks",
    ] {
        params.shift_remove(field);
    }
    Ok(SearchRequest {
        query,
        search_provider: attempt.search_provider,
        options,
        api_key: attempt.api_key,
        api_base: attempt.api_base,
        timeout,
        extra_headers,
        kwargs: params,
    })
}

fn parameter<Target>(params: &mut RequestMap, name: &str) -> Result<Option<Target>, RouterError>
where
    Target: DeserializeOwned,
{
    let Some(value) = params.shift_remove(name) else {
        return Ok(None);
    };
    // A decoder error can include the supplied credential. Report only the parameter name.
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(|_decode_error| invalid(name))
}

fn invalid(field: &str) -> RouterError {
    let mut details =
        ResponseDetails::for_provider(format!("invalid search parameter {field}"), None, "");
    details.body_param = Some(field.to_owned());
    RouterError::from(ErrorClass::BadRequest(Box::new(details)))
}

#[async_trait]
impl GenericCallExecutor for SearchClient {
    async fn call(&self, mut request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        request.args.shift_remove("fallback_depth");
        let body = self
            .selected(request.args)
            .await
            .map_err(|error| error.class)?;
        Ok(GenericOutcome::Json(body))
    }
}
