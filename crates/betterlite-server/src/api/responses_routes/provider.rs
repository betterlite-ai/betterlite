use std::collections::BTreeSet;
use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::responses_agentic_execution::http::ResponsesHttpExecutor;
use betterlite_core::api::responses_compact_http::service::{ClientSource, SharedSession};
use betterlite_core::api::responses_create::bridge::{BridgeCall, ChatBridge, Created};
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_create::deps::ResponsesCreateDeps;
use betterlite_core::api::responses_create::error::BridgeError;
use betterlite_core::api::responses_create_call::aresponses;
use betterlite_core::api::responses_create_call::deps::{AsyncCreateDeps, CreateExecution};
use betterlite_core::api::responses_create_call::error::AsyncCreateError;
use betterlite_core::api::responses_create_http::service::CreateHooks;
use betterlite_core::api::responses_hook_policy::callbacks::{
    CallbackLists, DeploymentHookDispatcher, NamedCallbackResolver, PolicyCallback,
};
use betterlite_core::api::responses_provider_selection::resolution::ModelResolver;
use betterlite_core::api::responses_routes::configs::ResponsesConfigs;
use betterlite_core::api::responses_routes::interception::RefusingInterception;
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{
    ResolutionContext, ResolutionError, ResolutionRequest, ResolvedModel, resolve,
};
use http::{HeaderMap, HeaderValue};
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use crate::state::ServerState;

pub(super) struct Provider {
    pub(super) server: Arc<ServerState>,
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
        resolve(
            request,
            &ResolutionContext {
                catalog: &self.server.shared.bundled_catalog,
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

#[async_trait]
impl ChatBridge<()> for Provider {
    async fn respond(
        &self,
        _call: &BridgeCall<'_>,
        _context: (),
    ) -> Result<Created<()>, BridgeError> {
        Err(BridgeError {
            message: String::from("chat bridge composition is unavailable"),
        })
    }
}

impl Provider {
    pub(super) async fn invoke(
        &self,
        call: &ResponsesCreateCall,
        log: &mut LogContext<'_, '_>,
    ) -> Result<Created<()>, AsyncCreateError> {
        let configs = ResponsesConfigs {
            environment: &self.server.shared.environment,
        };
        let mut headers = HeaderMap::new();
        if let Some(key) = &call.api_key
            && let Ok(value) = HeaderValue::from_str(&format!("Bearer {}", key.expose_secret()))
        {
            headers.insert("authorization", value);
        }
        let continuation = ResponsesHttpExecutor {
            client: self.server.shared.client.clone(),
            api_base: call.api_base.clone().unwrap_or_default(),
            provider: ProviderId::Openai,
            headers,
            model_info: None,
            deadline: self
                .server
                .executor
                .deployments
                .first()
                .map_or(std::time::Duration::from_secs(600), |deployment| {
                    deployment.timeout
                }),
        };
        let deps = ResponsesCreateDeps {
            resolver: self,
            lookup: &configs,
            configs: &configs,
            source: self,
            supplied: None,
            environment: &self.server.shared.environment,
            prompts: None,
            file_mapping: None,
            hooks: CreateHooks {
                callbacks: CallbackLists {
                    global: &[],
                    dynamic: &[],
                },
                resolver: self,
                dispatcher: self,
                executor: &continuation,
                logging: None,
            },
            interception: &RefusingInterception,
            bridge: self,
            drop_params: self
                .server
                .config
                .sections
                .drop_params
                .policy
                .global_drop_params,
            reasoning_auto_summary: false,
        };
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
}
