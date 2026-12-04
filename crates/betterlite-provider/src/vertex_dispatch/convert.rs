use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_core::vertex_embedding_dispatch::Pinned;
use betterlite_models::decisions::{Extra, Json};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::vertex::VertexChatRequest;
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::message_content::Message;
use secrecy::ExposeSecret as _;

// LiteLLM reads these kwargs itself, so they never reach the provider's optional params
const REMOVED_KEYS: [&str; 6] = [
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
    }
    Ok(options)
}

// the deployment litellm_params the handler reads, copied from the ChatDeployment
pub(crate) fn litellm_params(call: &VertexChatRequest) -> Extra {
    let mut params = Extra::new();
    params.insert(String::from("model"), Json::Text(call.model.clone()));
    if let Some(base) = call.api_base.as_deref().filter(|base| !base.is_empty()) {
        params.insert(String::from("api_base"), Json::Text(base.to_owned()));
    }
    insert_text(&mut params, "vertex_project", call.project.as_deref());
    insert_text(&mut params, "vertex_location", call.location.as_deref());
    if let Some(credentials) = &call.credentials {
        params.insert(
            String::from("vertex_credentials"),
            Json::Text(credentials.expose_secret().to_owned()),
        );
    }
    params
}

// The values the deployment pins, which the dispatch falls back to after the caller's own options
pub(crate) fn pinned(call: &VertexChatRequest) -> Pinned {
    let mut options = Extra::new();
    insert_text(&mut options, "vertex_project", call.project.as_deref());
    insert_text(&mut options, "vertex_location", call.location.as_deref());
    if let Some(credentials) = &call.credentials {
        options.insert(
            String::from("vertex_credentials"),
            Json::Text(credentials.expose_secret().to_owned()),
        );
    }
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

// The handler's options are the prompt crate's ordered object, one JSON conversion away from the dispatch's map
pub(crate) fn object(extra: &Extra) -> Result<Object, serde_json::Error> {
    let text = serde_json::to_string(extra)?;
    serde_json::from_str(&text)
}

pub(crate) fn messages(request: &ChatRequest) -> Result<Vec<Message>, serde_json::Error> {
    let text = serde_json::to_string(&request.messages)?;
    serde_json::from_str(&text)
}

// the credential as the document text the partner operations decode again at their boundary
pub(crate) fn credential_json(credentials: &ConfiguredCredentials) -> Json {
    match credentials {
        ConfiguredCredentials::Text(text) => Json::Text(text.expose_secret().to_owned()),
        ConfiguredCredentials::Source(source) => Json::Text(source.document()),
    }
}

fn insert_text(params: &mut Extra, name: &str, value: Option<&str>) {
    if let Some(text) = value {
        params.insert(name.to_owned(), Json::Text(text.to_owned()));
    }
}
