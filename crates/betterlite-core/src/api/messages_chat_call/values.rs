use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Json as PromptJson;
use indexmap::IndexMap;

// the prompts crate exposes only its own direction, so the walk back to the models Json lives here
pub(crate) fn decision(value: &PromptJson) -> Json {
    match value {
        PromptJson::Null => Json::Null,
        PromptJson::Bool(flag) => Json::Bool(*flag),
        PromptJson::Number(number) => Json::Number(number.clone()),
        PromptJson::Text(text) => Json::Text(text.clone()),
        PromptJson::List(items) => Json::List(items.iter().map(decision).collect()),
        PromptJson::Object(fields) => Json::Object(decision_object(fields)),
    }
}

pub(crate) fn decision_object(fields: &IndexMap<String, PromptJson>) -> IndexMap<String, Json> {
    let mut object = IndexMap::with_capacity(fields.len());
    for (key, value) in fields {
        object.insert(key.clone(), decision(value));
    }
    object
}
