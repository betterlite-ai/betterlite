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
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use crate::auth::auth_identity::AuthContext;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::PreCallInput;
use crate::routing::simple_shuffle::pick_deployment;

use super::incoming::{self, Incoming};
use super::success::{
    Answer, execute, failure_response, now_seconds, optional_fields, to_decision,
};
use super::{ImageCalls, ImageState, error};

pub(super) async fn handle(
    state: &ImageState,
    caller: Option<Extension<AuthContext>>,
    tasks: Extension<TaskTracker>,
    request: Request,
    path_model: Option<String>,
) -> Response {
    let incoming = match incoming::read(caller, tasks, request, state.limits.max_json_bytes).await {
        Ok(incoming) => incoming,
        Err(response) => return response,
    };
    let Incoming {
        parts,
        bytes,
        call_id,
        auth,
        tasks,
    } = incoming;
    let mut data = match decode_image_routes(&bytes, &state.limits) {
        Ok(data) => data,
        Err(source) => {
            let failure = error::body_failure(&source);
            return failure_response(state, JsonMap::new(), &failure, &call_id).await;
        }
    };
    // the trusted header is merged over the body, so a client cannot forge the logging identifier
    let trusted_call_id = JsonValue::String(call_id.clone());
    data.insert(String::from("litellm_call_id"), trusted_call_id);
    if let Some(model) = &path_model
        && let Err(source) = reject_url_valued_destination(DestinationField::Model, model, &[])
    {
        let failure = error::destination_failure(&source);
        return failure_response(state, data, &failure, &call_id).await;
    }
    let resolved = resolve_inference_model(
        data.get("model").and_then(JsonValue::as_str),
        &state.model_defaults,
        None,
        path_model.as_deref(),
        InferenceModelKind::ImageGeneration,
    );
    let resolved_model = resolved.map_or(JsonValue::Null, JsonValue::String);
    data.insert(String::from("model"), resolved_model);
    // image_endpoints wraps a non-None prompt as one user message so the pre-call hook can inspect it
    if let Some(prompt) = data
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
        let messages = JsonValue::Array(vec![JsonValue::Object(message)]);
        data.insert(String::from("messages"), messages);
    }
    let input = PreCallInput {
        data,
        request: &parts,
        key: &auth,
        route_type: RouteType::ImageGeneration,
        version: Some(env!("CARGO_PKG_VERSION")),
        model: None,
        skip_guardrails: false,
    };
    let output = match state.pre_call_generation.pre_call(input).await {
        Ok(output) => output,
        Err(source) => {
            let failure = error::pre_call_failure(&source);
            return failure_response(state, source.data, &failure, &call_id).await;
        }
    };
    let mut data = output.data;
    let prompt = match prompt_after_messages(&mut data) {
        Ok(prompt) => prompt,
        Err(failure) => return failure_response(state, data, &failure, &call_id).await,
    };
    let Some(model) = data
        .get("model")
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
    else {
        let failure = error::missing_model();
        return failure_response(state, data, &failure, &call_id).await;
    };
    let Ok(deployment) = pick_deployment(&state.calls.executor, &model) else {
        let failure = error::unknown_model(&model);
        return failure_response(state, data, &failure, &call_id).await;
    };
    let (prompt_text, optional_params) = prompt_parts(&data, prompt);
    let calls: Arc<dyn GenerationPort> = Arc::clone(&state.calls);
    let operation = Operation::ImageGeneration(ImageGenerationRequest {
        call_id: call_id.clone(),
        model_id: deployment.model_id.clone(),
        prompt: prompt_text,
        optional_params,
        dispatch: Arc::clone(&state.dispatch),
        calls,
    });
    execute(
        state,
        operation,
        Answer {
            auth: &auth,
            deployment,
            data,
            call_id: &call_id,
            tasks: &tasks,
            entry: "image_generation",
        },
    )
    .await
}

// a nonempty messages list becomes the prompt through get_str_from_messages; messages always leave the data
fn prompt_after_messages(data: &mut JsonMap) -> Result<GenerationPrompt, ImageRouteFailure> {
    let messages = data.get("messages").cloned();
    if let Some(JsonValue::Array(items)) = messages
        && !items.is_empty()
    {
        let text = messages_text(&JsonValue::Array(items))?;
        data.insert(String::from("prompt"), JsonValue::String(text));
    }
    data.remove("messages");
    match data.get("prompt") {
        None => Err(ImageRouteFailure {
            status: 500,
            error_type: Some(String::from("internal_server_error")),
            param: None,
            code: None,
            message: String::from(
                "Router.aimage_generation() missing 1 required positional argument: 'prompt'",
            ),
        }),
        Some(JsonValue::Null) => Ok(GenerationPrompt::Value(Json::Null)),
        Some(JsonValue::String(text)) => Ok(GenerationPrompt::Text(text.clone())),
        Some(other) => Ok(GenerationPrompt::Value(to_decision(other))),
    }
}

fn messages_text(value: &JsonValue) -> Result<String, ImageRouteFailure> {
    let encoded = serde_json::to_string(value)
        .map_err(|source| error::provider_failure(500, source.to_string()))?;
    let messages: Vec<Message> = serde_json::from_str(&encoded)
        .map_err(|source| error::provider_failure(500, source.to_string()))?;
    Ok(get_str_from_messages(&messages))
}

enum GenerationPrompt {
    Text(String),
    Value(Json),
}

// the prompt the SDK call forwards: text as its own field, anything else through optional_params
fn prompt_parts(data: &JsonMap, prompt: GenerationPrompt) -> (String, IndexMap<String, Json>) {
    let mut optional = optional_fields(data);
    match prompt {
        GenerationPrompt::Text(text) => (text, optional),
        // a null or non-string prompt travels through the SDK's optional params, which override its own field
        GenerationPrompt::Value(value) => {
            optional.insert(String::from("prompt"), value);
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
        let prepared = prepare_image_call(SdkImageGenerationCall {
            // the router answers a model group by calling the provider with its deployment's model
            model: deployment.litellm_model.clone(),
            prompt: prompt.to_owned(),
            optional_params: optional_params.clone(),
            api_key: deployment.api_key.clone(),
            api_base: Some(deployment.api_base.clone()),
            organization: deployment.organization.clone(),
            headers: None,
            timeout: deployment.timeout,
            delegate_async: false,
            now_seconds: now_seconds(),
        })
        .map_err(|failure| error::generation_failure(&failure.source))?;
        let outcome = send_image_generation(&prepared, &self.executor.client)
            .await
            .map_err(|source| error::generation_failure(&source))?;
        Ok(ImageGenerationResult {
            reply: outcome.reply,
            body: outcome.original_response,
        })
    }
}
