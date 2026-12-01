use std::collections::BTreeMap;

use base64::Engine as _;
use base64::alphabet::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use betterlite_config::sections::auth_headers::PassThroughEndpoint;
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;

use crate::auth_context_sources::sso::abbreviate_api_key;
use crate::auth_headers::decode::TypedValue;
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

// Python's b64decode ignores trailing bits and demands canonical padding for a partial group
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
);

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

// Starlette's Headers lowercases names and a Python dict keeps them exactly, which is the distinction the source
// check_api_key_for_custom_headers_or_pass_through_endpoints makes with its isinstance(request.headers, dict).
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

// get_api_key: x-litellm-api-key even empty, then nonempty Authorization, then the raw provider headers even empty,
// then a generateContent query key, then the last matching pass-through declaration in list order.
#[must_use]
pub fn get_api_key(input: &CredentialInput<'_>) -> CredentialHeaders {
    if let Some(value) = input.headers.get(X_LITELLM_API_KEY) {
        let api_key = get_bearer_token(value).unwrap_or_else(|| SecretString::from(value.clone()));
        return CredentialHeaders {
            api_key: Some(api_key),
            passed_in_key: Some(SecretString::from(value.clone())),
        };
    }
    let mut api_key = input.headers.get(AUTHORIZATION).map(SecretString::from);
    if let Some(value) = input.headers.get(AUTHORIZATION)
        && !value.is_empty()
    {
        let parsed = get_bearer_token(value).unwrap_or_else(|| SecretString::from(String::new()));
        return CredentialHeaders {
            api_key: Some(parsed),
            passed_in_key: Some(SecretString::from(value.clone())),
        };
    }
    for name in [AZURE_API_KEY, ANTHROPIC_API_KEY, GOOGLE_API_KEY, APIM_KEY] {
        if let Some(value) = input.headers.get(name) {
            return CredentialHeaders {
                api_key: Some(SecretString::from(value.clone())),
                passed_in_key: Some(SecretString::from(value.clone())),
            };
        }
    }
    if let Some(key) = input.query_key.filter(|key| !key.is_empty())
        && is_generate_content_route(input.route)
    {
        let secret = SecretString::from(key.to_owned());
        return CredentialHeaders {
            api_key: Some(secret.clone()),
            passed_in_key: Some(secret),
        };
    }
    let mut passed_in_key: Option<SecretString> = None;
    if let Some(endpoints) = input.pass_through_endpoints {
        for endpoint in endpoints {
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
            if let Some(value) = input.headers.get(&header_name) {
                api_key = Some(SecretString::from(value.clone()));
                passed_in_key.clone_from(&api_key);
            }
        }
    }
    CredentialHeaders {
        passed_in_key,
        api_key,
    }
}

// get_api_key_from_custom_header: a truthy configured header parses strictly, anything else returns an empty key.
// Unlike the source, the debug line names the header and never the received map.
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
    api_key: Option<SecretString>,
    container: HeaderContainer<'_>,
) -> Result<CheckedCredential, CredentialError> {
    let mut api_key = api_key;
    let registry = PassThroughRegistry {
        root_path: input.server_root_path.to_owned(),
        registrations: Vec::new(),
    };
    let mapped = registry.normalize_route(input.route).is_some_and(|route| {
        MAPPED_PASS_THROUGH_ROUTES
            .iter()
            .any(|prefix| route.starts_with(prefix))
    });
    if mapped && let Some(value) = container.get(LITELLM_USER_API_KEY_HEADER) {
        api_key = Some(SecretString::from(value.to_owned()));
    }
    let Some(endpoints) = input.pass_through_endpoints else {
        return Ok(CheckedCredential::Key(api_key));
    };
    for endpoint in endpoints {
        if endpoint.path.as_deref().unwrap_or_default() != input.route {
            continue;
        }
        if !endpoint.auth.is_enforced() {
            return Ok(CheckedCredential::Disabled);
        }
        if endpoint.custom_auth_parser.as_deref() == Some("langfuse") {
            let Some(selected) = api_key.as_ref() else {
                return Err(CredentialError::LangfuseMissing);
            };
            api_key = Some(SecretString::from(langfuse_public_key(
                selected.expose_secret(),
            )?));
        } else if let Some(headers) = endpoint.headers.as_ref() {
            let header_name = headers
                .get(LITELLM_USER_API_KEY_HEADER)
                .map_or("", String::as_str);
            // the source reads a dict request's headers exactly; a Starlette Headers object never takes this branch
            if let HeaderContainer::Dict(values) = &container
                && let Some(value) = values.get(header_name)
            {
                api_key = Some(SecretString::from(value.as_str().to_owned()));
            }
        }
    }
    Ok(CheckedCredential::Key(api_key))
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
        HeaderContainer::Headers(input.headers),
    )? {
        CheckedCredential::Disabled => Ok(Selection::Disabled),
        CheckedCredential::Key(key) => Ok(Selection::Credential(key)),
    }
}

// The langfuse parser: strip every Basic marker plus surrounding whitespace, base64-decode as text, take the part
// before the first colon. A str that is not ASCII fails before the bytes are decoded, as Python's b64decode does.
pub fn langfuse_public_key(credential: &str) -> Result<String, CredentialError> {
    let replaced = credential.replace("Basic ", "");
    let stripped = replaced.trim_matches(is_strip_whitespace);
    if !stripped.is_ascii() {
        return Err(CredentialError::NonAscii);
    }
    let decoded = decode_python_base64(stripped.as_bytes())?;
    let text = str::from_utf8(&decoded).map_err(|_error| CredentialError::Utf8)?;
    Ok(text.split(':').next().unwrap_or_default().to_owned())
}

// cpython's binascii.a2b_base64 without validate=True: bytes outside the alphabet are transparent, padding counts
// only after the last alphabet byte, and a remainder of one data byte is the count error rather than padding.
fn decode_python_base64(raw: &[u8]) -> Result<Vec<u8>, CredentialError> {
    let is_symbol = |byte: &u8| {
        matches!(
            *byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/'
        )
    };
    let trailing_padding = raw.iter().rposition(is_symbol).map_or(0_usize, |index| {
        raw.get(index..)
            .unwrap_or_default()
            .iter()
            .filter(|byte| **byte == b'=')
            .count()
    });
    let mut symbols: Vec<u8> = raw.iter().copied().filter(is_symbol).collect();
    match symbols.len() & 3_usize {
        0_usize => {}
        2_usize if trailing_padding < 2_usize => return Err(CredentialError::Base64Padding),
        3_usize if trailing_padding < 1_usize => return Err(CredentialError::Base64Padding),
        1_usize => return Err(CredentialError::Base64Count(symbols.len())),
        2_usize | 3_usize => {}
        _ => {}
    }
    while !symbols.len().is_multiple_of(4_usize) {
        symbols.push(b'=');
    }
    BASE64
        .decode(&symbols)
        .map_err(|_error| CredentialError::Base64Padding)
}

// str.strip() and str.isspace() also count U+001C to U+001F, which char::is_whitespace leaves out
const fn is_strip_whitespace(letter: char) -> bool {
    match letter {
        '\u{1c}'..='\u{1f}' => true,
        _ => letter.is_whitespace(),
    }
}

impl<'input> HeaderContainer<'input> {
    // the map behind Headers already holds lowercased names; a dict keeps whatever names it was given
    fn get(&self, name: &str) -> Option<&'input str> {
        match self {
            Self::Headers(values) => values.get(name).map(String::as_str),
            Self::Dict(values) => values.get(name).map(String::as_str),
        }
    }
}
