mod tests;

use std::fmt::Display;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{HeaderMap, Uri};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_core::operation::chat::{ChatCall as _, ChatCallInput};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_openai::chat::{ChatRequest, RequestError};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::router_core::headers;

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
    pub(super) calls: Result<ChatCalls, ChatCallsError>,
}

fn provider_request(data: &JsonMap) -> Result<ChatRequest, RequestError> {
    let mut body = data.clone();
    // B8599 keeps the original headers and key metadata for hooks only.
    body.remove("proxy_server_request");
    body.remove("metadata");
    body.remove("priority");
    let mut request = ChatRequest::parse(&serde_json::to_vec(&body)?)?;
    strip_untrusted_root_controls(&mut request.passthrough);
    Ok(request)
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

    async fn dispatch(
        &self,
        caller: &Principal,
        data: &JsonMap,
        stream: bool,
    ) -> Result<QueueAnswer, Box<ErrorClass>> {
        let calls = self.calls.as_ref().map_err(|error| self.failure(error))?;
        let request = provider_request(data).map_err(|error| self.failure(&error))?;
        let selection = self.selection(caller, request.model.as_deref()).await;
        let deployment = selection
            .pick(&calls.executor)
            .map_err(|error| self.failure(&error))?;
        let input = ChatCallInput {
            deployment: deployment.clone(),
            request: &request,
        };
        let control = calls
            .prepare(&request)
            .map_err(|error| self.failure(&error))?;
        if stream {
            let answer = calls
                .stream(input, control)
                .await
                .map_err(|error| self.failure(&error))?;
            return Ok(QueueAnswer {
                response: headers::Response::Stream,
                stream: Some(source(answer)),
            });
        }
        let answer = calls
            .complete(input, control)
            .await
            .map_err(|error| self.failure(&error))?;
        let body = serde_json::from_slice(&answer.body).map_err(|error| self.failure(&error))?;
        Ok(QueueAnswer {
            response: headers::Response::Object(body),
            stream: None,
        })
    }

    fn failure<E: Display + ?Sized>(&self, error: &E) -> Box<ErrorClass> {
        let message = self
            .state
            .executor
            .redactor
            .redact_internal_details(&error.to_string());
        Box::new(ErrorClass::Unclassified(Box::new(ErrorContext {
            message,
            model: None,
            provider: None,
            num_retries: None,
            max_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        })))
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
            return Err(self.failure(CommonProxyErrors::NoLlmRouter.as_str()));
        }
        Box::pin(self.dispatch(caller, data, stream)).await
    }
}
