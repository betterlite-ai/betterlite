use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_core::api::responses_create_http::service::StreamSetup;
use betterlite_core::api::responses_id_security::ResponsesIdSecurity;
use betterlite_core::api::responses_stream_events::{
    BaseStreamStateInput, LoggingSnapshot, ResponsesStreamBaseState, SharedResponsesApiBase,
    StreamTimes, base_stream_state,
};
use betterlite_models::api_base_lookup::ApiBaseContext;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_redact::secret::Redactor;
use betterlite_secrets::secret_codec::{NonceSource, diagnostics::SecretDiagnostics};
use betterlite_vertex::model_urls::base_url::VertexApiBaseHooks;
use chrono::Utc;
use indexmap::IndexMap;
use num_traits::ToPrimitive as _;
use tokio_util::task::TaskTracker;

use super::cost::StreamCost;
use super::success::{StreamLog, log_terminal};
use super::{EventError, protect, provider_event};
use crate::api::responses_routes::answer::AnswerRequest;
use crate::api::responses_routes::attempt::events::combine;
use crate::api::responses_routes::cached::CACHED_PROVIDER;
use crate::api::responses_routes::handler::request_tool_calls;
use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;

pub(super) struct StreamEvents {
    pub(super) base: ResponsesStreamBaseState,
    pub(super) cost: StreamCost,
    pub(super) log: StreamLog,
    rewritten: BTreeMap<String, String>,
}

impl StreamEvents {
    pub(super) fn new(
        server: &Arc<ServerState>,
        setup: &StreamSetup,
        request: &AnswerRequest<'_>,
        log: StreamLog,
    ) -> Self {
        let source_key = request
            .context
            .and_then(|caller| caller.principal.source_key.0.as_ref());
        let tool_calls = request_tool_calls(server, source_key);
        let cost = StreamCost::new(server, setup, request.counter.cloned(), tool_calls);
        Self {
            base: stream_state(setup, server.shared.http.tracker.clone()),
            cost,
            log,
            rewritten: BTreeMap::new(),
        }
    }

    pub(super) async fn decode<N: NonceSource, D: SecretDiagnostics>(
        &mut self,
        bytes: &[u8],
        policy: &ResponsesIdSecurity<'_, N, D>,
        context: Option<&AuthContext>,
        redactor: &Redactor,
    ) -> Result<(IndexMap<String, Json>, bool), EventError> {
        let log = &self.log;
        let state = &mut self.base;
        // The chat iterator assembles at EOF, before the bridge yields its first done event.
        state.completed_response_logged |= log.parking.is_some() && log.request.log_bridged();
        let provider = state.custom_llm_provider.as_deref().unwrap_or_default();
        let (mut fields, terminal) = provider_event(bytes, provider)?;
        // The cache needs the provider's ID, before this caller's response ID policy runs.
        let completed = self.cost.stamp(&mut fields, state).await;
        let mut body = protect(fields, policy, context, &mut self.rewritten)?;
        if let Some(event) = completed {
            log_terminal(log, state, event, &self.rewritten, redactor).await;
            if let Some(Json::Object(response)) = body.get_mut("response")
                && let Some(Json::Object(usage)) = response.get_mut("usage")
            {
                combine(usage, &log.request.attempts.state.lock().await.usage)?;
            }
        }
        Ok((body, terminal))
    }
}

// The create stream's own accumulation state: it feeds the terminal estimate and the terminal success log.
pub(super) fn stream_state(setup: &StreamSetup, tracker: TaskTracker) -> ResponsesStreamBaseState {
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
            hooks: &VertexApiBaseHooks,
            resolution: &resolution,
        },
    };
    let mut state = base_stream_state(&BaseStreamStateInput {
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
        times: stream_times(),
        max_streaming_duration_seconds: None,
    });
    // the server's tracker, so shutdown drains the logging tasks the stream spawns
    state.pending_tasks = tracker;
    state.completed_response_cache_hit =
        (setup.custom_llm_provider == CACHED_PROVIDER).then_some(true);
    state
}

fn stream_times() -> StreamTimes {
    let now = Utc::now().fixed_offset();
    StreamTimes {
        now,
        created_timestamp: now.timestamp().to_f64().unwrap_or_default(),
    }
}

// The empty alias, provider and credential maps the create stream resolves its api base against.
#[derive(Default)]
struct StreamBase {
    aliases: BTreeMap<String, String>,
    catalog: ModelCatalog,
    known_models: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    environment: BTreeMap<String, String>,
    headers: IndexMap<String, String>,
}

mod tests;
