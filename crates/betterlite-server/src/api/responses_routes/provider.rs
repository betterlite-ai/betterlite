use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::sync::Arc;

use super::chat::BridgedReply;
use super::continuation::Continuation;
use super::{
    file_search::{self, RouteSearches},
    mcp_calls,
};
use crate::app::inference::prompt_runtime::responses::Responses;
use crate::shared_ports::vector_search::ServerVectorSearch;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_compact_http::error::ConfigFailure;
use betterlite_core::api::responses_compact_http::service::{ClientSource, SharedSession};
use betterlite_core::api::responses_create::bridge::Created;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_create::deps::ResponsesCreateDeps;
use betterlite_core::api::responses_create::execute::has_file_search_tool;
use betterlite_core::api::responses_create::interception::CreateInterception;
use betterlite_core::api::responses_create_call::deps::{AsyncCreateDeps, CreateExecution};
use betterlite_core::api::responses_create_call::error::{AsyncCreateCause, AsyncCreateError};
use betterlite_core::api::responses_create_http::service::{
    CreateHooks, CreateRequest, CreateTransport, SentReply,
};
use betterlite_core::api::responses_hook_policy::callbacks::{
    CallbackLists, CallbackValue, DeploymentHookDispatcher, NamedCallbackResolver, PolicyCallback,
};
use betterlite_core::api::responses_json::value_from_prompt;
use betterlite_core::api::responses_mcp_dispatch::gateway_ports::GatewayFollowUp;
use betterlite_core::api::responses_provider_selection::resolution::ModelResolver;
use betterlite_core::api::responses_routes::configs::ResponsesConfigs;
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_error::error::ErrorClass;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::decisions::HiddenParams;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{
    ResolutionContext, ResolutionError, ResolutionRequest, ResolvedModel, resolve,
};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::api::responses_provider_contract::records::normalize_responses_request;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use futures_util::FutureExt as _;
use http::header::{AUTHORIZATION, HeaderValue};
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use tokio::sync::OnceCell;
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
mod transport;
mod volcengine;

#[derive(Clone)]
pub(super) struct Provider {
    pub(super) caller: Option<Caller>,
    // Nested model rounds share the attempt's rejection because DispatchError drops its class and headers.
    pub(super) rejection: Arc<OnceCell<(ErrorClass, ResponseHeaders)>>,
    pub(super) stream_headers: Arc<OnceCell<HiddenParams>>,
    pub(super) auth: UserAPIKeyAuth,
    pub(super) server: Arc<ServerState>,
    pub(super) deployment: ChatDeployment,
    pub(super) chat: Result<Arc<ChatCalls>, Arc<ChatCallsError>>,
    pub(super) tool_calls: Arc<DualLocalCache>,
    // one per dispatched call: what its chat bridge answered, for the success log to carry in place of the Responses body
    pub(super) bridged: BridgedReply,
    pub(super) sdk: Arc<SdkHooks>,
}

pub(super) struct Authorized(Provider);

impl ClientSource for Provider {
    type Client = Authorized;
    fn client(
        &self,
        _verify: Option<bool>,
        _session: Option<SharedSession>,
    ) -> Result<Self::Client, ClientError> {
        Ok(Authorized(self.clone()))
    }
}

// HTTPX builds Basic from the base's userinfo when it sends, over any Authorization the headers carry
impl CreateTransport for Authorized {
    async fn send(
        &self,
        mut request: CreateRequest,
        stream: bool,
    ) -> Result<SentReply, TransportError> {
        if let Some(basic) = &self.0.deployment.authorization {
            let mut value = HeaderValue::from_str(basic.expose_secret()).map_err(|source| {
                TransportError::InvalidHeader {
                    name: AUTHORIZATION.as_str().to_owned(),
                    source,
                }
            })?;
            value.set_sensitive(true);
            request.headers.insert(AUTHORIZATION, value);
        }
        self.0.send(request, stream).await
    }
}

impl ModelResolver for Provider {
    fn resolve_model(
        &self,
        request: &ResolutionRequest<'_>,
    ) -> Result<ResolvedModel, ResolutionError> {
        let names = BTreeSet::new();
        let snapshot = self.server.shared.model_cost.load();
        // the deployment carries its row's defaults, read live per attempt, so the startup map must not restore one found unset
        let environment = BTreeMap::<String, String>::new();
        resolve(
            request,
            &ResolutionContext {
                catalog: &snapshot.catalog,
                known_model_names: &names,
                custom_providers: &names,
                environment: &environment,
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
        let configs = self.route_configs().await;
        let continuation = Continuation {
            provider: self.clone(),
            call_id: log.state.litellm_call_id.clone(),
        };
        let policy = policy_callbacks(&self.sdk);
        let gateway = self.interception(call).await;
        let admitted = mcp_calls::admitted(call, gateway.as_ref());
        let request = admitted.as_ref().unwrap_or(call);
        let discovery = discover(&self.server, request, self.caller.as_ref(), Uuid::new_v4)
            .boxed()
            .await
            .map_err(|error| AsyncCreateError {
                cause: Box::new(AsyncCreateCause::Create(error)),
                provider: call.custom_llm_provider.clone().unwrap_or_default(),
                model: call.model.clone(),
            })?;
        let env = log.env;
        let prompts = Responses::for_call(&self.server, log);
        let mut deps = self.create_deps(&configs, &continuation, &policy, gateway.as_ref());
        deps.prompts = Some(&prompts);
        let preparation = AsyncCreateDeps {
            resolver: self,
            lookup: &configs,
            prompts: Some(&prompts),
        };
        let execution = CreateExecution { deps: &deps };
        let prepared = discovery.as_ref().map_or(request, |app| &app.call);
        let answer = prompts
            .invoke(&preparation, &execution, prepared, env)
            .await?;
        Ok(match discovery {
            Some(app) => app.interleave(answer),
            None => answer,
        })
    }

    async fn interception(
        &self,
        call: &ResponsesCreateCall,
    ) -> Box<dyn CreateInterception<()> + '_> {
        let mut tools = call.tools.iter().flatten();
        if tools.any(|tool| has_file_search_tool(Some(&[value_from_prompt(&tool.0)]))) {
            let pair = (
                GatewayFollowUp { create: self },
                RouteSearches {
                    server: &self.server,
                    search: ServerVectorSearch::from_state(&self.server),
                },
            );
            Box::new(file_search::interception(self, pair).await)
        } else {
            Box::new(mcp_calls::interception(self).await)
        }
    }

    async fn route_configs(&self) -> RouteConfigs<'_> {
        let model = &self.deployment.litellm_model;
        let subscription = &self.server.subscription_runtime;
        let copilot_native = model.starts_with("github_copilot/")
            && subscription.copilot_responses_supported(model).await;
        let core = ResponsesConfigs {
            secrets: &self.server.shared.live_secrets,
            subscription,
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
