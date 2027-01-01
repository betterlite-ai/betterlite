use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::http::header::CONTENT_TYPE;
use betterlite_config::api::realtime_http_calls::RealtimeHttpCallSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::realtime_http_calls::RealtimeHttpCalls;
use betterlite_core::api::realtime_http_calls::call::{CallCommon, RealtimeCallsCall};
use betterlite_core::api::realtime_http_calls::dispatch::{
    RealtimeHttpDispatch, RealtimeHttpRequest,
};
use betterlite_core::api::realtime_http_calls::provider::RealtimeHttpConfig;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_http::client_kind::SuppliedClient;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_provider::api::realtime_http_transport::TransportDeps;
use betterlite_provider::api::realtime_http_transport::calls::calls_post;
use betterlite_provider::api::realtime_http_transport::client::RealtimeClientSource;
use betterlite_provider::api::realtime_http_transport::error::RealtimeHttpError;
use betterlite_provider::api::realtime_http_transport::session::session_post;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use bytes::Bytes;
use chrono::Utc;
use indexmap::IndexMap;
use uuid::Uuid;

use crate::api::realtime_routes::{
    RealtimeCallsExchange, RealtimeFailure, RoutedCalls, UpstreamAnswer,
};
use crate::api::realtime_secret_routes::call::header_order;
use crate::app::inference::router_calls::realtime_executors::{AttemptFailure, WebRtcTransport};
use crate::state::ServerState;

use self::endpoint::{EndpointCall, endpoint_request};

mod endpoint;
mod tests;

const CALL_TYPE: &str = "arealtime_calls";

// The provider transport behind the handler's dispatch port, with the server's pooled client and resolution state.
pub(super) struct Transport {
    executor: Arc<ChatExecutor>,
    client: ProxiedClient,
    // each call resolves its provider over the map this store holds when the call starts
    model_cost: Arc<CatalogStore>,
    environment: BTreeMap<String, String>,
    known_model_names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    registry: JSONProviderRegistry,
    settings: RealtimeHttpCallSettings,
    secrets: LiveSecrets,
}

impl Transport {
    // the oracle cases reach this server wiring; no in-scope unit test does
    #[cfg_attr(test, mutants::skip)]
    pub(super) fn build(state: &Arc<ServerState>, request_timeout_seconds: f64) -> Self {
        let config = &state.config;
        Self {
            executor: Arc::clone(&state.executor),
            client: state.shared.client.clone(),
            model_cost: Arc::clone(&state.shared.model_cost),
            environment: state.shared.environment.clone(),
            known_model_names: config
                .model_list
                .iter()
                .map(|deployment| deployment.model_name.clone())
                .collect(),
            custom_providers: BTreeSet::new(),
            registry: JSONProviderRegistry::load(),
            settings: RealtimeHttpCallSettings::from_config(config, request_timeout_seconds),
            secrets: state.shared.live_secrets.clone(),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    fn resolution<'call>(
        &'call self,
        snapshot: &'call CatalogSnapshot,
    ) -> ResolutionContext<'call> {
        ResolutionContext {
            catalog: snapshot.catalog.as_ref(),
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: self.registry.clone(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        }
    }

    // B247's state for one call, with no callbacks registered to hand records to.
    #[cfg_attr(test, mutants::skip)]
    fn logging_state(&self) -> Result<LoggingState, LoggingStateError> {
        LoggingState::new(
            LoggingInit {
                model: String::new(),
                call_type: CALL_TYPE.to_owned(),
                start_time: Utc::now().fixed_offset(),
                litellm_call_id: Uuid::new_v4().to_string(),
                function_id: String::new(),
                messages: None,
                stream: None,
                litellm_trace_id: None,
                kwargs: IndexMap::new(),
                litellm_params: IndexMap::new(),
                callback_dynamic_params: IndexMap::new(),
                trusted_callback_vars: Vec::new(),
                standard_built_in_tools_params: IndexMap::new(),
                dynamic_callbacks: DynamicCallbacks::default(),
                applied_guardrails: None,
                request_logging: RequestLoggingFlags::default(),
                callback_policy: CallbackPolicy::default(),
            },
            CorrelationSetup {
                context: &mut CorrelationContext::default(),
                settings: CorrelationSettings::default(),
            },
            &self.executor.redactor,
            || Uuid::new_v4().to_string(),
            Duration::default,
        )
    }
}

struct Offer<'call> {
    transport: &'call Transport,
    header_order: Vec<&'call str>,
}

impl Offer<'_> {
    #[cfg_attr(test, mutants::skip)]
    fn deps<'deps>(
        &'deps self,
        config: Option<&'deps RealtimeHttpConfig>,
        supplied: Option<SuppliedClient<'deps, ProxiedClient>>,
    ) -> TransportDeps<'deps, RealtimeHttpConfig> {
        TransportDeps {
            config,
            source: self,
            supplied,
            limits: ApiLimits::default(),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    async fn perform(
        &self,
        request: RealtimeHttpRequest<'_>,
        logging: &mut LoggingState,
    ) -> Result<UpstreamResponse, RealtimeHttpError> {
        let env = PrePostEnv {
            debug: DebugSettings::default(),
            globals: GlobalFlags::default(),
            decision: Decision {
                content: false,
                key_info: false,
            },
            redactor: &self.transport.executor.redactor,
            log: &TracingSink,
            input_callbacks: &[],
            sentry: None,
            logger_fn: None,
            now: logging.start_time,
        };
        let mut log = LogContext {
            state: logging,
            env: &env,
        };
        let endpoint = endpoint_request(request);
        let deps = self.deps(endpoint.config, endpoint.supplied);
        match endpoint.call {
            EndpointCall::Calls(call) => calls_post(&deps, &call, &mut log).await,
            EndpointCall::Session(call) => session_post(&deps, &call, &mut log).await,
        }
    }
}

impl RealtimeClientSource for Offer<'_> {
    #[cfg_attr(test, mutants::skip)]
    fn client(&self) -> Result<ProxiedClient, ClientError> {
        Ok(self.transport.client.clone())
    }

    fn header_order(&self) -> &[&str] {
        &self.header_order
    }
}

impl RealtimeHttpDispatch for Offer<'_> {
    type Error = RealtimeHttpError;

    fn exchange(
        &self,
        request: RealtimeHttpRequest<'_>,
        logging: &mut LoggingState,
    ) -> impl Future<Output = Result<UpstreamResponse, RealtimeHttpError>> + Send {
        self.perform(request, logging)
    }
}

#[async_trait]
impl WebRtcTransport for Transport {
    async fn send_offer(
        &self,
        exchange: RealtimeCallsExchange<'_>,
    ) -> Result<UpstreamAnswer, AttemptFailure> {
        let ephemeral_key = exchange.data.text_field("openai_ephemeral_key")?;
        let call = RealtimeCallsCall {
            common: call_common(exchange.routed, &exchange.data.fields),
            openai_ephemeral_key: ephemeral_key,
            sdp_body: exchange.data.sdp_body.as_ref(),
            session: exchange.data.fields.get("session"),
        };
        let mut logging = self
            .logging_state()
            .map_err(|error| RealtimeFailure::internal(error.to_string()))?;
        let model_cost = self.model_cost.load();
        let offer = Offer {
            transport: self,
            header_order: header_order(&exchange.data.fields),
        };
        let calls = RealtimeHttpCalls {
            dispatch: &offer,
            settings: &self.settings,
            secrets: &self.secrets,
            resolution: self.resolution(&model_cost),
        };
        calls
            .arealtime_calls(call, &mut logging)
            .await
            .map(answer)
            .map_err(AttemptFailure::Http)
    }
}

#[cfg_attr(test, mutants::skip)]
fn call_common<'call>(routed: &'call RoutedCalls, kwargs: &'call RequestData) -> CallCommon<'call> {
    CallCommon {
        model: Some(routed.litellm_model.as_str()),
        timeout: Some(routed.timeout_seconds),
        api_base: routed.api_base.as_deref(),
        api_key: routed.api_key.as_ref(),
        api_version: routed.api_version.as_deref(),
        extra_headers: routed.extra_headers.as_ref(),
        client: None,
        kwargs,
    }
}

#[cfg_attr(test, mutants::skip)]
fn answer(response: UpstreamResponse) -> UpstreamAnswer {
    let content_type = response
        .headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    UpstreamAnswer {
        status: response.status,
        content_type,
        body: Bytes::from(response.body),
    }
}
