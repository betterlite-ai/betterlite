use std::collections::{BTreeMap, BTreeSet};

use betterlite_core::api::responses_create_http::service::StreamSetup;
use betterlite_core::api::responses_stream_events::{
    BaseStreamStateInput, LoggingSnapshot, ResponsesStreamBaseState, SharedResponsesApiBase,
    StreamTimes, base_stream_state,
};
use betterlite_models::api_base_lookup::{
    ApiBaseContext, ApiBaseError, ApiBaseHooks, LoginFreeProvider,
};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use chrono::Utc;
use indexmap::IndexMap;
use num_traits::ToPrimitive as _;

// The create stream's own accumulation state: it feeds the terminal estimate and nothing else.
pub(super) fn stream_state(setup: &StreamSetup) -> ResponsesStreamBaseState {
    let base = StreamBase::default();
    let resolution = ResolutionContext {
        catalog: &base.catalog,
        known_model_names: &base.known_models,
        custom_providers: &base.custom_providers,
        environment: &base.environment,
        registry: JSONProviderRegistry::default(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let api_base = SharedResponsesApiBase {
        context: ApiBaseContext {
            model_alias_map: &base.aliases,
            hooks: &base.hooks,
            resolution: &resolution,
        },
    };
    let now = Utc::now().fixed_offset();
    base_stream_state(&BaseStreamStateInput {
        model: &setup.model,
        custom_llm_provider: Some(setup.custom_llm_provider.as_str()),
        litellm_metadata: setup.litellm_metadata.as_ref(),
        request_data: setup.request_data.as_ref(),
        call_type: setup.call_type.as_deref(),
        logging: LoggingSnapshot {
            start_time: None,
            litellm_params: IndexMap::new(),
        },
        headers: &base.headers,
        api_base: &api_base,
        times: StreamTimes {
            now,
            created_timestamp: now.timestamp().to_f64().unwrap_or_default(),
        },
        max_streaming_duration_seconds: None,
    })
}

// The empty alias, provider and credential maps the create stream resolves its api base against.
#[derive(Default)]
struct StreamBase {
    aliases: BTreeMap<String, String>,
    catalog: ModelCatalog,
    known_models: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    environment: BTreeMap<String, String>,
    hooks: NoHooks,
    headers: IndexMap<String, String>,
}

// The accumulate path reads no api base, so neither login-free provider nor vertex needs an answer.
#[derive(Default)]
struct NoHooks;

impl ApiBaseHooks for NoHooks {
    fn login_free_api_base(&self, _provider: LoginFreeProvider) -> Option<String> {
        None
    }

    fn vertex_claude_url(
        &self,
        _location: &str,
        _project: &str,
        _model: &str,
        _stream: bool,
    ) -> Result<String, ApiBaseError> {
        Err(ApiBaseError::InvalidVertexLocation {
            message: String::from("a responses stream resolves no vertex url"),
        })
    }
}

mod tests;
