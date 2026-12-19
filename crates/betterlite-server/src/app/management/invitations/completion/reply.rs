mod tests;

use betterlite_context::non_default_params::names::is_openai_compatible_provider;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::MockSettings;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::completion_chat_bridge::{ChatEndpoint, chat_endpoint};
use betterlite_provider::provider::Provider;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Shape {
    OpenAiSdk,
    Provider,
    Generated,
    Text,
}

pub(super) fn shape(
    deployment: &ChatDeployment,
    mocks: &MockSettings,
    registry: &JSONProviderRegistry,
    experimental_handler: bool,
) -> Shape {
    match chat_endpoint(deployment) {
        ChatEndpoint::Text { convert: false } => return Shape::Text,
        ChatEndpoint::Text { convert: true } => return Shape::Generated,
        ChatEndpoint::Chat => {}
    }
    // The gateway strips client mocks, so only a deployment can supply a generated reply.
    if mocks.responses.contains_key(&deployment.model_id) {
        return Shape::Generated;
    }
    provider_shape(
        Provider::slug(deployment),
        &deployment.litellm_model,
        registry,
        experimental_handler,
    )
}

// LiteLLM dispatches these handlers before consulting the OpenAI-compatible provider list.
const DEDICATED: &[&str] = &[
    "azure",
    "azure_text",
    "deepseek",
    "azure_ai",
    "fireworks_ai",
    "together_ai",
    "heroku",
    "ragflow",
    "xai",
    "groq",
    "bedrock_mantle",
    "a2a",
    "gigachat",
    "sap",
    "aiohttp_openai",
    "cometapi",
    "minimax",
    "hosted_vllm",
    "edenai",
    "fal_ai",
];

fn provider_shape(
    slug: &str,
    model: &str,
    registry: &JSONProviderRegistry,
    experimental_handler: bool,
) -> Shape {
    if experimental_handler || DEDICATED.contains(&slug) {
        return Shape::Provider;
    }
    if matches!(slug, "openai" | "custom_openai")
        || is_openai_compatible_provider(slug)
        || registry.exists(slug)
        || model.contains("ft:gpt-3.5-turbo")
    {
        Shape::OpenAiSdk
    } else {
        Shape::Provider
    }
}

// The queue returns ModelResponse directly, while the ordinary chat serializer omits nulls.
pub(super) fn restore_fields(body: &mut JsonObject, shape: Shape) {
    body.entry("system_fingerprint".to_owned())
        .or_insert(Json::Null);
    if shape == Shape::OpenAiSdk {
        body.entry("moderation".to_owned()).or_insert(Json::Null);
        body.entry("service_tier".to_owned()).or_insert(Json::Null);
    }
    if let Some(Json::Object(usage)) = body.get_mut("usage") {
        for field in ["prompt_tokens_details", "completion_tokens_details"] {
            usage.entry(field.to_owned()).or_insert(Json::Null);
        }
    }
    if let Some(Json::List(choices)) = body.get_mut("choices") {
        for choice in choices {
            if let Json::Object(fields) = choice {
                restore_choice(fields, shape);
            }
        }
    }
}

const PROVIDER_FIELDS: &str = "provider_specific_fields";

fn restore_choice(choice: &mut JsonObject, shape: Shape) {
    if shape == Shape::Text {
        choice.entry("logprobs".to_owned()).or_insert(Json::Null);
        return;
    }
    if shape == Shape::Generated
        && matches!(choice.get(PROVIDER_FIELDS), Some(Json::Object(fields)) if fields.is_empty())
    {
        choice.shift_remove(PROVIDER_FIELDS);
    }
    let Some(Json::Object(message)) = choice.get_mut("message") else {
        return;
    };
    for field in ["content", "function_call", "tool_calls"] {
        message.entry(field.to_owned()).or_insert(Json::Null);
    }
    match shape {
        Shape::OpenAiSdk => {
            message
                .entry(PROVIDER_FIELDS.to_owned())
                .or_insert_with(|| {
                    Json::Object(JsonObject::from([("refusal".to_owned(), Json::Null)]))
                });
        }
        Shape::Generated => {
            // Mocks and text conversions construct Message directly, without OpenAI's refusal field.
            message.insert(PROVIDER_FIELDS.to_owned(), Json::Null);
        }
        Shape::Provider => restore_provider_fields(message),
        Shape::Text => {}
    }
}

fn restore_provider_fields(message: &mut JsonObject) {
    // ChatResponse adds an empty refusal holder even when the raw HTTP provider sent no fields.
    let value = message
        .entry(PROVIDER_FIELDS.to_owned())
        .or_insert(Json::Null);
    let Json::Object(fields) = value else {
        return;
    };
    if fields.len() == 1 && fields.get("refusal") == Some(&Json::Null) {
        *value = Json::Null;
    }
}
