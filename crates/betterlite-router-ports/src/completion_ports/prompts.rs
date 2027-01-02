use betterlite_prompts::orchestration::prompt_orchestration::PromptOrchestrationError;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::responses_create_call::deps::prompt_status;
use betterlite_core::api::responses_provider_selection::prompting::{
    PromptFactoryError as BackendError, PromptRuntimeError,
};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::prompt_dispatch::factory::{PromptFactoryError, prompt_factory};
use betterlite_router::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;
use betterlite_router::prompt_dispatch::ports::{
    CompilePromptCall, CompiledPrompt, PromptPorts, PromptSelection,
};
use betterlite_router::prompt_dispatch::predicate::is_prompt_model;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_completion::ports::{DeploymentClients, PromptManagement, Routing};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, Picked, PromptCalls, RouterError, Selection,
};
use thiserror::Error;

use super::error_classes::context;
use super::errors::{deployment_spec, request_model, sdk_deployment};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;

#[derive(Debug, Error)]
#[error("{source}")]
pub struct PromptFailure {
    #[source]
    pub source: Box<PromptRuntimeError>,
}

impl From<PromptFailure> for RouterError {
    fn from(error: PromptFailure) -> Self {
        let details = context(error.to_string(), None, None);
        let class = match prompt_status(&error.source) {
            500 | 502
                if matches!(
                    error.source.as_ref(),
                    PromptRuntimeError::Compile(failure) if matches!(failure.as_ref(), PromptOrchestrationError::Compile {
                        source: BackendError::GitLab(_)
                            | BackendError::Generic(_)
                            | BackendError::Dotprompt(_),
                        ..
                    })
                ) =>
            {
                ErrorClass::Unclassified(Box::new(details))
            }
            400 => ErrorClass::BadRequest(Box::new(ResponseDetails::from(details))),
            502 => ErrorClass::BadGateway(Box::new(details)),
            _ => ErrorClass::InternalServer(Box::new(details)),
        };
        Self::from(class)
    }
}

// The logging object's compile step: what the prompt factory asks the logging object for.
#[async_trait]
pub trait PromptCompiler: Send + Sync {
    async fn compile(
        &self,
        call: CompilePromptCall<'_>,
        _logging: Option<&LoggingHandle>,
    ) -> Result<CompiledPrompt, PromptFailure>;
}

// get_chat_completion_prompt when no prompt management logger claims the call: the inputs come back as they went in.
pub struct UnmanagedPrompts;

#[async_trait]
impl PromptCompiler for UnmanagedPrompts {
    async fn compile(
        &self,
        call: CompilePromptCall<'_>,
        _logging: Option<&LoggingHandle>,
    ) -> Result<CompiledPrompt, PromptFailure> {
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

impl AdapterPorts<'_> {
    async fn pick(
        &self,
        call: PromptSelection<'_>,
        request: &JsonObject,
    ) -> Result<Picked, RouterError> {
        let model = call.model;
        let messages = Json::List(call.messages.to_vec());
        // specific_deployment is bool | None: True pins the deployment the model names
        let specific = match call.specific_deployment {
            None | Some(Json::Null | Json::Bool(false)) => None,
            Some(Json::Bool(true)) => Some(model),
            Some(Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
                let message = String::from("specific_deployment must be a boolean");
                return Err(RouterError::from(ErrorClass::BadRequest(Box::new(
                    ResponseDetails::<400>::from(context(message, Some(model), Some(""))),
                ))));
            }
        };
        let caller = self.calls.1.caller.as_deref();
        let selection = Selection(model, &messages, specific, request, caller, None);
        self.adapter.routing.select_editing(&selection).await
    }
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
        let call = PromptSelection {
            model,
            messages,
            specific_deployment,
        };
        let picked = self.pick(call, request).await?;
        deployment_spec(&picked.deployment)
    }

    async fn select_editing(
        &self,
        call: PromptSelection<'_>,
        request: &mut JsonObject,
    ) -> Result<DeploymentSpec, Self::Error> {
        let picked = self.pick(call, request).await?;
        // the hook's messages stay a local of async_get_available_deployment, so only the request keeps its writes
        deployment_spec(&picked.apply(request, &mut Json::Null))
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
        self.adapter
            .compiler
            .compile(call, self.calls.1.logging.as_ref())
            .await
            .map_err(RouterError::from)
    }

    fn has_deployments(&self, model: &str) -> bool {
        !model_list(&self.router, model).is_empty()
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
        is_prompt_model(&model_list(&router, model), &KNOWN_CALLBACKS)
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
            .map_err(|error| match error {
                PromptFactoryError::Port(port) => port,
                PromptFactoryError::Identity(_) | PromptFactoryError::DeploymentModel => {
                    RouterError::from(error.to_string())
                }
            })
    }
}

// Router.get_model_list(model_name=model); a catalog row it cannot read leaves the model without deployments
fn model_list(router: &ProxyRouter, model: &str) -> Vec<DeploymentSpec> {
    let snapshot = router.catalog_snapshot();
    let indexes = router.indexes_snapshot();
    let queries = router.catalog_queries(&snapshot, &indexes);
    match queries.lookup.get_model_list(Some(model), None) {
        Ok(deployments) => deployments,
        Err(error) => {
            tracing::warn!("the model list for {model} could not be read: {error}");
            Vec::new()
        }
    }
}

mod tests;
