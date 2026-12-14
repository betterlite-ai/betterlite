mod ports;
mod provider;
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use betterlite_config::sections::openai_credentials::Settings as Credentials;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::dispatch::{Dispatch, NoRules, log::TracingCallLog};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{
    ResolutionContext, ResolutionError, ResolutionRequest, ResolvedModel, resolve,
};
use betterlite_openai::chat::{
    MockSettings,
    deployment::{ChatDeployment, DeploymentError, OpenAiDefaults},
    response::ChatResponse,
};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use betterlite_policy::policy_suggester::SUGGEST_TOOL_NAME;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_redact::{
    error::RedactionError,
    secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor},
};
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use betterlite_sdk::call_wrapper::{error::CallError, target::CallTarget as _};
use betterlite_sdk::completion_call::{
    bridge_facts::ModelBridgeFacts,
    ports::{NoFoundryRules, NoMcpLoop},
    target::CompletionTarget,
    target_async::AsyncCompletionTarget,
};
use betterlite_sdk::completion_request::{args::CompletionSettings, ports::CompletionPorts};
use serde::Deserialize as _;
use serde_json::Number;
use thiserror::Error;

use self::ports::{Runtime, listed_params};
use self::provider::ProviderChat;
use super::{PolicySuggestModel, SuggestModelError, SuggestModelReply, SuggestModelRequest};

pub struct SdkSuggestModel {
    chat: Arc<ProviderChat>,
    catalog: Arc<ModelCatalog>,
    registry: JSONProviderRegistry,
    names: BTreeSet<String>,
    credentials: Credentials,
    runtime: Arc<Runtime>,
}

#[derive(Debug, Error)]
enum CompletionError {
    #[error(transparent)]
    Resolve(#[from] ResolutionError),
    #[error(transparent)]
    Deployment(#[from] DeploymentError),
    #[error(transparent)]
    Redaction(#[from] RedactionError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Call(#[from] CallError),
    #[error("expected a non-streaming completion with a choice")]
    NoChoice,
}

impl SdkSuggestModel {
    #[must_use]
    pub fn new(client: ProxiedClient, environment: BTreeMap<String, String>) -> Self {
        let catalog = BundledCatalog::default().get();
        let models = CompletionCatalog::new(&catalog);
        let composition = Arc::new(Composition::from_environment(environment));
        let configured = |name: &str| {
            composition
                .environment
                .get(name)
                .filter(|text| !text.is_empty())
                .cloned()
        };
        let credentials = Credentials {
            api_base: configured("OPENAI_BASE_URL")
                .or_else(|| configured("OPENAI_API_BASE"))
                .unwrap_or_else(|| Credentials::default().api_base),
            organization: configured("OPENAI_ORGANIZATION"),
        };
        Self {
            chat: Arc::new(ProviderChat {
                client,
                composition,
                capabilities: CatalogCapabilities {
                    chat_models: models.chat_models,
                    text_models: models.text_models,
                },
            }),
            catalog,
            credentials,
            registry: JSONProviderRegistry::load(),
            names: BTreeSet::new(),
            runtime: Arc::new(Runtime(Instant::now())),
        }
    }

    fn context(&self) -> ResolutionContext<'_> {
        ResolutionContext {
            catalog: &self.catalog,
            known_model_names: &self.names,
            custom_providers: &self.names,
            environment: &self.chat.composition.environment,
            registry: self.registry.clone(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        }
    }

    fn resolved(&self, model: &str) -> Result<ResolvedModel, ResolutionError> {
        resolve(
            &ResolutionRequest {
                model,
                custom_llm_provider: None,
                api_base: None,
                api_key: None,
            },
            &self.context(),
        )
    }

    fn deployment(&self, model: &str) -> Result<ChatDeployment, CompletionError> {
        let resolved = self.resolved(model)?;
        let key = self.chat.composition.secret("OPENAI_API_KEY");
        let defaults = OpenAiDefaults {
            api_bases: vec![self.credentials.api_base.clone()],
            api_keys: key.into_iter().collect(),
            organization: self.credentials.organization.clone(),
            request_timeout: None,
            global_drop_params: true,
        };
        // Dispatch looks up the resolved model id, even when the caller supplied a provider prefix.
        let declared = ModelDeployment {
            model_name: model.to_owned(),
            model_info: ModelInfo {
                id: Some(resolved.model),
                access_groups: Vec::new(),
            },
            litellm_params: LiteLlmParams {
                model: Some(model.to_owned()),
                api_base: resolved.api_base,
                api_key: resolved.api_key,
                ssl_verify: None,
                api_version: None,
                timeout: None,
                stream_timeout: None,
                max_retries: Some(0),
                rpm: None,
                tpm: None,
                weight: None,
            },
        };
        Ok(ChatDeployment::resolve_with(
            &declared,
            &defaults,
            None,
            &self.context(),
        )?)
    }

    async fn complete(
        &self,
        request: &SuggestModelRequest,
    ) -> Result<SuggestModelReply, CompletionError> {
        let deployment = self.deployment(&request.model)?;
        let bridge = ModelBridgeFacts {
            facts: self,
            foundry: &NoFoundryRules,
            openai: self.credentials.clone(),
            litellm_api_base: None,
        };
        let target = AsyncCompletionTarget {
            inner: self.target(deployment, &bridge)?,
            callbacks: &[],
            fake_stream: self.runtime.as_ref(),
        };
        first_tool(target.call(arguments(request)?, None).await?)
    }

    fn target<'call>(
        &'call self,
        deployment: ChatDeployment,
        bridge: &'call ModelBridgeFacts<'call, NoFoundryRules>,
    ) -> Result<CompletionTarget<'call>, CompletionError> {
        let runtime = self.runtime.as_ref();
        Ok(CompletionTarget {
            settings: CompletionSettings::default(),
            ports: CompletionPorts {
                model_metadata: self,
                prompt: runtime,
                bridge,
                pricing: runtime,
                logging: runtime,
                timeout: runtime,
            },
            dispatch: Arc::new(Dispatch::new(
                vec![deployment],
                Arc::new(NoRules),
                Arc::new(TracingCallLog),
            )),
            calls: Arc::<ProviderChat>::clone(&self.chat),
            mock: MockSettings::default(),
            ids: Arc::<Runtime>::clone(&self.runtime),
            clock: Arc::<Runtime>::clone(&self.runtime),
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
            mcp: &NoMcpLoop,
            sleeper: runtime,
            stream_bytes: self.chat.client.limits.body_bytes,
        })
    }
}

fn arguments(request: &SuggestModelRequest) -> Result<RequestMap, serde_json::Error> {
    let temperature = request.temperature.to_string().parse::<Number>()?;
    let message = |role: &str, content: &str| {
        Json::Object(RequestMap::from([
            (String::from("role"), Json::Text(role.to_owned())),
            (String::from("content"), Json::Text(content.to_owned())),
        ]))
    };
    let messages = vec![
        message("system", &request.system_prompt),
        message("user", &request.user_prompt),
    ];
    let tool = Json::deserialize(&request.tool)?;
    let function = RequestMap::from([(
        String::from("name"),
        Json::Text(SUGGEST_TOOL_NAME.to_owned()),
    )]);
    let choice = RequestMap::from([
        (String::from("type"), Json::Text(String::from("function"))),
        (String::from("function"), Json::Object(function)),
    ]);
    Ok(RequestMap::from([
        (String::from("model"), Json::Text(request.model.clone())),
        (String::from("messages"), Json::List(messages)),
        (String::from("tools"), Json::List(vec![tool])),
        (String::from("tool_choice"), Json::Object(choice)),
        (String::from("temperature"), Json::Number(temperature)),
        (String::from("drop_params"), Json::Bool(true)),
        (String::from("stream"), Json::Bool(false)),
    ]))
}

fn first_tool(answer: CallOutcome) -> Result<SuggestModelReply, CompletionError> {
    let CallOutcome::Response(body) = answer else {
        return Err(CompletionError::NoChoice);
    };
    let completion: ChatResponse = serde_json::from_value(serde_json::to_value(body)?)?;
    let choice = completion
        .choices
        .into_iter()
        .next()
        .ok_or(CompletionError::NoChoice)?;
    let tool_arguments = choice
        .message
        .tool_calls
        .into_iter()
        .flatten()
        .next()
        .map(|call| call.function.arguments);
    Ok(SuggestModelReply { tool_arguments })
}

impl PolicySuggestModel for SdkSuggestModel {
    fn supported_params(&self, model: &str, provider: Option<&str>) -> Option<Vec<String>> {
        let params = listed_params(self, model, provider)?;
        Some(params.into_iter().map(str::to_owned).collect())
    }

    async fn select_templates(
        &self,
        request: &SuggestModelRequest,
    ) -> Result<SuggestModelReply, SuggestModelError> {
        Box::pin(self.complete(request))
            .await
            .map_err(|error| SuggestModelError {
                message: error.to_string(),
            })
    }
}
