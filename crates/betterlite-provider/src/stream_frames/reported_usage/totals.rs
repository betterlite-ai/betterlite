use betterlite_models::decisions::Json;

// LiteLLM counts a non-null annotations or reasoning_items list as output even when it is empty.
const LISTED_OUTPUT: [&str; 2] = ["annotations", "reasoning_items"];

// A delta that also reports usage keeps the rule that an empty list shows nothing.
pub(super) fn nonempty(key: &str, value: &Json, reported: bool) -> bool {
    match value {
        Json::Object(fields) => !fields.is_empty(),
        Json::List(items) => !items.is_empty() || (!reported && LISTED_OUTPUT.contains(&key)),
        Json::Text(text) => !text.is_empty(),
        Json::Null | Json::Number(_) | Json::Bool(_) => false,
    }
}
