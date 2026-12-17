use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_core::vertex_embedding_dispatch::Pinned;
use betterlite_models::decisions::{Extra, Json};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::vertex::VertexChatRequest;
use secrecy::ExposeSecret as _;

// LiteLLM reads these kwargs itself, so they never reach the provider's optional params
const REMOVED_KEYS: [&str; 8] = [
    "extra_headers",
    "headers",
    "messages",
    "model",
    "mock_response",
    "mock_tool_calls",
    "stream",
    "stream_chunk_size",
];

// The caller's kwargs as the handler receives them: the request minus what the entry consumed, and stream only when true
pub(crate) fn options(request: &ChatRequest) -> Result<Extra, serde_json::Error> {
    let text = serde_json::to_string(request)?;
    let mut options: Extra = serde_json::from_str(&text)?;
    options.retain(|name, _value| !REMOVED_KEYS.contains(&name.as_str()));
    if request.stream {
        options.insert(String::from("stream"), Json::Bool(true));
        ask_for_usage(&mut options);
    }
    Ok(options)
}

// the proxy's _stream_usage_tracking_updates: a chat stream asks the provider for usage, keeping the caller's other options
fn ask_for_usage(options: &mut Extra) {
    let mut usage = Extra::new();
    if let Some(Json::Object(given)) = options.get("stream_options") {
        usage.clone_from(given);
    }
    if matches!(usage.get("include_usage"), Some(Json::Bool(true))) {
        return;
    }
    usage.insert(String::from("include_usage"), Json::Bool(true));
    options.insert(String::from("stream_options"), Json::Object(usage));
}

// the deployment litellm_params the handler reads, copied from the ChatDeployment under its own model_list names
pub(crate) fn litellm_params(call: &VertexChatRequest) -> Result<Extra, serde_json::Error> {
    let mut params = Extra::new();
    params.insert(String::from("model"), Json::Text(call.model.clone()));
    if let Some(base) = call.api_base.as_deref().filter(|base| !base.is_empty()) {
        params.insert(String::from("api_base"), Json::Text(base.to_owned()));
    }
    insert_aliases(&mut params, call);
    // the router merges the request over the deployment, and the Gemini route reads base_model before the model name
    let given = call
        .request
        .passthrough
        .get("base_model")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?;
    if let Some(base_model) = given.or_else(|| call.base_model.clone()) {
        params.insert(String::from("base_model"), base_model);
    }
    Ok(params)
}

// The values the deployment pins, which the dispatch falls back to after the caller's own options
pub(crate) fn pinned(call: &VertexChatRequest) -> Pinned {
    let mut options = Extra::new();
    insert_aliases(&mut options, call);
    Pinned {
        options,
        credentials: Vec::new(),
        api_base: call
            .api_base
            .as_deref()
            .filter(|base| !base.is_empty())
            .map(str::to_owned),
    }
}

// the credential as the document text the partner operations decode again at their boundary
pub(crate) fn credential_json(credentials: &ConfiguredCredentials) -> Json {
    match credentials {
        ConfiguredCredentials::Text(text) => Json::Text(text.expose_secret().to_owned()),
        ConfiguredCredentials::Source(source) => Json::Text(source.document()),
    }
}

// every pinned alias under its own model_list name, so the short-circuited pop leaves the second in the handler's options
fn insert_aliases(params: &mut Extra, call: &VertexChatRequest) {
    let project_name = call.project_alias.unwrap_or("vertex_project");
    let location_name = call.location_alias.unwrap_or("vertex_location");
    let credentials_name = call.credentials_alias.unwrap_or("vertex_credentials");
    insert_text(params, project_name, call.project.as_deref());
    insert_text(params, location_name, call.location.as_deref());
    if let Some(credentials) = &call.credentials {
        params.insert(
            credentials_name.to_owned(),
            Json::Text(credentials.expose_secret().to_owned()),
        );
    }
    if let Some((name, text)) = &call.project_secondary {
        insert_text(params, name, Some(text.as_str()));
    }
    if let Some((name, text)) = &call.location_secondary {
        insert_text(params, name, Some(text.as_str()));
    }
    if let Some((name, credentials)) = &call.credentials_secondary {
        params.insert(
            (*name).to_owned(),
            Json::Text(credentials.expose_secret().to_owned()),
        );
    }
}

fn insert_text(params: &mut Extra, name: &str, value: Option<&str>) {
    if let Some(text) = value {
        params.insert(name.to_owned(), Json::Text(text.to_owned()));
    }
}
