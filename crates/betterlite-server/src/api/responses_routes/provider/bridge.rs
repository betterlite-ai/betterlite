use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_core::api::response_synthetic_events::error::SyntheticEventsError;
use betterlite_core::api::responses_create::bridge::Created;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_create_call::error::AsyncCreateError;
use betterlite_core::api::responses_create_http::service::CreateLive;
use betterlite_core::api::responses_stream_driver::errors::TransportFailure;
use betterlite_core::api::responses_stream_driver::source::SourceFailure;
use betterlite_core::api::responses_transform::request::ResponsesRequest;
use betterlite_core::routes::CallType;
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_sdk::router_call_contract::error::GenericError;
use serde_json::Number;

use crate::api::responses_routes::continuation::{self, ContinuationError};
use crate::api::responses_routes::handler::{placed, projected, provider};
use crate::api::responses_routes::{dispatch, stream};
use crate::server::chat_setup::entry::{RowError, RowInputs};
use crate::state::ServerState;

// what the bridged Responses call answered: the response object, or its event stream with the setup the create resolved
pub(crate) enum Bridged {
    Response(Box<ResponsesApiResponse>),
    Live(Box<CreateLive>),
}

// what starting the bridged call's logging object can fail on, each cause kept for the error chain
#[derive(Debug, thiserror::Error)]
pub(crate) enum LoggingFailure {
    #[error(transparent)]
    Rewrite(ResponseRewriteError),
    #[error(transparent)]
    State(LoggingStateError),
    #[error("the gateway clock is outside the logging timestamp range")]
    Timestamp,
    #[error("the logging step reported a continuation failure: {0}")]
    Continuation(String),
}

impl From<ContinuationError> for LoggingFailure {
    fn from(error: ContinuationError) -> Self {
        match error {
            ContinuationError::Rewrite(source) => Self::Rewrite(source),
            ContinuationError::Logging(source) => Self::State(source),
            ContinuationError::Timestamp => Self::Timestamp,
            ContinuationError::Dispatch(_)
            | ContinuationError::Answer
            | ContinuationError::Anthropic => Self::Continuation(error.to_string()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum BridgedError {
    #[error(transparent)]
    Generic(GenericError),
    #[error(transparent)]
    Resolution(RowError),
    #[error("the bridged call's logging could not start")]
    Logging(#[source] LoggingFailure),
    #[error(transparent)]
    Create(AsyncCreateError),
    #[error("the Responses answer is not usable")]
    Answer(#[source] serde_json::Error),
    #[error(transparent)]
    Synthetic(SyntheticEventsError),
    #[error("the Responses event stream could not be read")]
    Transport(#[source] TransportFailure),
    #[error("the Responses event stream frame could not be decoded: {0}")]
    SourceDecode(String),
    #[error("the Responses event could not be read")]
    Decode(#[source] serde_json::Error),
    #[error("the Responses event's ids could not be encoded")]
    Rewrite(#[source] ResponseRewriteError),
    // the class an error or response.failed event maps to, with the status and code the provider sent
    #[error("the Responses stream sent an error event")]
    Event(ErrorClass),
    #[error(
        "the model answered through the chat bridge, which the interactions bridge does not adapt"
    )]
    Chat,
}

// the fields litellm.aresponses receives from the interactions bridge, as the public Responses request names them
fn wire_fields(request: &ResponsesRequest) -> BTreeMap<String, JsonValue> {
    let mut fields = request.passthrough.clone();
    fields.insert("model".to_owned(), JsonValue::Text(request.model.clone()));
    for (name, value) in [
        ("input", request.input.clone()),
        ("tools", request.tools.clone()),
        ("metadata", request.metadata.clone()),
        (
            "instructions",
            request.instructions.clone().map(JsonValue::Text),
        ),
        ("user", request.user.clone().map(JsonValue::Text)),
        ("stream", request.stream.map(JsonValue::Bool)),
        ("store", request.store.map(JsonValue::Bool)),
        (
            "temperature",
            request.temperature.clone().map(JsonValue::Number),
        ),
        ("top_p", request.top_p.clone().map(JsonValue::Number)),
        (
            "max_output_tokens",
            request
                .max_output_tokens
                .map(|count| JsonValue::Number(Number::from(count))),
        ),
    ] {
        if let Some(sent) = value {
            fields.insert(name.to_owned(), sent);
        }
    }
    fields
}

// the deployment the bridge request names: its model and provider, the api_base in its passthrough and its typed key
fn deployment_row(request: &ResponsesRequest) -> (ModelDeployment, JsonObject) {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text(request.model.clone()));
    let mut api_base = None;
    for name in ["api_base", "custom_llm_provider"] {
        if let Some(JsonValue::Text(text)) = request.passthrough.get(name) {
            params.insert(name.to_owned(), Json::Text(text.clone()));
            if name == "api_base" {
                api_base = Some(text.clone());
            }
        }
    }
    let row = ModelDeployment {
        model_name: request.model.clone(),
        litellm_params: LiteLlmParams {
            ssl_verify: None,
            model: Some(request.model.clone()),
            api_base,
            api_key: request.api_key.clone(),
            api_version: None,
            timeout: None,
            stream_timeout: None,
            max_retries: None,
            rpm: None,
            tpm: None,
            weight: None,
        },
        model_info: ModelInfo::default(),
    };
    (row, params)
}

// litellm.aresponses for the interactions bridge, over the /v1/responses route's create deps and the caller's own key
pub(crate) async fn run(
    server: &Arc<ServerState>,
    rows: &RowInputs,
    key: Option<&UserAPIKeyAuth>,
    request: &ResponsesRequest,
) -> Result<Bridged, BridgedError> {
    let mut call: ResponsesCreateCall =
        projected(&wire_fields(request)).map_err(BridgedError::Generic)?;
    call.api_key.clone_from(&request.api_key);
    let (row, params) = deployment_row(request);
    let deployment = rows
        .resolve(&row, &params)
        .map_err(BridgedError::Resolution)?;
    let call = placed(call, &deployment);
    let bridge =
        provider(Arc::clone(server), deployment, key, None).map_err(BridgedError::Generic)?;
    let mut logging = continuation::logging(server, &call.model, CallType::Aresponses, None)
        .map_err(|error| BridgedError::Logging(LoggingFailure::from(error)))?;
    let env = dispatch::environment(server, logging.start_time);
    let mut log = LogContext {
        state: &mut logging,
        env: &env,
    };
    let created = bridge
        .invoke(&call, &mut log)
        .await
        .map_err(BridgedError::Create)?;
    match created {
        Created::Responses(stamped) => Ok(Bridged::Response(Box::new(stamped.response))),
        Created::Raw(raw) => serde_json::from_str(raw.get())
            .map(|response| Bridged::Response(Box::new(response)))
            .map_err(BridgedError::Answer),
        Created::Live(live) => Ok(Bridged::Live(live)),
        Created::Synthetic(value) => stream::synthetic(*value)
            .await
            .map(|live| Bridged::Live(Box::new(live)))
            .map_err(BridgedError::Synthetic),
        Created::Chat(_) => Err(BridgedError::Chat),
    }
}

impl From<SourceFailure> for BridgedError {
    fn from(failure: SourceFailure) -> Self {
        match failure {
            SourceFailure::Transport(transport) => Self::Transport(transport),
            SourceFailure::Decode(text) => Self::SourceDecode(text),
        }
    }
}
