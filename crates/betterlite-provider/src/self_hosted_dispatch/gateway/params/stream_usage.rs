use betterlite_models::controls::json_value::JsonValue;
use indexmap::IndexMap;

// _stream_usage_tracking_updates: the proxy's policy over the request's own options, before get_optional_params drops or checks them; only the text route stays outside acompletion.
pub(super) fn apply_stream_usage(
    params: &mut IndexMap<String, JsonValue>,
    stream: bool,
    text_route: bool,
    always_include: Option<bool>,
    supports_stream_options: bool,
) {
    if !stream {
        return;
    }
    if always_include == Some(true) {
        if missing_include_usage(params) {
            merge_include_usage(params);
        }
        return;
    }
    if always_include == Some(false) || text_route || !supports_stream_options {
        return;
    }
    // a caller's include_usage true asks for the usage chunk itself, so the merge would only rewrite its own value
    if matches!(
        params.get("stream_options"),
        Some(JsonValue::Object(options)) if matches!(options.get("include_usage"), Some(JsonValue::Bool(true)))
    ) {
        return;
    }
    merge_include_usage(params);
}

// with always_include_stream_usage on, the proxy only completes options that carry no include_usage, and leaves any other value alone
fn missing_include_usage(params: &IndexMap<String, JsonValue>) -> bool {
    match params.get("stream_options") {
        None => true,
        Some(JsonValue::Object(options)) => !options.contains_key("include_usage"),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Text(_)
            | JsonValue::Array(_),
        ) => false,
    }
}

// the caller's own options stay, and a value that is not an object is replaced, as the proxy's merge does
fn merge_include_usage(params: &mut IndexMap<String, JsonValue>) {
    if let Some(JsonValue::Object(options)) = params.get_mut("stream_options") {
        options.insert(String::from("include_usage"), JsonValue::Bool(true));
        return;
    }
    params.insert(
        String::from("stream_options"),
        JsonValue::Object(IndexMap::from([(
            String::from("include_usage"),
            JsonValue::Bool(true),
        )])),
    );
}
