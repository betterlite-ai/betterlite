use std::fmt;

use betterlite_config::sections::vertex_credential_sources::credential_source::{
    ConfiguredCredentials, CredentialDecodeError,
};
use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_models::decisions::{Extra, Json};
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;

use self::aliases::inherit;
use self::environment::VertexEnvironment;
use crate::vertex_embedding_dispatch::Pinned;

mod aliases;
pub mod environment;
mod tests;

const STREAM: &str = "stream";

// The two completion entries main.py dispatches to, which differ in their base and key chains
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Entry {
    Normal,
    Beta,
}

// VertexAIModelRoute, with the BGE and NON_GEMINI branches the legacy handler answers as Legacy
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Route {
    Partner,
    Gemini,
    Gemma,
    ModelGarden,
    AgentEngine,
    Legacy,
}

#[derive(Clone, Copy)]
pub struct SelectionRequest<'call> {
    pub entry: Entry,
    pub model: &'call str,
    // the caller's B1306 classification, which the beta entry sets to Gemini without asking the model names
    pub route: Route,
    pub api_base: Option<&'call str>,
    pub api_key: Option<&'call SecretString>,
    pub optional_params: &'call Extra,
    pub litellm_params: &'call Extra,
    pub pinned: Option<&'call Pinned>,
    // the get_secret answers this call read; each chain takes them after its litellm tier
    pub environment: &'call VertexEnvironment,
    pub acompletion: bool,
}

#[derive(Clone)]
pub struct Resolution {
    pub entry: Entry,
    pub route: Route,
    pub project: Option<String>,
    pub location: Option<String>,
    pub credentials: Option<ConfiguredCredentials>,
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
    // the options the handler receives, after the alias pops
    pub optional_params: Extra,
    pub litellm_params: Extra,
    // the legacy branch wraps its answer only for a literal true stream on a synchronous call
    pub legacy_stream: bool,
}

// The handler parameters can carry credential documents, so a log of the resolution masks every such value.
impl fmt::Debug for Resolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Resolution")
            .field("entry", &self.entry)
            .field("route", &self.route)
            .field("project", &self.project)
            .field("location", &self.location)
            .field(
                "credentials",
                &self.credentials.as_ref().map(|_| "redacted"),
            )
            .field("api_base", &self.api_base)
            .field("api_key", &self.api_key.as_ref().map(|_| "redacted"))
            .field("optional_params", &Redacted(&self.optional_params))
            .field("litellm_params", &Redacted(&self.litellm_params))
            .field("legacy_stream", &self.legacy_stream)
            .finish()
    }
}

struct Redacted<'params>(&'params Extra);

impl fmt::Debug for Redacted<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = f.debug_map();
        for (name, value) in self.0 {
            map.entry(name, &Masked(name, value));
        }
        map.finish()
    }
}

// one parameter value as a log shows it: a credential-bearing name hides its value
struct Masked<'params>(&'params str, &'params Json);

impl fmt::Debug for Masked<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if is_secret(self.0) {
            return f.write_str("\"redacted\"");
        }
        fmt::Debug::fmt(self.1, f)
    }
}

fn is_secret(name: &str) -> bool {
    [
        "credential",
        "api_key",
        "refresh_token",
        "client_secret",
        "private_key",
        "access_token",
    ]
    .iter()
    .any(|marker| name.contains(marker))
}

#[derive(Debug, Error)]
pub enum VertexCompletionDispatchError {
    #[error("the {field} option must be a string")]
    TextOption { field: String },
    #[error("the {field} option must be a string or an object")]
    CredentialType { field: String },
    #[error("the {field} option is not a readable credential")]
    Credentials {
        field: String,
        #[source]
        source: CredentialDecodeError,
    },
}

pub fn select(
    request: SelectionRequest<'_>,
    settings: &VertexDispatchSettings,
) -> Result<Resolution, VertexCompletionDispatchError> {
    let pinned = request.pinned.cloned().unwrap_or_default();
    let inherited = inherit(
        request.optional_params,
        &pinned,
        settings,
        request.environment,
    )?;
    let api_base = resolve_api_base(request, &pinned, settings);
    let api_key = match request.entry {
        Entry::Beta => beta_key(request.api_key, request.environment, settings),
        Entry::Normal => None,
    };
    let mut litellm_params = request.litellm_params.clone();
    let route = request.route;
    // only the legacy branch wraps, and it reads the options as the entry received them
    let legacy_stream = route == Route::Legacy
        && inherited.optional_params.get(STREAM) == Some(&Json::Bool(true))
        && !request.acompletion;
    write_agent_engine_params(
        route,
        &mut litellm_params,
        inherited.project.as_deref(),
        inherited.location.as_deref(),
        inherited.credentials.as_ref(),
    );
    Ok(Resolution {
        entry: request.entry,
        route,
        project: inherited.project,
        location: inherited.location,
        credentials: inherited.credentials,
        api_base,
        api_key,
        optional_params: inherited.optional_params,
        litellm_params,
        legacy_stream,
    })
}

// api_base or litellm.api_base, then the entry's base name the call read
fn resolve_api_base(
    request: SelectionRequest<'_>,
    pinned: &Pinned,
    settings: &VertexDispatchSettings,
) -> Option<String> {
    [
        request.api_base.map(str::to_owned),
        pinned.api_base.clone(),
        settings.generic_api_base.clone(),
        request.environment.api_base.clone(),
    ]
    .into_iter()
    .flatten()
    .find(|base| !base.is_empty())
}

// api_key, then the Gemini key names the call read, then litellm.api_key
fn beta_key(
    explicit: Option<&SecretString>,
    environment: &VertexEnvironment,
    settings: &VertexDispatchSettings,
) -> Option<SecretString> {
    [
        explicit.cloned(),
        environment.api_key.clone(),
        settings.generic_api_key.clone(),
    ]
    .into_iter()
    .flatten()
    .find(|key| !key.expose_secret().is_empty())
}

// Agent Engine reads the resolved values from litellm_params, and writes them even when absent
fn write_agent_engine_params(
    route: Route,
    litellm_params: &mut Extra,
    project: Option<&str>,
    location: Option<&str>,
    credentials: Option<&ConfiguredCredentials>,
) {
    if route != Route::AgentEngine {
        return;
    }
    litellm_params.insert(
        String::from("vertex_project"),
        project.map_or(Json::Null, |text| Json::Text(text.to_owned())),
    );
    litellm_params.insert(
        String::from("vertex_location"),
        location.map_or(Json::Null, |text| Json::Text(text.to_owned())),
    );
    litellm_params.insert(
        String::from("vertex_credentials"),
        credentials.map_or(Json::Null, credential_json),
    );
}

// the credential as the document the Agent Engine handler reads
fn credential_json(credentials: &ConfiguredCredentials) -> Json {
    match credentials {
        ConfiguredCredentials::Text(text) => Json::Text(text.expose_secret().to_owned()),
        ConfiguredCredentials::Source(source) => Json::Text(source.document()),
    }
}
