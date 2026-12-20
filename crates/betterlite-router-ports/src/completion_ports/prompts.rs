use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::prompt_dispatch::factory::prompt_factory;
use betterlite_router::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;
use betterlite_router::prompt_dispatch::ports::{CompilePromptCall, CompiledPrompt, PromptPorts};
use betterlite_router::prompt_dispatch::predicate::is_prompt_model;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::{DeploymentClients, PromptManagement, Routing};
use betterlite_sdk::router_completion::types::{AsyncAnswer, PromptCalls, RouterError, Selection};

use super::errors::{deployment_spec, request_model, sdk_deployment};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;

// The logging object's compile step: what the prompt factory asks the logging object for.
#[async_trait]
pub trait PromptCompiler: Send + Sync {
    async fn compile(&self, call: CompilePromptCall<'_>) -> Result<CompiledPrompt, RouterError>;
}

// get_chat_completion_prompt when no prompt management logger claims the call: the inputs come back as they went in.
pub struct UnmanagedPrompts;

#[async_trait]
impl PromptCompiler for UnmanagedPrompts {
    async fn compile(&self, call: CompilePromptCall<'_>) -> Result<CompiledPrompt, RouterError> {
        Ok(CompiledPrompt {
            model: call.model.to_owned(),
            messages: call.messages.to_vec(),
            optional_params: call.non_default_params.clone(),
        })
    }
}

// B8466's prompt management entry point: the predicate and the factory over the router's deployment list.
pub struct PromptsAdapter {
    pub source: Arc<dyn RouterSource>,
    pub routing: Arc<dyn Routing>,
    pub clients: Arc<dyn DeploymentClients>,
    pub compiler: Arc<dyn PromptCompiler>,
}

struct AdapterPorts<'call> {
    adapter: &'call PromptsAdapter,
    router: Arc<ProxyRouter>,
    calls: PromptCalls<'call>,
}

#[async_trait]
impl PromptPorts for AdapterPorts<'_> {
    type Error = RouterError;
    type Response = AsyncAnswer;

    async fn select_deployment(
        &self,
        model: &str,
        messages: &[Json],
        specific_deployment: Option<&Json>,
        request: &JsonObject,
    ) -> Result<DeploymentSpec, Self::Error> {
        let messages_value = Json::List(messages.to_vec());
        let specific = if let Some(Json::Text(value)) = specific_deployment {
            Some(value.as_str())
        } else {
            None
        };
        let selection = Selection(model, &messages_value, specific, request, None);
        deployment_spec(&self.adapter.routing.select(&selection).await?)
    }

    fn update_with_deployment(&self, request: &mut JsonObject, deployment: &DeploymentSpec) {
        if let Err(error) = self
            .adapter
            .clients
            .update(&sdk_deployment(deployment), request)
        {
            tracing::warn!("the prompt deployment kwargs update failed: {error}");
        }
    }

    async fn compile_prompt(
        &self,
        call: CompilePromptCall<'_>,
    ) -> Result<CompiledPrompt, Self::Error> {
        self.adapter.compiler.compile(call).await
    }

    fn has_deployments(&self, model: &str) -> bool {
        self.router
            .catalog_snapshot()
            .name_index
            .contains_key(model)
    }

    async fn call_direct(&self, request: JsonObject) -> Result<Self::Response, Self::Error> {
        self.calls.direct(request).await
    }

    async fn call_with_fallbacks(
        &self,
        request: JsonObject,
    ) -> Result<Self::Response, Self::Error> {
        self.calls.with_fallbacks(request).await
    }
}

#[async_trait]
impl PromptManagement for PromptsAdapter {
    fn is_prompt_management_model(&self, model: &str) -> bool {
        let Ok(router) = self.source.current() else {
            return false;
        };
        let deployments: Vec<DeploymentSpec> = router
            .catalog_snapshot()
            .models
            .iter()
            .filter(|deployment| deployment.model_name == model)
            .cloned()
            .collect();
        is_prompt_model(&deployments, &KNOWN_CALLBACKS)
    }

    async fn factory(
        &self,
        calls: PromptCalls<'_>,
        request: RequestMap,
    ) -> Result<AsyncAnswer, RouterError> {
        let router = self.source.current()?;
        let model = request_model(&request)?;
        let messages = match request.get("messages") {
            Some(Json::List(items)) => items.clone(),
            None
            | Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_),
            ) => {
                return Err(RouterError::from(
                    "the messages value must be a list of messages",
                ));
            }
        };
        let ports = AdapterPorts {
            adapter: self,
            router,
            calls,
        };
        prompt_factory(&model, &messages, request, &ports)
            .await
            .map_err(|error| RouterError::from(error.to_string()))
    }
}

mod tests;
