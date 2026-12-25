use betterlite_config::sections::vertex_credential_sources::credential_source::{
    ConfiguredCredentials, CredentialDecodeError,
};
use betterlite_core::vertex_completion_dispatch::Entry;
use betterlite_core::vertex_completion_dispatch::environment::{
    EnvironmentLink, EnvironmentReads, VertexEnvironment,
};
use betterlite_openai::chat::deployment::vertex::{VertexChatFailure, VertexRejection};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::error::Category;
use thiserror::Error;

use super::execution::rejected;

const VERTEXAI_PROJECT: &str = "VERTEXAI_PROJECT";
const VERTEXAI_LOCATION: &str = "VERTEXAI_LOCATION";
const VERTEXAI_CREDENTIALS: &str = "VERTEXAI_CREDENTIALS";
const GOOGLE_API_KEY: &str = "GOOGLE_API_KEY";
const GEMINI_API_KEY: &str = "GEMINI_API_KEY";
const PALM_API_KEY: &str = "PALM_API_KEY";
const VERTEXAI_API_BASE: &str = "VERTEXAI_API_BASE";
const GEMINI_API_BASE: &str = "GEMINI_API_BASE";

// Each message names the variable and never the value the manager or the environment answered
#[derive(Debug, Error)]
pub(super) enum LiveReadError {
    #[error(transparent)]
    Text(#[from] SecretTextError),
    #[error("the secret GOOGLE_API_KEY or GEMINI_API_KEY could not be read")]
    Key {
        #[source]
        source: SecretLookupError,
    },
    #[error("the secret VERTEXAI_CREDENTIALS is not a readable credential")]
    Credentials {
        #[source]
        source: CredentialsCause,
    },
}

// serde's text quotes the scalar it refused and Unsupported names the document's type, pieces of the manager's answer, so the warn chain keeps neither
#[derive(Debug, Error)]
pub(super) enum CredentialsCause {
    #[error("the document did not decode: a {category} error at line {line}, column {column}")]
    Json {
        category: &'static str,
        line: usize,
        column: usize,
    },
    #[error("the document names a credential type with no Google auth SDK builder")]
    Unsupported,
    #[error(transparent)]
    Decode(CredentialDecodeError),
}

impl From<CredentialDecodeError> for CredentialsCause {
    fn from(error: CredentialDecodeError) -> Self {
        match error {
            CredentialDecodeError::Json(json) => {
                let category = match json.classify() {
                    Category::Io => "io",
                    Category::Syntax => "syntax",
                    Category::Data => "data",
                    Category::Eof => "eof",
                };
                Self::Json {
                    category,
                    line: json.line(),
                    column: json.column(),
                }
            }
            CredentialDecodeError::Unsupported { .. } => Self::Unsupported,
            kept @ (CredentialDecodeError::TooLarge { .. }
            | CredentialDecodeError::Utf8(_)
            | CredentialDecodeError::Executable) => Self::Decode(kept),
        }
    }
}

// the get_secret links the entry's chain reaches, a failed read answering as the token failures do
pub(super) async fn read_environment(
    secrets: &LiveSecrets,
    entry: Entry,
    reads: EnvironmentReads,
) -> Result<VertexEnvironment, VertexChatFailure> {
    read_links(secrets, entry, reads)
        .await
        .map_err(|error| rejected(500, VertexRejection::Credentials, &error))
}

async fn read_links(
    secrets: &LiveSecrets,
    entry: Entry,
    reads: EnvironmentReads,
) -> Result<VertexEnvironment, LiveReadError> {
    let mut environment = VertexEnvironment::default();
    for link in reads.links {
        match link {
            EnvironmentLink::Project => {
                let read = secrets.secret_text(VERTEXAI_PROJECT).await?;
                environment.project = read.map(|text| text.expose_secret().to_owned());
            }
            EnvironmentLink::Location => {
                let read = secrets.secret_text(VERTEXAI_LOCATION).await?;
                environment.location = read.map(|text| text.expose_secret().to_owned());
            }
            EnvironmentLink::Credentials => {
                environment.credentials = credentials(secrets).await?;
            }
            EnvironmentLink::ApiKey => {
                environment.api_key = gemini_key(secrets).await?;
            }
            EnvironmentLink::ApiBase => {
                let name = match entry {
                    Entry::Normal => VERTEXAI_API_BASE,
                    Entry::Beta => GEMINI_API_BASE,
                };
                let read = secrets.secret_text(name).await?;
                environment.api_base = read.map(|text| text.expose_secret().to_owned());
            }
        }
    }
    Ok(environment)
}

// a VERTEXAI_CREDENTIALS text is decoded as the vertex_credentials option text is
async fn credentials(
    secrets: &LiveSecrets,
) -> Result<Option<ConfiguredCredentials>, LiveReadError> {
    let Some(text) = secrets.secret_text(VERTEXAI_CREDENTIALS).await? else {
        return Ok(None);
    };
    ConfiguredCredentials::from_text(text.expose_secret().to_owned())
        .map(Some)
        .map_err(|error| LiveReadError::Credentials {
            source: CredentialsCause::from(error),
        })
}

// get_api_key_from_env drops a boolean answer, and a boolean PALM_API_KEY is refused where get_secret would send it as the key
async fn gemini_key(secrets: &LiveSecrets) -> Result<Option<SecretString>, LiveReadError> {
    let environment_key = secrets
        .first_str(&[GOOGLE_API_KEY, GEMINI_API_KEY])
        .await
        .map_err(|source| LiveReadError::Key { source })?;
    if let Some(key) = environment_key {
        return Ok(Some(key));
    }
    Ok(secrets.secret_text(PALM_API_KEY).await?)
}
