use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_ocr::ocr_error::OcrError;
use betterlite_ocr::ocr_input::OcrDocumentInput;
use betterlite_ocr::response::OCRResponse;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;

use super::failure::RouteError;
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::llm_api_exception::convert::{Raised, RouteCallError};
use crate::api::ocr_routes::dispatch::{Source, execute};
use crate::app::inference::router_calls::{RouterCalls, router_calls};
use crate::app::inference::router_routing::agents::AgentRoute;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::{CallFailure, MessagesCallError, MessagesCallParts, MessagesCallSteps};
use crate::state::ServerState;

const ROUTE_TYPE: &str = "aocr";

// the OCR answer and the hidden params the router's attempt wrote beside it, which carry the retry count for the headers
pub(super) struct Routed {
    pub(super) response: OCRResponse,
    pub(super) hidden: Object,
}

struct Direct {
    server: Arc<ServerState>,
    upload: Option<OcrDocumentInput>,
}

#[async_trait]
impl MessagesDispatch for Direct {
    async fn dispatch(
        &self,
        data: Object,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let upload = self.upload.clone();
        match execute(&self.server, data, upload, Source::Config).await {
            Ok(response) => Ok(answer(&response)),
            Err(error) => Err(MessagesCallError::Call(Box::new(CallFailure {
                status: error.http_status_code(),
                message: error.to_string(),
                error_type: None,
                param: None,
                headers: BTreeMap::new(),
                timeout: None,
                cooldown: None,
                provider_headers: provider_headers(&error),
            }))),
        }
    }
}

fn provider_headers(error: &OcrError) -> Option<Box<ResponseHeaders>> {
    let OcrError::Provider { headers, .. } = error else {
        return None;
    };
    Some(Box::new(headers.iter().cloned().collect()))
}

// the answer in the shape the steps carry, with the native payload in the hidden params as the router's executor keeps it
fn answer(response: &OCRResponse) -> MessagesOutcome {
    let body = serde_json::to_value(response)
        .ok()
        .and_then(|value| serde_json::from_value::<Object>(value).ok())
        .unwrap_or_default();
    let mut hidden = Object::new();
    if let Some(native) = &response.provider_native_response
        && let Ok(value) = serde_json::to_value(native)
    {
        hidden.insert("provider_native_response".to_owned(), value);
    }
    MessagesOutcome::Message { body, hidden }
}

// route_request for aocr over the call steps; the upload waits in the router's handoff under the call id until the call ends
pub(super) async fn route(
    server: &Arc<ServerState>,
    key: &UserAPIKeyAuth,
    mut data: Object,
    upload: Option<OcrDocumentInput>,
    logging: &Arc<Mutex<LoggingState>>,
) -> Result<Routed, LlmApiFailure> {
    let calls = router_calls(server).map_err(|error| {
        LlmApiFailure::from(Raised {
            status: None,
            message: error.to_string(),
        })
    })?;
    let call_id = data
        .get("litellm_call_id")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let held = upload
        .clone()
        .map(|document| calls.uploads.ocr.insert(call_id, document));
    if let Some(guard) = &held
        && let Some(JsonValue::Object(document)) = data.get_mut("document")
    {
        document.insert("file".to_owned(), JsonValue::String(guard.key.clone()));
    }
    let outcome = call_steps(server, key, upload, &calls)
        .call(data, auth_is_proxy_admin(key), Some(logging))
        .await
        .map_err(|error| {
            LlmApiFailure::from(RouteCallError {
                route_type: ROUTE_TYPE,
                error,
            })
        })?;
    response(outcome)
}

fn call_steps(
    server: &Arc<ServerState>,
    key: &UserAPIKeyAuth,
    upload: Option<OcrDocumentInput>,
    calls: &RouterCalls,
) -> MessagesCallSteps {
    let shared = &server.shared;
    let dispatch: Arc<dyn MessagesDispatch> = Arc::new(Direct {
        server: Arc::clone(server),
        upload,
    });
    let agents = AgentRoute {
        services: server.jwt_team_authorization.agents.clone(),
        key: Some(key.clone()),
        bridge: Arc::clone(&dispatch),
    };
    MessagesCallSteps::new(
        ROUTE_TYPE,
        MessagesCallParts {
            dispatch,
            routing: agents.routing(shared, ROUTE_TYPE, Arc::clone(&calls.generic), None),
            read_through: server.model_read_through.read_through.clone(),
            mock: server.config.sections.mock_testing_params,
            user_model: shared.cli.user_model.clone(),
        },
    )
}

fn response(outcome: MessagesOutcome) -> Result<Routed, LlmApiFailure> {
    let MessagesOutcome::Message { body, mut hidden } = outcome else {
        return Err(LlmApiFailure::from(Raised {
            status: None,
            message: "OCR calls do not stream".to_owned(),
        }));
    };
    let mut response: OCRResponse =
        serde_json::from_value(JsonValue::Object(body)).map_err(RouteError::from)?;
    response.provider_native_response = hidden
        .remove("provider_native_response")
        .and_then(|value| serde_json::from_value(value).ok());
    Ok(Routed { response, hidden })
}
