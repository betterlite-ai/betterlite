use betterlite_config::sections::vertex_credential_sources::credential_source::{
    ConfiguredCredentials, CredentialDecodeError, decode_vertex_credentials,
};
use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_models::decisions::{Extra, Json};

use super::VertexCompletionDispatchError;
use crate::vertex_embedding_dispatch::Pinned;

const PROJECT_ALIASES: [&str; 2] = ["vertex_project", "vertex_ai_project"];
const LOCATION_ALIASES: [&str; 2] = ["vertex_location", "vertex_ai_location"];
const CREDENTIAL_ALIASES: [&str; 2] = ["vertex_credentials", "vertex_ai_credentials"];

// the options after the alias pops, and the values the entry's fallback chain resolved
pub(super) struct Inherited {
    pub(super) optional_params: Extra,
    pub(super) project: Option<String>,
    pub(super) location: Option<String>,
    pub(super) credentials: Option<ConfiguredCredentials>,
}

pub(super) fn inherit(
    client: &Extra,
    pinned: &Pinned,
    settings: &VertexDispatchSettings,
) -> Result<Inherited, VertexCompletionDispatchError> {
    let mut optional_params = merged_options(client, &pinned.options);
    let project =
        take_text(&mut optional_params, &PROJECT_ALIASES)?.or_else(|| settings.project.clone());
    let location =
        take_text(&mut optional_params, &LOCATION_ALIASES)?.or_else(|| settings.location.clone());
    let credentials = take_credentials(&mut optional_params, pinned)?
        .or_else(|| settings.credentials.as_deref().cloned());
    Ok(Inherited {
        optional_params,
        project,
        location,
        credentials,
    })
}

// the router spreads the deployment's params under the client's, so a name the client sent keeps its value
fn merged_options(client: &Extra, pinned: &Extra) -> Extra {
    let mut merged = client.clone();
    for (name, value) in pinned {
        merged.entry(name.clone()).or_insert_with(|| value.clone());
    }
    merged
}

fn take_text(
    params: &mut Extra,
    names: &[&'static str],
) -> Result<Option<String>, VertexCompletionDispatchError> {
    take_alias(params, names).map(text_option).transpose()
}

// an absent or falsy alias falls through to the next name; a truthy one stops the chain
fn take_alias(params: &mut Extra, names: &[&'static str]) -> Option<(&'static str, Json)> {
    for name in names {
        let Some(value) = params.shift_remove(*name) else {
            continue;
        };
        if !truthy(&value) {
            continue;
        }
        return Some((*name, value));
    }
    None
}

// the credential chain over the merged view; a pin no pop reaches is read where the pop would find it
fn take_credentials(
    params: &mut Extra,
    pinned: &Pinned,
) -> Result<Option<ConfiguredCredentials>, VertexCompletionDispatchError> {
    for name in CREDENTIAL_ALIASES {
        if let Some(value) = params.shift_remove(name) {
            if !truthy(&value) {
                continue;
            }
            return credential_option((name, value)).map(Some);
        }
        // an empty credential pin is the "" it was decoded from, a falsy value the chain looks past
        let reachable = pinned
            .credentials
            .iter()
            .find(|(alias, credentials)| *alias == name && credentials.as_text() != Some(""));
        if let Some((_alias, credentials)) = reachable {
            return Ok(Some(credentials.clone()));
        }
    }
    Ok(None)
}

// Python truthiness decides every `a or b` in the two entries
pub(super) fn truthy(value: &Json) -> bool {
    match value {
        Json::Null => false,
        Json::Bool(flag) => *flag,
        Json::Number(number) => number.as_f64().is_some_and(|number| number != 0.0_f64),
        Json::Text(text) => !text.is_empty(),
        Json::List(items) => !items.is_empty(),
        Json::Object(fields) => !fields.is_empty(),
    }
}

fn text_option(
    (field, value): (&'static str, Json),
) -> Result<String, VertexCompletionDispatchError> {
    let Json::Text(text) = value else {
        return Err(VertexCompletionDispatchError::TextOption {
            field: field.to_owned(),
        });
    };
    Ok(text)
}

// LiteLLM declares the credential as a string or an inline service-account object
fn credential_option(
    (field, value): (&'static str, Json),
) -> Result<ConfiguredCredentials, VertexCompletionDispatchError> {
    let decoded = match value {
        Json::Text(text) => ConfiguredCredentials::from_text(text),
        Json::Object(account) => serde_json::to_vec(&account)
            .map_err(CredentialDecodeError::Json)
            .and_then(|document| decode_vertex_credentials(&document))
            .map(ConfiguredCredentials::Source),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) => {
            return Err(VertexCompletionDispatchError::CredentialType {
                field: field.to_owned(),
            });
        }
    };
    decoded.map_err(|source| VertexCompletionDispatchError::Credentials {
        field: field.to_owned(),
        source,
    })
}
