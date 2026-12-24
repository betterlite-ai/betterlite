use betterlite_auth::rejection_provider::DeploymentSnapshot;
use betterlite_core::api::batch_output_usage::tokens::BatchTokenCounter;
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_rate_limit::token_estimation::services::{InputTokenCounter, TokenCounterRequest};
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::{
    Message, MessageContent, Part, TextInput, TokenRequest, ToolCall, ToolChoice,
};
use std::{convert::Infallible, sync::Arc};
pub struct InputTokenCounterPort {
    pub counter: Arc<dyn InputTokenCounter>,
}
#[async_trait::async_trait]
impl BatchTokenCounter for InputTokenCounterPort {
    async fn count_tokens(&self, request: &TokenRequest<'_>) -> Result<usize, CountError> {
        let messages: Option<Vec<Json>> = request
            .messages
            .map(|items| items.iter().map(message_to_json).collect());
        let text = request.text.map(text_input_to_json);
        let tool_choice = request.tool_choice.map(tool_choice_to_json);
        let query = TokenCounterRequest {
            model: request.model,
            messages: messages.as_deref(),
            text: text.as_ref(),
            tools: request.tools,
            tool_choice: tool_choice.as_ref(),
        };
        let counted = self.counter.count_tokens(&query).await;
        counted.map_or_else(
            || Err(CountError::MissingInput),
            |count| usize::try_from(count).map_err(|_overflow| CountError::Overflow),
        )
    }
}
fn message_to_json(message: &Message) -> Json {
    let mut fields = message.passthrough.clone();
    for (key, value) in [
        ("role", Some(message.role.as_str())),
        ("name", message.name.as_deref()),
        ("tool_call_id", message.tool_call_id.as_deref()),
        ("reasoning_content", message.reasoning_content.as_deref()),
    ] {
        if let Some(text) = value {
            fields.insert(key.to_owned(), Json::Text(text.to_owned()));
        }
    }
    if let Some(content) = &message.content {
        fields.insert("content".to_owned(), content_to_json(content));
    }
    if let Some(calls) = &message.tool_calls {
        let json_calls = calls.iter().map(tool_call_to_json).collect();
        fields.insert("tool_calls".to_owned(), Json::List(json_calls));
    }
    if let Some(call) = &message.function_call {
        let arguments = Json::Text(call.arguments.clone());
        let wrapped = JsonObject::from([("arguments".to_owned(), arguments)]);
        fields.insert("function_call".to_owned(), Json::Object(wrapped));
    }
    if let Some(results) = &message.search_results {
        fields.insert("search_results".to_owned(), results.clone());
    }
    Json::Object(fields)
}
fn content_to_json(content: &MessageContent) -> Json {
    match content {
        MessageContent::Text(text) => Json::Text(text.clone()),
        MessageContent::Parts(parts) => Json::List(parts.iter().map(part_to_json).collect()),
    }
}
fn part_to_json(part: &Part) -> Json {
    match part {
        Part::Text(text) => Json::Text(text.clone()),
        Part::Block(block) => {
            let mut fields = block.fields.clone();
            fields.insert("type".to_owned(), Json::Text(block.kind.clone()));
            Json::Object(fields)
        }
    }
}
fn tool_call_to_json(call: &ToolCall) -> Json {
    let arguments = Json::Text(call.function.arguments.clone());
    let function = JsonObject::from([("arguments".to_owned(), arguments)]);
    let wrapped = JsonObject::from([("function".to_owned(), Json::Object(function))]);
    Json::Object(wrapped)
}
fn text_input_to_json(text: &TextInput) -> Json {
    match text {
        TextInput::One(single) => Json::Text(single.clone()),
        TextInput::Many(parts) => Json::List(parts.iter().cloned().map(Json::Text).collect()),
    }
}
fn tool_choice_to_json(choice: &ToolChoice) -> Json {
    let named = match choice {
        ToolChoice::Mode(mode) => return Json::Text(mode.clone()),
        ToolChoice::Named(named) => named,
    };
    let name = Json::Text(named.function.name.clone());
    let function = JsonObject::from([("name".to_owned(), name)]);
    let mut fields = JsonObject::new();
    fields.insert("type".to_owned(), Json::Text(String::from("function")));
    fields.insert("function".to_owned(), Json::Object(function));
    Json::Object(fields)
}
#[derive(Clone)]
pub struct RouterCredentials(pub Option<Arc<dyn DeploymentSnapshot>>);
impl CredentialSource for RouterCredentials {
    type Error = Infallible;
    fn credentials_with_provider(
        &self,
        model_id: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, Infallible> {
        let snapshot = self.0.as_ref();
        let rows = snapshot.and_then(|source| source.model_list().ok().flatten());
        Ok(rows.and_then(|entries| credentials_for(&entries, model_id)))
    }
}
fn text_of(object: Option<&JsonObject>, name: &str) -> Option<String> {
    match object?.get(name)? {
        Json::Text(text) => Some(text.clone()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}
fn credentials_for(rows: &[Json], model_id: &str) -> Option<JsonObject> {
    let row = rows
        .iter()
        .find(|row| deployment_matches(row, model_id, true))
        .or_else(|| {
            rows.iter()
                .find(|row| deployment_matches(row, model_id, false))
        })?;
    let fields = json_object(row)?;
    let params = fields.get("litellm_params").and_then(json_object);
    let model = text_of(params, "model").or_else(|| text_of(Some(fields), "model_name"))?;
    let provider =
        text_of(params, "custom_llm_provider").unwrap_or_else(|| provider_from_model(&model));
    let api_base = text_of(params, "api_base").unwrap_or_default();
    let api_key = text_of(params, "api_key").map_or(Json::Null, Json::Text);
    let mut credentials = JsonObject::new();
    credentials.insert("model".to_owned(), Json::Text(model));
    credentials.insert("custom_llm_provider".to_owned(), Json::Text(provider));
    credentials.insert("api_base".to_owned(), Json::Text(api_base));
    credentials.insert("api_key".to_owned(), api_key);
    if let Some(organization) = text_of(params, "organization") {
        credentials.insert("organization".to_owned(), Json::Text(organization));
    }
    Some(credentials)
}
fn deployment_matches(row: &Json, model_id: &str, by_id: bool) -> bool {
    let Some(fields) = json_object(row) else {
        return false;
    };
    let (container, key) = if by_id {
        (fields.get("model_info").and_then(json_object), "id")
    } else {
        (Some(fields), "model_name")
    };
    text_of(container, key).as_deref() == Some(model_id)
}
fn provider_from_model(model: &str) -> String {
    match model.split_once('/') {
        Some((prefix, _)) if !prefix.is_empty() => prefix.to_owned(),
        Some(_) | None => "openai".to_owned(),
    }
}
const fn json_object(value: &Json) -> Option<&JsonObject> {
    match value {
        Json::Object(fields) => Some(fields),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    }
}
