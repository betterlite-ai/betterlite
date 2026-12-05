use super::DiscoveryError;
use crate::mcp::upstream_auth::Headers;
use crate::mcp::upstream_client::{ClientRequest, environment::references_user_env};
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::credentials::AuthValue;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Deserialize, Serialize, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct DiscoveryKey(pub String, pub Option<String>);
#[derive(Deserialize)]
struct Identity {
    user_id: Option<String>,
    api_key: Option<SecretString>,
}
#[derive(Serialize)]
#[serde(untagged)]
enum AuthMaterial<'value> {
    Text(&'value str),
    Headers(BTreeMap<&'value str, &'value str>),
}
pub fn discovery_key(
    request: &ClientRequest<'_>,
    fingerprint: Option<&str>,
) -> Result<DiscoveryKey, DiscoveryError> {
    let fields = &request.server.fields;
    let per_user = per_user_server(request);
    let header = auth_material(request.mcp_auth_header);
    let extra = exposed_headers(&request.extra_headers);
    let env = request.stdio_env.as_ref().map(plain_headers);
    let subject = request
        .subject_token
        .as_ref()
        .map(|value| value.expose_secret());
    if !per_user
        && header.as_ref().is_none_or(AuthMaterial::is_empty)
        && extra.is_none()
        && env.as_ref().is_none_or(BTreeMap::is_empty)
        && subject.is_none_or(str::is_empty)
    {
        return Ok(DiscoveryKey(fields.server_id.clone(), None));
    }
    let identity = caller_identity(request, per_user)?;
    let caller = identity.as_ref().map(|record| {
        (
            record.user_id.as_deref(),
            record.api_key.as_ref().map(|value| value.expose_secret()),
        )
    });
    let material = (caller, header, extra, env, subject, fingerprint);
    Ok(DiscoveryKey(
        fields.server_id.clone(),
        Some(hash_material(&material)?),
    ))
}
fn hash_material<T>(material: &T) -> Result<String, DiscoveryError>
where
    T: Serialize,
{
    let encoded = SecretString::from(serde_json::to_string(material)?);
    Ok(hex::encode(Sha256::digest(
        encoded.expose_secret().as_bytes(),
    )))
}

fn auth_material(auth: Option<&AuthValue>) -> Option<AuthMaterial<'_>> {
    match auth? {
        AuthValue::Text(secret) => Some(AuthMaterial::Text(secret.expose_secret())),
        AuthValue::Headers(headers) => Some(AuthMaterial::Headers(plain_headers(headers))),
    }
}
fn exposed_headers(headers: &Headers) -> Option<BTreeMap<&str, &str>> {
    if headers.is_empty() {
        return None;
    }
    Some(plain_headers(headers))
}
fn plain_headers(headers: &Headers) -> BTreeMap<&str, &str> {
    headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.expose_secret()))
        .collect()
}
impl AuthMaterial<'_> {
    fn is_empty(&self) -> bool {
        match self {
            Self::Text(text) => text.is_empty(),
            Self::Headers(headers) => headers.is_empty(),
        }
    }
}

fn caller_identity(
    request: &ClientRequest<'_>,
    per_user: bool,
) -> Result<Option<Identity>, serde_json::Error> {
    if !per_user {
        return Ok(None);
    }
    request
        .caller
        .auth
        .map(|auth| {
            let encoded = SecretString::from(serde_json::to_string(auth)?);
            serde_json::from_str(encoded.expose_secret())
        })
        .transpose()
}

fn per_user_server(request: &ClientRequest<'_>) -> bool {
    let fields = &request.server.fields;
    request.server.requires_per_user_auth()
        || references_user_env(request.server)
        || fields.delegate_auth_to_upstream
        || matches!(
            fields.auth_type,
            Some(MCPAuth::Oauth2TokenExchange | MCPAuth::Oauth2IdJag)
        )
}
