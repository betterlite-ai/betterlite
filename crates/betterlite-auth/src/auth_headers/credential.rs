use std::collections::BTreeMap;

use betterlite_config::sections::auth_headers::{PassThroughAuth, PassThroughEndpoint};
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;

use crate::auth_context_sources::sso::abbreviate_api_key;
use crate::auth_headers::decode::TypedValue;
use crate::auth_headers::langfuse::langfuse_public_key;
use crate::auxiliary_routes::MAPPED_PASS_THROUGH_ROUTES;
use crate::bearer_credentials::get_bearer_token;
use crate::pass_through_registry::PassThroughRegistry;
use crate::route_match::canonical::is_generate_content_route;

// abbreviate_api_key keeps the last four characters of a credential at least this long
const MINIMUM_CUSTOM_KEY_LENGTH: i64 = 16;
const LITELLM_USER_API_KEY_HEADER: &str = "litellm_user_api_key";
const X_LITELLM_API_KEY: &str = "x-litellm-api-key";
const AUTHORIZATION: &str = "authorization";
const AZURE_API_KEY: &str = "api-key";
const ANTHROPIC_API_KEY: &str = "x-api-key";
const GOOGLE_API_KEY: &str = "x-goog-api-key";
const APIM_KEY: &str = "ocp-apim-subscription-key";
// user_api_key_auth's Security parameters besides Authorization; a direct call that passes api_key leaves all of them unset
pub const SECURITY_KEY_HEADERS: [&str; 5] = [
    X_LITELLM_API_KEY,
    AZURE_API_KEY,
    ANTHROPIC_API_KEY,
    GOOGLE_API_KEY,
    APIM_KEY,
];

// The request-side values the credential selectors read; every string is already the text of one header.
pub struct CredentialInput<'input> {
    pub route: &'input str,
    pub headers: &'input BTreeMap<String, String>,
    pub query_key: Option<&'input str>,
    pub custom_key_header_name: Option<&'input str>,
    pub pass_through_endpoints: Option<&'input [PassThroughEndpoint]>,
    pub server_root_path: &'input str,
}

#[derive(Clone)]
pub struct CredentialHeaders {
    pub api_key: Option<SecretString>,
    pub passed_in_key: Option<SecretString>,
}

// Starlette's Headers lowercases names and a Python dict keeps them exactly, the distinction the source's isinstance(request.headers, dict) makes.
pub enum HeaderContainer<'input> {
    Headers(&'input BTreeMap<String, String>),
    Dict(&'input BTreeMap<String, String>),
}

pub enum CheckedCredential {
    Disabled,
    Key(Option<SecretString>),
}

pub enum Selection {
    Disabled,
    Credential(Option<SecretString>),
}

#[derive(Debug, Error)]
pub enum CredentialError {
    #[error("the langfuse credential is missing")]
    LangfuseMissing,
    #[error("the langfuse credential is not ASCII")]
    NonAscii,
    #[error(
        "Invalid base64-encoded string: number of data characters ({0}) cannot be 1 more than a multiple of 4"
    )]
    Base64Count(usize),
    #[error("Incorrect padding")]
    Base64Padding,
    #[error("the langfuse credential is not UTF-8")]
    Utf8,
}

impl TypedValue {
    #[must_use]
    pub fn credential_input(&self) -> CredentialInput<'_> {
        CredentialInput {
            route: &self.route,
            headers: &self.headers,
            query_key: self.query_key.as_deref(),
            custom_key_header_name: self.custom_key_header_name.as_deref(),
            pass_through_endpoints: self.pass_through_endpoints.as_deref(),
            server_root_path: &self.server_root_path,
        }
    }
}

// get_api_key: x-litellm-api-key even empty, nonempty Authorization, the raw provider headers, a generateContent query key, then the last matching pass-through declaration.
#[must_use]
pub fn get_api_key(input: &CredentialInput<'_>) -> CredentialHeaders {
    let api_key = input
        .headers
        .get(AUTHORIZATION)
        .map(|value| SecretString::from(value.as_str()));
    if let Some(headers) = bearer_key(input) {
        return headers;
    }
    if let Some(headers) = provider_key(input) {
        return headers;
    }
    // a nonempty ?key on a generateContent route is both the credential and the passed-in key
    let query = input.query_key.filter(|key| !key.is_empty());
    if is_generate_content_route(input.route)
        && let Some(key) = query
    {
        let secret = SecretString::from(key.to_owned());
        return CredentialHeaders {
            api_key: Some(secret.clone()),
            passed_in_key: Some(secret),
        };
    }
    if let Some(value) = pass_through_key(input) {
        return CredentialHeaders {
            api_key: Some(value.clone()),
            passed_in_key: Some(value),
        };
    }
    CredentialHeaders {
        api_key,
        passed_in_key: None,
    }
}

// x-litellm-api-key present even empty wins, and its bearer parse falls back to the received text; a nonempty Authorization parses strictly, where a failed parse is the empty key. Both keep the raw header as the passed-in key, and an empty Authorization is no credential and leaves get_api_key's raw seed in place.
fn bearer_key(input: &CredentialInput<'_>) -> Option<CredentialHeaders> {
    let custom = input.headers.get(X_LITELLM_API_KEY);
    let authorization = input
        .headers
        .get(AUTHORIZATION)
        .filter(|value| !value.is_empty());
    let (received, fallback) = match (custom, authorization) {
        (Some(value), _) => (value, true),
        (None, Some(value)) => (value, false),
        (None, None) => return None,
    };
    let api_key = match get_bearer_token(received) {
        Some(parsed) => parsed,
        None if fallback => SecretString::from(received.clone()),
        None => SecretString::from(String::new()),
    };
    Some(CredentialHeaders {
        api_key: Some(api_key),
        passed_in_key: Some(SecretString::from(received.clone())),
    })
}

// The provider header strings are credentials exactly as received; the first one present wins even empty.
fn provider_key(input: &CredentialInput<'_>) -> Option<CredentialHeaders> {
    let received = [AZURE_API_KEY, ANTHROPIC_API_KEY, GOOGLE_API_KEY, APIM_KEY]
        .into_iter()
        .find_map(|name| input.headers.get(name))?;
    let secret = SecretString::from(received.clone());
    Some(CredentialHeaders {
        api_key: Some(secret.clone()),
        passed_in_key: Some(secret),
    })
}

// Every matching declaration with a headers map can replace the credential, and the last one wins.
fn pass_through_key(input: &CredentialInput<'_>) -> Option<SecretString> {
    let mut selected = None;
    for endpoint in input.pass_through_endpoints? {
        if endpoint.path.as_deref().unwrap_or_default() != input.route {
            continue;
        }
        let Some(headers) = endpoint.headers.as_ref() else {
            continue;
        };
        let header_name = headers
            .get(LITELLM_USER_API_KEY_HEADER)
            .map_or("", String::as_str)
            .to_lowercase();
        if let Some(received) = input.headers.get(&header_name) {
            selected = Some(SecretString::from(received.clone()));
        }
    }
    selected
}

// get_api_key_from_custom_header: a truthy configured header parses strictly and anything else gives an empty key; the debug line never names the received map.
#[must_use]
pub fn custom_key_header(headers: &BTreeMap<String, String>, name: &str) -> SecretString {
    let header_name = name.to_lowercase();
    let Some(value) = headers.get(&header_name).filter(|value| !value.is_empty()) else {
        tracing::debug!(header = %header_name, "no LiteLLM virtual key passed in the custom header");
        return SecretString::from(String::new());
    };
    let api_key = get_bearer_token(value).unwrap_or_else(|| SecretString::from(String::new()));
    tracing::debug!(
        header = %header_name,
        api_key = %abbreviate_api_key(&api_key, MINIMUM_CUSTOM_KEY_LENGTH),
        "found the custom API key header"
    );
    api_key
}

// The second pass-through check: the mapped prefixes, then every matching declaration in order.
pub fn check_pass_through(
    input: &CredentialInput<'_>,
    mut api_key: Option<SecretString>,
    container: &HeaderContainer<'_>,
) -> Result<CheckedCredential, CredentialError> {
    if let Some(value) = mapped_prefix_key(input, container) {
        api_key = Some(value);
    }
    let Some(endpoints) = input.pass_through_endpoints else {
        return Ok(CheckedCredential::Key(api_key));
    };
    for endpoint in endpoints {
        if endpoint.path.as_deref().unwrap_or_default() != input.route {
            continue;
        }
        if matches!(endpoint.auth, PassThroughAuth::Disabled) {
            return Ok(CheckedCredential::Disabled);
        }
        if endpoint.custom_auth_parser.as_deref() == Some("langfuse") {
            api_key = Some(langfuse_key(api_key.as_ref())?);
        } else {
            // the source reads a dict request's headers exactly; a Starlette Headers object never takes this branch
            let Some(headers) = endpoint.headers.as_ref() else {
                continue;
            };
            let header_name = headers
                .get(LITELLM_USER_API_KEY_HEADER)
                .map_or("", String::as_str);
            if let HeaderContainer::Dict(values) = container
                && let Some(value) = values.get(header_name)
            {
                api_key = Some(SecretString::from(value.as_str().to_owned()));
            }
        }
    }
    Ok(CheckedCredential::Key(api_key))
}

// langfuse reads the public key from the Basic credential's user name; a missing credential is the source's error.
fn langfuse_key(api_key: Option<&SecretString>) -> Result<SecretString, CredentialError> {
    let Some(selected) = api_key else {
        return Err(CredentialError::LangfuseMissing);
    };
    Ok(SecretString::from(langfuse_public_key(
        selected.expose_secret(),
    )?))
}

// A mapped pass-through prefix reads the one request header of that name, even empty.
fn mapped_prefix_key(
    input: &CredentialInput<'_>,
    container: &HeaderContainer<'_>,
) -> Option<SecretString> {
    let registry = PassThroughRegistry {
        root_path: input.server_root_path.to_owned(),
        registrations: Vec::new(),
    };
    let mapped = registry.normalize_route(input.route).is_some_and(|route| {
        MAPPED_PASS_THROUGH_ROUTES
            .iter()
            .any(|prefix| route.starts_with(prefix))
    });
    if !mapped {
        return None;
    }
    let value = container.get(LITELLM_USER_API_KEY_HEADER)?;
    Some(SecretString::from(value.to_owned()))
}

// The whole selection the request path performs, with the configured custom header replacing the credential.
pub fn select(input: &CredentialInput<'_>) -> Result<Selection, CredentialError> {
    let mut selected = get_api_key(input);
    if let Some(name) = input.custom_key_header_name {
        selected.api_key = Some(custom_key_header(input.headers, name));
    }
    match check_pass_through(
        input,
        selected.api_key,
        &HeaderContainer::Headers(input.headers),
    )? {
        CheckedCredential::Disabled => Ok(Selection::Disabled),
        CheckedCredential::Key(key) => Ok(Selection::Credential(key)),
    }
}

impl<'input> HeaderContainer<'input> {
    // the map behind Headers already holds lowercased names; a dict keeps whatever names it was given
    fn get(&self, name: &str) -> Option<&'input str> {
        match self {
            Self::Headers(values) | Self::Dict(values) => values.get(name).map(String::as_str),
        }
    }
}
