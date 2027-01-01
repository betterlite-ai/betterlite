use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue as WireValue;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_create::bridge::Created;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_stream_driver::source::PayloadSource;
use betterlite_core::api::responses_transform::request::ResponsesRequest;
use betterlite_core::routes::CallType;
use betterlite_error::error::class_message;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use secrecy::ExposeSecret as _;
use serde_json::Number;

use crate::api::responses_routes::handler::{placed, projected, provider};
use crate::api::responses_routes::{continuation, dispatch, stream};
use crate::server::chat_setup::entry::RowInputs;
use crate::state::ServerState;

// what the bridged Responses call answered: the response object, or the payloads of its event stream
pub(crate) enum Bridged {
    Response(Box<ResponsesApiResponse>),
    Live(Box<dyn PayloadSource>),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum BridgedError {
    #[error("{0}")]
    Request(String),
    #[error("the Responses call failed: {message}")]
    Create { status: u16, message: String },
    #[error("the Responses answer is not usable: {0}")]
    Answer(String),
    #[error("the Responses event stream failed: {0}")]
    Stream(String),
    #[error(
        "the model answered through the chat bridge, which the interactions bridge does not adapt"
    )]
    Chat,
}

// the fields litellm.aresponses receives from the interactions bridge, as the public Responses request names them
fn wire_fields(request: &ResponsesRequest) -> Result<BTreeMap<String, WireValue>, BridgedError> {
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
    transcode(&fields).map_err(|error| BridgedError::Request(error.to_string()))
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
    if let Some(key) = &request.api_key {
        params.insert(
            "api_key".to_owned(),
            Json::Text(key.expose_secret().to_owned()),
        );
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

// litellm.aresponses for the interactions bridge, over the /v1/responses route's create deps
pub(crate) async fn run(
    server: &Arc<ServerState>,
    rows: &RowInputs,
    request: &ResponsesRequest,
) -> Result<Bridged, BridgedError> {
    let projected_call: ResponsesCreateCall = projected(&wire_fields(request)?)
        .map_err(|error| BridgedError::Request(class_message(&error.class())))?;
    let mut call = projected_call;
    call.api_key.clone_from(&request.api_key);
    let (row, params) = deployment_row(request);
    let deployment = rows
        .resolve(&row, &params)
        .map_err(|error| BridgedError::Request(error.to_string()))?;
    let call = placed(call, &deployment);
    let bridge = provider(Arc::clone(server), deployment, None, None)
        .map_err(|error| BridgedError::Request(class_message(&error.class())))?;
    let mut logging = continuation::logging(server, &call.model, CallType::Aresponses, None)
        .map_err(|error| BridgedError::Answer(error.to_string()))?;
    let env = dispatch::environment(server, logging.start_time);
    let mut log = LogContext {
        state: &mut logging,
        env: &env,
    };
    let created = bridge.invoke(&call, &mut log).await.map_err(|error| {
        let failure = error.sdk_failure(&server.executor.redactor);
        BridgedError::Create {
            status: failure.status,
            message: failure.message,
        }
    })?;
    match created {
        Created::Responses(stamped) => Ok(Bridged::Response(Box::new(stamped.response))),
        Created::Raw(raw) => serde_json::from_str(raw.get())
            .map(|response| Bridged::Response(Box::new(response)))
            .map_err(|error| BridgedError::Answer(error.to_string())),
        Created::Live(live) => Ok(Bridged::Live(live.source)),
        Created::Synthetic(value) => stream::synthetic(*value)
            .await
            .map(|live| Bridged::Live(live.source))
            .map_err(|error| BridgedError::Answer(error.to_string())),
        Created::Chat(_) => Err(BridgedError::Chat),
    }
}
