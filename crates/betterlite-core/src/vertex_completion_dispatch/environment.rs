use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::vertex::VertexDispatchSettings;
use secrecy::{ExposeSecret as _, SecretString};

use super::{Entry, SelectionRequest, VertexCompletionDispatchError, select};

// The values the entry's get_secret links answered for one call, read after the litellm tier
#[derive(Clone, Debug, Default)]
pub struct VertexEnvironment {
    pub project: Option<String>,
    pub location: Option<String>,
    pub credentials: Option<ConfiguredCredentials>,
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
}

// One get_secret link of the two entries' chains
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnvironmentLink {
    Project,
    Location,
    Credentials,
    ApiKey,
    ApiBase,
}

// The links one call's chain reaches, in the order the entry evaluates them
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EnvironmentReads {
    pub links: Vec<EnvironmentLink>,
}

// select over an empty environment: a value it left unset is a get_secret read LiteLLM makes for this call
pub fn environment_reads(
    request: SelectionRequest<'_>,
    settings: &VertexDispatchSettings,
) -> Result<EnvironmentReads, VertexCompletionDispatchError> {
    let empty = VertexEnvironment::default();
    let resolution = select(
        SelectionRequest {
            environment: &empty,
            ..request
        },
        settings,
    )?;
    // only the call's own key stops the beta key chain, since litellm.api_key comes after the environment names
    let key_unset = request
        .api_key
        .is_none_or(|key| key.expose_secret().is_empty());
    let reached = [
        (EnvironmentLink::Project, resolution.project.is_none()),
        (EnvironmentLink::Location, resolution.location.is_none()),
        (
            EnvironmentLink::Credentials,
            resolution.credentials.is_none(),
        ),
        (
            EnvironmentLink::ApiKey,
            request.entry == Entry::Beta && key_unset,
        ),
        (EnvironmentLink::ApiBase, resolution.api_base.is_none()),
    ];
    Ok(EnvironmentReads {
        links: reached
            .into_iter()
            .filter_map(|(link, read)| read.then_some(link))
            .collect(),
    })
}
