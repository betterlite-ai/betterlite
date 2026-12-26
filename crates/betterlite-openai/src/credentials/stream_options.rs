use betterlite_models::controls::json_value::JsonValue;
use indexmap::IndexMap;

use super::is_openai_backed_api_base;

// get_stream_options asks for usage only from an OpenAI-backed base, and the caller's own map wins
pub fn apply_stream_options(optional: &mut IndexMap<String, JsonValue>, api_base: &str) {
    if optional.contains_key("stream_options")
        || !is_openai_backed_api_base(api_base).unwrap_or(false)
    {
        return;
    }
    let mut usage = IndexMap::new();
    usage.insert(String::from("include_usage"), JsonValue::Bool(true));
    optional.insert(String::from("stream_options"), JsonValue::Object(usage));
}

mod tests;
