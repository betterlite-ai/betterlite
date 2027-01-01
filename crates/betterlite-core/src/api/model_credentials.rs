use std::convert::Infallible;
use std::error::Error;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_models::controls::call_params::{TRUSTED_CREDENTIALS_KEY, TrustedCredentials};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use secrecy::SecretString;
use thiserror::Error;

use super::vertex_service_bindings::SLOT;
use crate::api::file_credentials::catalog::CredentialCatalog;
use crate::api::file_credentials::team::{TeamCredentialError, selected_provider_credentials};

mod tests;

// LiteLLM's default operation_context; Rust has no default arguments, so each caller passes this one
pub const DEFAULT_OPERATION_CONTEXT: &str = "file operation";

// The detail the router check answers with; it is an HTTPException and has no error type of its own
pub const ROUTER_MISSING_DETAIL: &str = "Router not initialized. Cannot use model-based routing.";

pub type MetadataPins = Result<TrustedCredentials, Box<ProxyException>>;

// Router.get_deployment_credentials_with_provider, answered by whichever router the server hands the file and batch routes
pub trait CredentialSource {
    type Error: Error + Send + Sync + 'static;

    fn credentials_with_provider(
        &self,
        model_id: &str,
        team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, Self::Error>;

    fn provider_secret(&self, _model_id: &str, _team_id: Option<&str>) -> Option<SecretString> {
        None
    }

    // Metadata can pass private fields to storage. Provider listing copies its credentials into request data.
    fn for_metadata(&self) -> Option<Self>
    where
        Self: Sized,
    {
        None
    }

    fn metadata_pins(self) -> Option<MetadataPins>
    where
        Self: Sized,
    {
        None
    }

    // a source built before the router was installed answers as a missing router until one is
    fn installed(&self) -> bool {
        true
    }
}

// the three failures of get_credentials_for_model: two HTTPException branches and the port's own error
#[derive(Debug, Error)]
pub enum CredentialLookupError<SourceError = Infallible>
where
    SourceError: Error + 'static,
{
    #[error("{}", ROUTER_MISSING_DETAIL)]
    RouterMissing,
    #[error(transparent)]
    ModelNotFound(#[from] ProxyModelNotFoundError),
    #[error("the credential source failed to resolve model `{model_id}`")]
    Source {
        model_id: String,
        #[source]
        source: SourceError,
    },
}

impl<SourceError> CredentialLookupError<SourceError>
where
    SourceError: Error + 'static,
{
    // only the two HTTPException branches carry a status; a port failure keeps whatever the router answered with
    #[must_use]
    pub const fn status(&self) -> Option<u16> {
        match self {
            Self::RouterMissing => Some(500),
            Self::ModelNotFound(_) => Some(ProxyModelNotFoundError::STATUS.as_u16()),
            Self::Source { .. } => None,
        }
    }

    // HTTPException's detail is {"error": <text>} for both branches LiteLLM raises itself
    #[must_use]
    pub fn detail_error(&self) -> Option<&str> {
        match self {
            Self::RouterMissing => Some(ROUTER_MISSING_DETAIL),
            Self::ModelNotFound(error) => Some(&error.detail.error),
            Self::Source { .. } => None,
        }
    }
}

// get_credentials_for_model: the router check first, then the lookup, then the missing-model error with retry false
pub fn get_credentials_for_model<Source>(
    source: Option<&Source>,
    model_id: &str,
    operation_context: &str,
) -> Result<JsonObject, CredentialLookupError<Source::Error>>
where
    Source: CredentialSource,
{
    let Some(router) = source.filter(|installed| installed.installed()) else {
        return Err(CredentialLookupError::RouterMissing);
    };
    let found = router
        .credentials_with_provider(model_id, None)
        .map_err(|failure| CredentialLookupError::Source {
            model_id: model_id.to_owned(),
            source: failure,
        })?;
    found.ok_or_else(|| {
        CredentialLookupError::ModelNotFound(ProxyModelNotFoundError::new(
            operation_context,
            model_id,
            false,
        ))
    })
}

// prepare_data_with_credentials: dict.update, the snapshot, custom_llm_provider leaving data, then the file id
pub fn prepare_data_with_credentials(
    data: &mut JsonObject,
    credentials: &JsonObject,
    file_id: Option<&str>,
    include_internal_credentials: bool,
) -> Option<TrustedCredentials> {
    for (name, value) in credentials {
        data.insert(name.clone(), value.clone());
    }
    data.shift_remove(SLOT);
    let snapshot = include_internal_credentials.then(|| trusted_snapshot(credentials));
    if include_internal_credentials {
        // LiteLLM assigns its read-only mapping over whatever the caller's data carried under this key
        data.shift_remove(TRUSTED_CREDENTIALS_KEY);
    }
    data.shift_remove("custom_llm_provider");
    if let Some(id) = file_id {
        data.insert("file_id".to_owned(), Json::Text(id.to_owned()));
    }
    snapshot
}

// the snapshot's readers take text fields only, so objects and lists such as vertex_credentials and the tag lists stay out
#[must_use]
pub fn trusted_snapshot(credentials: &JsonObject) -> TrustedCredentials {
    let values = credentials
        .iter()
        .filter_map(|(name, value)| match value {
            Json::Text(text) => Some((name.clone(), SecretString::from(text.clone()))),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        })
        .collect();
    TrustedCredentials { values }
}

pub fn apply_team_trusted<Catalog>(
    data: &mut JsonObject,
    catalog: Option<&Catalog>,
    principal: &Principal,
    provider: &str,
    expansion: &ExpansionContext<'_>,
) -> Result<Option<TrustedCredentials>, TeamCredentialError<Catalog::Error>>
where
    Catalog: CredentialCatalog,
{
    let Some((mut credentials, secret)) =
        selected_provider_credentials(catalog, principal, provider, expansion)?
    else {
        return Ok(None);
    };
    let api_key = secret.or_else(|| match credentials.shift_remove("api_key") {
        Some(Json::Text(text)) => Some(SecretString::from(text)),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    });
    credentials.shift_remove(TRUSTED_CREDENTIALS_KEY);
    let _snapshot = prepare_data_with_credentials(data, &credentials, None, false);
    let mut trusted = trusted_snapshot(&credentials);
    if let Some(trusted_key) = api_key {
        trusted.values.insert(String::from("api_key"), trusted_key);
    }
    Ok(Some(trusted))
}
