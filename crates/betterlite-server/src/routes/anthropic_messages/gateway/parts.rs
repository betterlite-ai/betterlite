use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_config::types::Config;
use betterlite_core::api::messages_advisor::credentials::{AdvisorUrlError, AdvisorUrlValidation};
use betterlite_core::api::messages_advisor::handler::AdvisorOrchestrationHandler;
use betterlite_core::api::messages_advisor::sub_call::AdvisorSubCalls;
use betterlite_core::api::messages_native_call::MessagesConfigSelector as _;
use betterlite_core::api::messages_native_execute::seams::MessagesInterceptor;
use betterlite_core::api::messages_reasoning_route::seams::{
    BridgePolicy as _, BridgeRequest, ProviderLookup, ProviderResolution as _, ResolvedTarget,
};
use betterlite_core::api::summary_model_access::settings::read_summary_settings;
use betterlite_core::responses_bridge::ModelInfoError;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_vertex::credential_sources::sdk::{CredentialClock, GoogleAuth};
use indexmap::IndexMap;
use uuid::Uuid;

use super::super::{AdvisorPolicy, advisor_policy};
use super::chat::GatewayChatCompletion;
use super::policies::{GatewayBridge, GatewayBridgeCapabilities, GatewayMetadata};
use super::{
    GatewayMessagesDispatch, GatewayParts, GatewaySetupError, cache, call_settings, context,
    gateway_selector, host,
};
use crate::messages_call::outcome::MessagesDispatch;
use crate::routes::chat::streaming::ChatCalls;
use crate::server::error::ChatCallsError;
use crate::state::ServerState;

impl AdvisorPolicy {
    pub(in crate::routes::anthropic_messages) fn dispatch(
        state: &Arc<ServerState>,
        transports: Arc<dyn AdvisorSubCalls>,
    ) -> Arc<dyn MessagesDispatch> {
        let clock = Arc::new(|| chrono::Utc::now().fixed_offset());
        let mut dispatch = GatewayMessagesDispatch::new(state, Arc::from([]), clock);
        let (settings, validator) = advisor_policy(state);
        let advisor: Arc<dyn MessagesInterceptor> = Arc::new(AdvisorOrchestrationHandler {
            settings,
            transports,
            ids: Arc::new(|| Uuid::new_v4().to_string()),
            url_validation: Arc::new(Self {
                validator,
                parts: Arc::clone(&dispatch.parts),
                state: Arc::clone(state),
            }),
        });
        dispatch.interceptors = Arc::from([advisor]);
        Arc::new(dispatch)
    }

    fn deployment_verify(&self, model: &str, base: &str) -> Option<bool> {
        let host = self.parts.host.as_ref().ok()?;
        let lookup = ProviderLookup {
            model: Some(model),
            custom_llm_provider: None,
            api_base: None,
            api_key: None,
        };
        // The messages entry resolves the model before the native call sees the caller's base.
        let target = host.anthropic.resolve(&lookup).or_else(|| {
            host.anthropic.resolve(&ProviderLookup {
                api_base: Some(base),
                ..lookup
            })
        })?;
        let selector = &self.parts.selector;
        if selector.select(&target.provider, &target.model).is_some()
            || (!self.parts.settings.use_chat_completions_url
                && routes_to_responses(host, model, &target).ok()?)
        {
            return None;
        }
        // Direct advisor calls carry no model_info, so the bridge picks the first matching model.
        let executor = &self.parts.chat.as_ref().ok()?.calls.executor;
        let deployments = &executor.deployments;
        let selected = deployments.iter().find(|row| row.litellm_model == model)?;
        executor.client.deployments.get(&selected.model_id)?;
        // outbound_client keys clients by id, so the last row with that id wins.
        let (_, entry) = deployments
            .iter()
            .zip(&self.state.config.model_list)
            .rfind(|(row, _)| row.model_id == selected.model_id)?;
        entry.litellm_params.ssl_verify
    }
}

fn routes_to_responses(
    host: &host::GatewayHost,
    requested: &str,
    target: &ResolvedTarget,
) -> Result<bool, ModelInfoError> {
    if target.provider == "openai" {
        return Ok(true);
    }
    let metadata = GatewayMetadata {
        cost: &host.anthropic.map,
    };
    let bridge = GatewayBridge {
        capabilities: GatewayBridgeCapabilities {
            metadata: &metadata,
        },
    };
    let responses_mode = |model: &str| {
        bridge
            .bridge(&BridgeRequest {
                model,
                custom_llm_provider: &target.provider,
                web_search_options: None,
                tools: None,
                reasoning_effort: &IndexMap::new(),
                api_base: None,
            })
            .map(|outcome| outcome.mode.as_deref() == Some("responses"))
    };
    // The native dispatcher preserves Responses mode when stripping the provider would lose it.
    Ok(requested != target.model && responses_mode(requested)? && !responses_mode(&target.model)?)
}

#[async_trait]
impl AdvisorUrlValidation for AdvisorPolicy {
    fn tls_verification_disabled(&self, model: &str, base: &str) -> bool {
        // Advisor sub-calls keep the hostname, so they cannot rely on address pinning.
        let verify = self.deployment_verify(model, base);
        TlsPolicy::resolve(&self.state.config, &self.state.shared.environment, verify)
            .map_or(true, |tls| tls.verification == Verification::Disabled)
    }

    fn validation_on(&self, fixed: bool) -> bool {
        self.validator.validation_on(fixed)
    }

    async fn check(&self, url: &str) -> Result<(), AdvisorUrlError> {
        self.validator.check(url).await
    }
}

// the deployments a gateway resolves a call against: config.yaml's for the route and the proxy router, a user_config router's own
pub(super) struct GatewayRows<'rows> {
    pub(super) config: &'rows Config,
    pub(super) executor: Arc<ChatExecutor>,
    pub(super) calls: Result<Arc<ChatCalls>, Arc<ChatCallsError>>,
}

// litellm_settings and general_settings are module globals every Router reads, so only the rows come from the router's config
pub(super) fn gateway_parts(
    state: &ServerState,
    rows: GatewayRows<'_>,
    clock: host::Clock,
    vertex_google: GoogleAuth,
    vertex_credential_clock: Arc<dyn CredentialClock>,
) -> GatewayParts {
    let config = &state.config;
    let host = host::build(
        state,
        rows.config,
        clock,
        vertex_google,
        vertex_credential_clock,
    )
    .map(Arc::new)
    .map_err(Arc::new);
    GatewayParts {
        settings: call_settings(config),
        summary_model: read_summary_settings(Some(&config.sections.summary_model_access)).0,
        polyfill: context::GatewayPolyfill::new(config, &rows.executor),
        executor: rows.executor,
        host,
        selector: gateway_selector(),
        chat: rows
            .calls
            .map(|calls| GatewayChatCompletion {
                calls,
                context: None,
            })
            .map_err(GatewaySetupError::Chat),
        cache: cache::GatewayCache::new(
            config,
            &state.shared.environment,
            Arc::clone(&state.shared.config_sync.runtime_overrides),
            Arc::clone(&state.shared.model_cost),
            Arc::clone(&state.anthropic_runtime.raw),
        ),
        redactor: Arc::clone(&state.redactor),
        shared: Arc::downgrade(&state.shared),
    }
}
