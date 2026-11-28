use betterlite_models::decisions::Json;
use betterlite_models::model_capability_predicates::CapabilityPredicates;
use betterlite_prompts::arguments::json::Json as PromptJson;
use betterlite_prompts::arguments::json::Object;
use indexmap::IndexMap;
use serde_json::Number;

use crate::api::messages_chat_call::ANTHROPIC_ONLY_REQUEST_KEYS;
use crate::api::messages_chat_call::records::{
    ANTHROPIC_MESSAGES_CALL_TYPE, ArgumentsInput, LOGGING_OBJECT, LoggingUpdate,
    MessagesChatPolicies, PreparedArguments,
};
use crate::api::messages_chat_call::seams::InputTranslation;
use crate::api::messages_chat_call::values::{decision, decision_object};
use crate::api::messages_compaction::convert::prompt_json;
use crate::api::messages_reasoning_route::{
    CompletionKwargs, normalize_effort, plain_effort, route_thinking,
};
use crate::meta_muse_realtime::events::text_field;

use super::error::ArgumentsError;

// _prepare_completion_kwargs: build the Anthropic request, translate it, then layer the litellm kwargs and reasoning policy on top
pub async fn prepare_completion_arguments<Translation, Predicates>(
    input: &ArgumentsInput<'_>,
    translation: &Translation,
    policies: &MessagesChatPolicies<'_>,
    predicates: &mut Predicates,
) -> Result<PreparedArguments, ArgumentsError>
where
    Translation: InputTranslation,
    Predicates: CapabilityPredicates + Send,
{
    let mut request = request_data(input)?;
    let mut settings = policies.settings;
    settings.custom_llm_provider = text_field(input.extras.get("custom_llm_provider"));
    let Some((translated, tool_name_mapping)) = translation
        .translate(&mut request, &settings, predicates)
        .await?
    else {
        return Err(ArgumentsError::RequestTranslation);
    };
    let (mut kwargs, logging) = translated_kwargs(translated, input);
    apply_reasoning_policy(&mut kwargs, input.arguments.thinking, policies)?;
    Ok(PreparedArguments {
        kwargs,
        tool_name_mapping,
        logging,
    })
}

// the request_data dict: model and messages first, then only the parameters Python's truthiness keeps
fn request_data(input: &ArgumentsInput<'_>) -> Result<Object, ArgumentsError> {
    let arguments = input.arguments;
    let mut request = Object::new();
    request.insert(
        "model".to_owned(),
        PromptJson::Text(arguments.model.to_owned()),
    );
    request.insert(
        "messages".to_owned(),
        PromptJson::List(arguments.messages.iter().map(prompt_json).collect()),
    );
    request.insert(
        "max_tokens".to_owned(),
        PromptJson::Number(Number::from(arguments.max_tokens)),
    );
    insert_if_truthy(&mut request, "metadata", arguments.metadata);
    insert_sequences(&mut request, arguments.stop_sequences);
    insert_if_truthy(&mut request, "system", arguments.system);
    insert_number(&mut request, "temperature", arguments.temperature)?;
    insert_if_truthy(&mut request, "thinking", arguments.thinking);
    insert_if_truthy(&mut request, "tool_choice", arguments.tool_choice);
    insert_tools(&mut request, arguments.tools);
    if let Some(top_k) = arguments.top_k {
        request.insert("top_k".to_owned(), PromptJson::Number(Number::from(top_k)));
    }
    insert_number(&mut request, "top_p", arguments.top_p)?;
    insert_if_truthy(&mut request, "output_format", arguments.output_format);
    insert_output_config(&mut request, input.extras);
    Ok(request)
}

// The translator answered; now the stream switch, the raw extras re-merge and the explicit cache key.
fn translated_kwargs(
    mut kwargs: Object,
    input: &ArgumentsInput<'_>,
) -> (Object, Option<LoggingUpdate>) {
    if input.arguments.stream == Some(true) {
        kwargs.insert("stream".to_owned(), PromptJson::Bool(true));
        let mut options = Object::new();
        options.insert("include_usage".to_owned(), PromptJson::Bool(true));
        kwargs.insert("stream_options".to_owned(), PromptJson::Object(options));
    }
    let mut logging = None;
    for (key, value) in input.extras {
        // the real logging object is the caller's state: it is updated where it appears and never becomes a JSON field
        let real_logging =
            input.logging_object && key == LOGGING_OBJECT && !matches!(value, Json::Null);
        if real_logging {
            logging = Some(LoggingUpdate {
                call_type: ANTHROPIC_MESSAGES_CALL_TYPE,
                stream_options: kwargs.get("stream_options").map(decision),
            });
            continue;
        }
        if excluded(key) || kwargs.contains_key(key) || matches!(value, Json::Null) {
            continue;
        }
        kwargs.insert(key.clone(), prompt_json(value));
    }
    if let Some(value) = input
        .extras
        .get("prompt_cache_key")
        .filter(|value| !matches!(value, Json::Null))
    {
        kwargs.insert("prompt_cache_key".to_owned(), prompt_json(value));
    }
    (kwargs, logging)
}

// normalize_effort, then _route_openai_thinking_to_responses_api_if_needed, then _plain_effort_for_chat_target
fn apply_reasoning_policy(
    kwargs: &mut Object,
    thinking: Option<&Json>,
    policies: &MessagesChatPolicies<'_>,
) -> Result<(), ArgumentsError> {
    let mut reasoning = CompletionKwargs {
        fields: reasoning_fields(kwargs),
    };
    normalize_effort(&mut reasoning, policies.reasoning.metadata);
    route_thinking(
        &mut reasoning,
        thinking,
        policies.summary,
        &policies.reasoning,
    );
    let effort = plain_effort(&reasoning, thinking, &policies.reasoning)?;
    for key in ["model", "reasoning_effort"] {
        if let Some(value) = reasoning.fields.get(key) {
            kwargs.insert(key.to_owned(), prompt_json(value));
        }
    }
    if let Some(effort) = effort {
        kwargs.insert("reasoning_effort".to_owned(), PromptJson::Text(effort));
    }
    Ok(())
}

// messages never reaches the reasoning policy, and copying it would double the largest list in the request
fn reasoning_fields(kwargs: &Object) -> IndexMap<String, Json> {
    let mut fields = IndexMap::with_capacity(kwargs.len());
    for (key, value) in kwargs {
        if key != "messages" {
            fields.insert(key.clone(), decision(value));
        }
    }
    fields
}

fn excluded(key: &str) -> bool {
    ANTHROPIC_ONLY_REQUEST_KEYS.contains(&key) || key == "anthropic_messages"
}

fn insert_if_truthy(request: &mut Object, key: &str, value: Option<&Json>) {
    let Some(value) = value else {
        return;
    };
    let converted = prompt_json(value);
    if converted.is_truthy() {
        request.insert(key.to_owned(), converted);
    }
}

// the list arguments Python keeps only when they are not empty
fn insert_sequences(request: &mut Object, sequences: Option<&[String]>) {
    let Some(sequences) = sequences.filter(|sequences| !sequences.is_empty()) else {
        return;
    };
    request.insert(
        "stop_sequences".to_owned(),
        PromptJson::List(
            sequences
                .iter()
                .map(|sequence| PromptJson::Text(sequence.clone()))
                .collect(),
        ),
    );
}

fn insert_tools(request: &mut Object, tools: Option<&[Json]>) {
    let Some(tools) = tools.filter(|tools| !tools.is_empty()) else {
        return;
    };
    request.insert(
        "tools".to_owned(),
        PromptJson::List(tools.iter().map(prompt_json).collect()),
    );
}

// the key's presence alone forwards it, null and empty object included
fn insert_output_config(request: &mut Object, extras: &IndexMap<String, Json>) {
    if let Some(output_config) = extras.get("output_config") {
        request.insert("output_config".to_owned(), prompt_json(output_config));
    }
}

fn insert_number(
    request: &mut Object,
    key: &'static str,
    value: Option<f64>,
) -> Result<(), ArgumentsError> {
    let Some(value) = value else {
        return Ok(());
    };
    let number = Number::from_f64(value).ok_or(ArgumentsError::Unrepresentable { field: key })?;
    request.insert(key.to_owned(), PromptJson::Number(number));
    Ok(())
}
