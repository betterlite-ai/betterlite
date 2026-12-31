use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::messages_call::batch::{BatchAnswer, BatchAnswers};
use crate::messages_call::outcome::MessagesOutcome;

// jsonable_encoder's model_dump(mode="json") keeps these nulls, which the single answer's exclude_none drops
const RESPONSE_NULLS: [&str; 3] = ["system_fingerprint", "moderation", "service_tier"];
const MESSAGE_NULLS: [&str; 2] = ["tool_calls", "function_call"];
const USAGE_NULLS: [&str; 2] = ["completion_tokens_details", "prompt_tokens_details"];

// abatch_completion's list as FastAPI encodes it: one item per model, or one list per message list; None once an item is a stream
pub(super) fn listed(answers: BatchAnswers) -> Option<JsonValue> {
    match answers {
        BatchAnswers::Single(items) => items_value(items),
        BatchAnswers::Grouped(lists) => lists
            .into_iter()
            .map(items_value)
            .collect::<Option<Vec<_>>>()
            .map(JsonValue::Array),
    }
}

fn items_value(items: Vec<BatchAnswer>) -> Option<JsonValue> {
    items
        .into_iter()
        .map(|item| match item {
            BatchAnswer::Answer(MessagesOutcome::Message { body, .. }) => {
                Some(JsonValue::Object(dumped(body)))
            }
            BatchAnswer::Failed(fields) => Some(JsonValue::Object(fields)),
            BatchAnswer::Answer(MessagesOutcome::Stream { .. }) => None,
        })
        .collect::<Option<Vec<_>>>()
        .map(JsonValue::Array)
}

// An item is the whole ModelResponse with its unset fields as null, and never its _hidden_params
fn dumped(mut body: JsonMap) -> JsonMap {
    fill(&mut body, &RESPONSE_NULLS);
    if let Some(JsonValue::Object(usage)) = body.get_mut("usage") {
        fill(usage, &USAGE_NULLS);
    }
    if let Some(JsonValue::Array(choices)) = body.get_mut("choices") {
        for choice in choices {
            if let Some(JsonValue::Object(message)) = choice.get_mut("message") {
                fill(message, &MESSAGE_NULLS);
            }
        }
    }
    body
}

fn fill(fields: &mut JsonMap, names: &[&str]) {
    for name in names {
        fields.entry(*name).or_insert(JsonValue::Null);
    }
}
