mod reply;
mod tests;

use std::fmt::Display;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use axum::http::{HeaderMap, Uri};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules, chat};
use betterlite_core::operation::chat::first_message::first_message_has_content;
use betterlite_core::operation::chat::{ChatRequest as DispatchRequest, ChatResult};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::chat::{ChatRequest, MockSettings, RequestError};
use betterlite_openai::completion_chat_bridge::{ChatEndpoint, chat_endpoint};
use betterlite_openai::openai_base_config::{CatalogCapabilities, Object as JsonMap};
use betterlite_router::router_core::headers;
use uuid::Uuid;

use self::reply::Shape;
use super::super::QUEUE_CHAT;
use super::stream::source;
use crate::api::request_intake::IntakeCaller;
use crate::auth::auth_identity::AuthContext;
use crate::invitation_routes::state::{QueueAnswer, QueueCompletion};
use crate::routes::chat::streaming::ChatCalls;
use crate::routing::router_weights::{Scope, scope, strip_untrusted_root_controls};
use crate::server::error::ChatCallsError;
use crate::state::ServerState;

pub(super) struct ScheduledChat {
    pub(super) state: Arc<ServerState>,
    pub(super) registry: JSONProviderRegistry,
    pub(super) catalog: CatalogCapabilities,
    pub(super) calls: Result<Arc<ChatCalls>, Arc<ChatCallsError>>,
}

fn provider_request(data: &JsonMap) -> Result<(ChatRequest, bool), RequestError> {
    let mut body = data.clone();
    // B8599 keeps the original headers and key metadata for hooks only.
    body.remove("proxy_server_request");
    body.remove("metadata");
    body.remove("priority");
    let bytes = serde_json::to_vec(&body)?;
    let mut request = ChatRequest::parse(&bytes)?;
    strip_untrusted_root_controls(&mut request.passthrough);
    Ok((request, first_message_has_content(&bytes)))
}

impl ScheduledChat {
    async fn selection(&self, caller: &Principal, model: Option<&str>) -> Arc<Scope> {
        let intake = IntakeCaller {
            server: Some(Arc::clone(&self.state)),
            auth: Some(AuthContext {
                principal: caller.clone(),
            }),
            uri: Uri::from_static(QUEUE_CHAT),
            headers: HeaderMap::new(),
            host: None,
            client_host: None,
            event_recorder: None,
            tasks: None,
        };
        scope(&intake, model).await
    }

    fn prepare(
        &self,
        request: &mut ChatRequest,
        deployment: &ChatDeployment,
        mocks: &MockSettings,
    ) -> Shape {
        let model_cost = &self.state.executor.model_cost;
        let sets = model_cost.model_sets(&model_cost.load());
        match chat_endpoint(deployment, &sets.openai_text_completion) {
            ChatEndpoint::Text { convert: false } => return Shape::Text,
            ChatEndpoint::Text { convert: true } => return Shape::Generated,
            ChatEndpoint::Chat => allow_catalog_user(request, &deployment.provider, &self.catalog),
        }
        let provider = &self.state.config.sections.openai_provider;
        reply::chat_shape(
            deployment,
            mocks,
            &self.registry,
            provider.experimental_handler,
        )
    }

    async fn dispatch(
        &self,
        caller: &Principal,
        data: &JsonMap,
        stream: bool,
    ) -> Result<(ChatResult, Shape), ErrorClass> {
        let calls = self.calls.as_ref().map_err(|error| self.failure(error))?;
        let (mut request, has_content) =
            provider_request(data).map_err(|error| self.failure(&error))?;
        request.stream = stream;
        let selection = self.selection(caller, request.model.as_deref()).await;
        let deployment = selection
            .pick(&calls.executor)
            .map_err(|error| self.failure(&error))?;
        let shape = self.prepare(&mut request, deployment, &calls.executor.mock);
        // Core dispatch selects the text bridge and qualifies shared provider models.
        let dispatch = Dispatch::new(
            vec![deployment.clone()],
            Arc::new(NoRules),
            Arc::new(TracingCallLog),
        );
        let context = CallContext::start(CallInputs {
            now: SystemTime::now,
            id: Uuid::new_v4,
            deadline: None,
            privacy: false,
        });
        let operation = DispatchRequest {
            call_id: context.view().state.id.to_string(),
            model_id: deployment.model_id.clone(),
            request: Box::new(request),
            first_message_has_content: has_content,
            calls: Arc::<ChatCalls>::clone(calls),
            logging: None,
        };
        chat::execute(&dispatch, operation, &context)
            .await
            .map(|result| (result, shape))
            .map_err(|error| self.failure(&error))
    }

    fn failure<E>(&self, error: &E) -> ErrorClass
    where
        E: Display + ?Sized,
    {
        let message = self
            .state
            .executor
            .redactor
            .redact_internal_details(&error.to_string());
        ErrorClass::Unclassified(Box::new(ErrorContext {
            message,
            model: None,
            provider: None,
            num_retries: None,
            max_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        }))
    }
}

// Extend the executor's empty catalog policy so explicit parameter drops still win.
fn allow_catalog_user(
    request: &mut ChatRequest,
    provider: &Provider,
    catalog: &CatalogCapabilities,
) {
    let Provider::OpenAi { model } = provider else {
        return;
    };
    if !catalog.is_catalog_model(model) {
        return;
    }
    let allowed = request
        .passthrough
        .entry("allowed_openai_params".to_owned())
        .or_default();
    let user = JsonValue::String("user".to_owned());
    if allowed.is_null() {
        *allowed = JsonValue::Array(vec![user]);
        return;
    }
    if let Some(names) = allowed.as_array_mut().filter(|list| !list.contains(&user)) {
        names.push(user);
    }
}

#[async_trait]
impl QueueCompletion for ScheduledChat {
    fn healthy_deployments(&self, model: &str) -> usize {
        let Some(router) = self.state.shared.router.get() else {
            return 0;
        };
        let catalog = router.catalog_snapshot();
        catalog.name_index.get(model).map_or(0, Vec::len)
    }

    async fn complete(
        &self,
        caller: &Principal,
        data: &JsonMap,
        stream: bool,
    ) -> Result<QueueAnswer, Box<ErrorClass>> {
        if self.state.shared.router.get().is_none() {
            return Err(Box::new(
                self.failure(CommonProxyErrors::NoLlmRouter.as_str()),
            ));
        }
        let (result, shape) = Box::pin(self.dispatch(caller, data, stream)).await?;
        match result {
            ChatResult::Stream(answer) => Ok(QueueAnswer {
                response: headers::Response::Stream,
                stream: Some(source(answer)),
            }),
            ChatResult::Completion(answer) => {
                let mut body =
                    serde_json::from_slice(&answer.body).map_err(|error| self.failure(&error))?;
                reply::restore_fields(&mut body, shape);
                Ok(QueueAnswer {
                    response: headers::Response::Object(body),
                    stream: None,
                })
            }
        }
    }
}
