use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Extension, Request};
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::image_routes::decode_image_routes;
use betterlite_core::api::request_destination::destination::{
    DestinationField, reject_url_valued_destination,
};
use betterlite_core::api::request_destination::model::{
    InferenceModelKind, resolve_inference_model,
};
use betterlite_core::operation::Operation;
use betterlite_core::operation::image_generation::{
    ImageGenerationCall as GenerationPort, ImageGenerationRequest, ImageGenerationResult,
    ImageRouteFailure,
};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::image_generation::call::{
    ImageGenerationCall as SdkImageGenerationCall, prepare_image_call,
};
use betterlite_openai::image_generation::request::send_image_generation;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::message_content::{Message, get_str_from_messages};
use betterlite_provider::studio_dispatch::MODEL_PREFIX;
use betterlite_provider::studio_dispatch::media;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use crate::auth::auth_identity::AuthContext;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallInput;

use super::success::{
    Answer, deployment_or_failure, execute, failure_response, now_seconds, optional_fields,
};
use super::{ImageCalls, ImageState, Incoming, error, provider_model, read};

pub(super) async fn handle(
    state: &ImageState,
    caller: Option<Extension<AuthContext>>,
    tasks: Extension<TaskTracker>,
    request: Request,
    path_model: Option<String>,
) -> Response {
    let incoming = match Box::pin(read(caller, tasks, request, state.limits.max_json_bytes)).await {
        Ok(incoming) => incoming,
        Err(response) => return *response,
    };
    let data = match payload(state, &incoming.bytes, path_model.as_deref(), &incoming).await {
        Ok(data) => data,
        Err(response) => return *response,
    };
    let mut resolved = match run_pre_call(state, data, &incoming).await {
        Ok(checked) => checked,
        Err(response) => return *response,
    };
    let prompt = match prompt_after_messages(&mut resolved) {
        Ok(prompt) => prompt,
        Err(failure) => {
            return failure_response(state, &resolved, &failure, &incoming.call_id).await;
        }
    };
    finish(state, resolved, prompt, incoming).await
}

async fn payload(
    state: &ImageState,
    bytes: &[u8],
    path_model: Option<&str>,
    incoming: &Incoming,
) -> Result<JsonMap, Box<Response>> {
    let mut payload = match decode_image_routes(bytes, &state.limits) {
        Ok(payload) => payload,
        Err(source) => {
            let failure = error::body_failure(&source);
            let empty = JsonMap::new();
            let response = failure_response(state, &empty, &failure, &incoming.call_id);
            return Err(Box::new(response.await));
        }
    };
    // the trusted header is merged over the body, so a client cannot forge the logging identifier
    payload.insert(
        String::from("litellm_call_id"),
        JsonValue::String(incoming.call_id.clone()),
    );
    if let Some(model) = path_model
        && let Err(source) = reject_url_valued_destination(DestinationField::Model, model, &[])
    {
        let failure = error::destination_failure(&source);
        let response = failure_response(state, &payload, &failure, &incoming.call_id);
        return Err(Box::new(response.await));
    }
    let resolved = resolve_inference_model(
        payload.get("model").and_then(JsonValue::as_str),
        &state.model_defaults,
        None,
        path_model,
        InferenceModelKind::ImageGeneration,
    );
    payload.insert(
        String::from("model"),
        resolved.map_or(JsonValue::Null, JsonValue::String),
    );
    Ok(with_prompt_message(payload))
}

// image_endpoints wraps a non-None prompt as one user message so the pre-call hook can inspect it
fn with_prompt_message(mut payload: JsonMap) -> JsonMap {
    if let Some(prompt) = payload
        .get("prompt")
        .filter(|value| !matches!(value, JsonValue::Null))
        .cloned()
    {
        let message = JsonMap::from_iter([
            (
                String::from("role"),
                JsonValue::String(String::from("user")),
            ),
            (String::from("content"), prompt),
        ]);
        payload.insert(
            String::from("messages"),
            JsonValue::Array(vec![JsonValue::Object(message)]),
        );
    }
    payload
}

async fn run_pre_call(
    state: &ImageState,
    payload: JsonMap,
    incoming: &Incoming,
) -> Result<JsonMap, Box<Response>> {
    let input = PreCallInput {
        data: payload,
        request: &incoming.parts,
        key: &incoming.auth,
        route_type: RouteType::ImageGeneration,
        version: Some(env!("CARGO_PKG_VERSION")),
        model: None,
        skip_guardrails: false,
    };
    match state.pre_call_generation.pre_call(input).await {
        Ok(output) => Ok(output.data),
        Err(source) => {
            let failure = error::pre_call_failure(&source);
            let response = failure_response(state, &source.data, &failure, &incoming.call_id);
            Err(Box::new(response.await))
        }
    }
}

async fn finish(state: &ImageState, data: JsonMap, prompt: Json, incoming: Incoming) -> Response {
    let deployment = match deployment_or_failure(state, &data, &incoming.call_id).await {
        Ok(deployment) => deployment,
        Err(response) => return *response,
    };
    let (prompt_text, optional_params) = prompt_parts(&data, prompt);
    let calls: Arc<dyn GenerationPort> = Arc::<ImageCalls>::clone(&state.calls);
    let operation = Operation::ImageGeneration(ImageGenerationRequest {
        call_id: incoming.call_id.clone(),
        model_id: deployment.model_id.clone(),
        prompt: prompt_text,
        optional_params,
        dispatch: Arc::clone(&state.dispatch),
        calls,
    });
    let answer = Answer {
        incoming: &incoming,
        deployment,
        data,
        call_id: incoming.call_id.as_str(),
        entry: "image_generation",
    };
    execute(state, operation, &answer).await
}

// a nonempty messages list becomes the prompt through get_str_from_messages; messages always leave the data
fn prompt_after_messages(data: &mut JsonMap) -> Result<Json, ImageRouteFailure> {
    if let Some(JsonValue::Array(items)) = data.get("messages").cloned()
        && !items.is_empty()
    {
        let messages: Vec<Message> = serde_json::from_value(JsonValue::Array(items))
            .map_err(|source| error::provider_failure(500, source.to_string()))?;
        data.insert(
            String::from("prompt"),
            JsonValue::String(get_str_from_messages(&messages)),
        );
    }
    data.remove("messages");
    let Some(value) = data.get("prompt") else {
        return Err(ImageRouteFailure::plain(
            500,
            Some("internal_server_error"),
            "Router.aimage_generation() missing 1 required positional argument: 'prompt'",
        ));
    };
    Ok(serde_json::from_value(value.clone()).unwrap_or(Json::Null))
}

// the prompt the SDK call forwards: text as its own field, anything else through optional_params
fn prompt_parts(data: &JsonMap, prompt: Json) -> (String, IndexMap<String, Json>) {
    let mut optional = optional_fields(data);
    match prompt {
        Json::Text(text) => (text, optional),
        // a null or non-string prompt travels through the SDK's optional params, which override its own field
        other
        @ (Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            optional.insert(String::from("prompt"), other);
            (String::new(), optional)
        }
    }
}

#[async_trait]
impl GenerationPort for ImageCalls {
    async fn generate(
        &self,
        deployment: ChatDeployment,
        prompt: &str,
        optional_params: &IndexMap<String, Json>,
    ) -> Result<ImageGenerationResult, ImageRouteFailure> {
        match deployment.litellm_model.strip_prefix(MODEL_PREFIX) {
            Some(model) => {
                let input = media::StudioImageInput {
                    model,
                    prompt,
                    optional_params,
                    api_key: deployment.api_key.as_ref(),
                    api_base: (!deployment.api_base.is_empty())
                        .then_some(deployment.api_base.as_str()),
                    created: now_seconds(),
                    timeout: deployment.timeout,
                };
                studio_image(self, &input).await
            }
            None => openai_image(self, &deployment, prompt, optional_params).await,
        }
    }
}

async fn studio_image(
    calls: &ImageCalls,
    input: &media::StudioImageInput<'_>,
) -> Result<ImageGenerationResult, ImageRouteFailure> {
    let (reply, body) = media::image_answer(
        &calls.executor.client,
        &calls.executor.vertex_dispatch_settings,
        input,
        input.timeout,
    )
    .await
    .map_err(|failure| error::provider_failure(failure.status, failure.message))?;
    Ok(ImageGenerationResult { reply, body })
}

async fn openai_image(
    calls: &ImageCalls,
    deployment: &ChatDeployment,
    prompt: &str,
    optional_params: &IndexMap<String, Json>,
) -> Result<ImageGenerationResult, ImageRouteFailure> {
    let call = SdkImageGenerationCall {
        model: provider_model(deployment),
        prompt: prompt.to_owned(),
        optional_params: optional_params.clone(),
        api_key: deployment.api_key.clone(),
        api_base: Some(deployment.api_base.clone()),
        organization: deployment.organization.clone(),
        headers: None,
        timeout: deployment.timeout,
        delegate_async: false,
        now_seconds: now_seconds(),
    };
    let prepared = match prepare_image_call(call) {
        Ok(prepared) => prepared,
        Err(failure) => {
            return Err(error::provider_failure(
                failure.source.status().code().unwrap_or(500),
                failure.source.to_string(),
            ));
        }
    };
    let outcome = match send_image_generation(&prepared, &calls.executor.client).await {
        Ok(outcome) => outcome,
        Err(source) => {
            return Err(error::provider_failure(
                source.status().code().unwrap_or(500),
                source.to_string(),
            ));
        }
    };
    Ok(ImageGenerationResult {
        reply: outcome.reply,
        body: outcome.original_response,
    })
}
