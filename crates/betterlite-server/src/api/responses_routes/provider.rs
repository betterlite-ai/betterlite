use std::collections::BTreeSet;
use std::convert::Infallible;
use std::sync::Arc;

use super::chat::BridgedReply;
use super::continuation::Continuation;
use super::mcp_calls;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_compact_http::error::ConfigFailure;
use betterlite_core::api::responses_compact_http::service::{ClientSource, SharedSession};
use betterlite_core::api::responses_create::bridge::Created;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_create::deps::ResponsesCreateDeps;
use betterlite_core::api::responses_create::interception::CreateInterception;
use betterlite_core::api::responses_create_call::aresponses;
use betterlite_core::api::responses_create_call::deps::{AsyncCreateDeps, CreateExecution};
use betterlite_core::api::responses_create_call::error::{AsyncCreateCause, AsyncCreateError};
use betterlite_core::api::responses_create_http::service::CreateHooks;
use betterlite_core::api::responses_hook_policy::callbacks::{
    CallbackLists, CallbackValue, DeploymentHookDispatcher, NamedCallbackResolver, PolicyCallback,
};
use betterlite_core::api::responses_provider_selection::resolution::ModelResolver;
use betterlite_core::api::responses_routes::configs::ResponsesConfigs;
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{
    ResolutionContext, ResolutionError, ResolutionRequest, ResolvedModel, resolve,
};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::api::responses_provider_contract::records::normalize_responses_request;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use uuid::Uuid;

use self::configs::RouteConfigs;
use crate::app::inference::sdk_hooks::SdkHooks;
use crate::app::inference::sdk_hooks::responses::policy_callbacks;
use crate::app::mcp::transport::responses::{Caller, discover};
use crate::routes::chat::streaming::ChatCalls;
use crate::server::error::ChatCallsError;
use crate::state::ServerState;

mod configs;
mod databricks;
mod derived;
mod volcengine;

#[derive(Clone)]
pub(super) struct Provider {
    pub(super) caller: Option<Arc<Caller>>,
    pub(super) auth: UserAPIKeyAuth,
    pub(super) server: Arc<ServerState>,
    pub(super) deployment: ChatDeployment,
    pub(super) chat: Result<Arc<ChatCalls>, Arc<ChatCallsError>>,
    pub(super) tool_calls: Arc<DualLocalCache>,
    // one per dispatched call: what its chat bridge answered, for the success log to carry in place of the Responses body
    pub(super) bridged: BridgedReply,
    pub(super) sdk: Arc<SdkHooks>,
}

impl ClientSource for Provider {
    type Client = ProxiedClient;
    fn client(
        &self,
        _verify: Option<bool>,
        _session: Option<SharedSession>,
    ) -> Result<Self::Client, ClientError> {
        Ok(self.server.shared.client.clone())
    }
}

impl ModelResolver for Provider {
    fn resolve_model(
        &self,
        request: &ResolutionRequest<'_>,
    ) -> Result<ResolvedModel, ResolutionError> {
        let names = BTreeSet::new();
        let snapshot = self.server.shared.model_cost.load();
        resolve(
            request,
            &ResolutionContext {
                catalog: &snapshot.catalog,
                known_model_names: &names,
                custom_providers: &names,
                environment: &self.server.shared.environment,
                registry: JSONProviderRegistry::load(),
                policies: ProviderPolicies::default(),
                globals: GlobalCredentials::from(&self.server.config),
            },
        )
    }
}

impl NamedCallbackResolver for Provider {
    fn resolve(&self, _name: &str) -> Option<PolicyCallback> {
        None
    }
}

#[async_trait]
impl DeploymentHookDispatcher for Provider {
    type Error = Infallible;
    async fn pre_call_deployment_hook(
        &self,
        _request: IndexMap<String, Json>,
        _kind: &str,
    ) -> Result<Option<IndexMap<String, Json>>, Self::Error> {
        Ok(None)
    }
}

type RouteDeps<'call> =
    ResponsesCreateDeps<'call, Provider, RouteConfigs<'call>, Provider, Continuation, ()>;

impl Provider {
    pub(super) fn mcp_round(&self) -> Self {
        Self {
            bridged: BridgedReply::default(),
            ..self.clone()
        }
    }

    pub(super) async fn invoke(
        &self,
        call: &ResponsesCreateCall,
        log: &mut LogContext<'_, '_>,
    ) -> Result<Created<()>, AsyncCreateError> {
        let gateway = mcp_calls::interception(self).await;
        let admitted = mcp_calls::admitted(call, &gateway);
        let request = admitted.as_ref().unwrap_or(call);
        let caller = self.caller.as_deref();
        let discovery = discover(&self.server, request, caller, Uuid::new_v4)
            .boxed()
            .await
            .map_err(|error| AsyncCreateError {
                cause: Box::new(AsyncCreateCause::Create(error)),
                provider: call.custom_llm_provider.clone().unwrap_or_default(),
                model: call.model.clone(),
            })?;
        let prepared = discovery.as_ref().map_or(request, |app| &app.call);
        let answer = self.invoke_prepared(prepared, log, &gateway).await?;
        Ok(match discovery {
            Some(app) => app.interleave(answer),
            None => answer,
        })
    }

    async fn invoke_prepared(
        &self,
        call: &ResponsesCreateCall,
        log: &mut LogContext<'_, '_>,
        gateway: &dyn CreateInterception<()>,
    ) -> Result<Created<()>, AsyncCreateError> {
        // LiteLLM consults the gate only for a github_copilot provider; every other provider stays false
        let copilot_native = self.deployment.litellm_model.starts_with("github_copilot/")
            && self
                .server
                .subscription_runtime
                .copilot_responses_supported(&self.deployment.litellm_model)
                .await;
        let configs = self.route_configs(copilot_native);
        let continuation = Continuation {
            provider: self.clone(),
            call_id: log.state.litellm_call_id.clone(),
        };
        let policy = policy_callbacks(&self.sdk);
        let deps = self.create_deps(&configs, &continuation, &policy, gateway);
        aresponses(
            &AsyncCreateDeps {
                resolver: self,
                lookup: &configs,
                prompts: None,
            },
            &CreateExecution { deps: &deps },
            call,
            (),
            log,
        )
        .await
    }

    fn route_configs(&self, copilot_native: bool) -> RouteConfigs<'_> {
        let core = ResponsesConfigs {
            environment: &self.server.shared.environment,
            subscription: &self.server.subscription_runtime,
            copilot_native,
            normalize: |data| {
                let params = transcode(&data).map_err(ConfigFailure::new)?;
                transcode(&normalize_responses_request(&params)).map_err(ConfigFailure::new)
            },
        };
        RouteConfigs {
            core,
            environment: &self.server.shared.environment,
            client: self.server.shared.client.clone(),
            secrets: SecretLookup::environment_only(),
            live_secrets: self.server.shared.live_secrets.clone(),
            regional: &self.server.config.sections.regional_host_keys,
        }
    }

    fn create_deps<'call>(
        &'call self,
        configs: &'call RouteConfigs<'call>,
        continuation: &'call Continuation,
        policy: &'call [CallbackValue],
        interception: &'call dyn CreateInterception<()>,
    ) -> RouteDeps<'call> {
        ResponsesCreateDeps {
            resolver: self,
            lookup: configs,
            configs,
            source: self,
            supplied: None,
            environment: &self.server.shared.environment,
            prompts: None,
            file_mapping: None,
            hooks: CreateHooks {
                callbacks: CallbackLists {
                    global: policy,
                    dynamic: &[],
                },
                resolver: self,
                dispatcher: self,
                executor: continuation,
                logging: None,
            },
            interception,
            bridge: self,
            drop_params: self
                .server
                .config
                .sections
                .drop_params
                .policy
                .global_drop_params,
            reasoning_auto_summary: false,
        }
    }
}
