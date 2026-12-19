use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::MockSettings;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::completion_chat_bridge::{ChatEndpoint, chat_endpoint};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Shape {
    OpenAiSdk,
    Provider,
    Generated,
    Text,
}

pub(super) fn shape(deployment: &ChatDeployment, mocks: &MockSettings) -> Shape {
    match chat_endpoint(deployment) {
        ChatEndpoint::Text { convert: false } => return Shape::Text,
        ChatEndpoint::Text { convert: true } => return Shape::Generated,
        ChatEndpoint::Chat => {}
    }
    // The gateway strips client mocks, so only a deployment can supply a generated reply.
    if mocks.responses.contains_key(&deployment.model_id) {
        return Shape::Generated;
    }
    match &deployment.provider {
        Provider::OpenAi { .. } => Shape::OpenAiSdk,
        Provider::Unsupported { model } if model.starts_with("codestral/") => Shape::OpenAiSdk,
        Provider::Unsupported { .. } => Shape::Provider,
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
        Shape::Provider => {
            message
                .entry(PROVIDER_FIELDS.to_owned())
                .or_insert(Json::Null);
        }
        Shape::Text => {}
    }
}
