use super::probes::Materialized;
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server::mcp::upstream_auth::Headers;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

type Flag = bool;
pub(super) type PlainHeaders = BTreeMap<String, String>;
pub(super) type Openapi = (Option<String>, Option<PlainHeaders>, Option<Credential>);
#[derive(Deserialize)]
pub(crate) struct Input {
    pub(super) server: MCPServer,
    pub(super) materialized: Option<Materialized>,
    pub(super) failure_status: Option<u16>,
    pub(super) headers: Vec<(String, SecretString)>,
    pub(super) header_name: String,
    pub(super) auth: Option<Principal>,
    pub(super) oauth2: Option<Headers>,
    pub(super) byok: Option<SecretString>,
    pub(super) per_server: ServerAuthHeaders,
    pub(super) selected: Option<SecretCredential>,
    pub(super) subject: Option<SecretString>,
    pub(super) scope: Option<Vec<MCPServer>>,
}
#[derive(Deserialize)]
pub(super) struct Principal {
    pub(super) api_key: Option<SecretString>,
}
#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum SecretCredential {
    Text(SecretString),
    Headers(Headers),
}
#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum Credential {
    Text(String),
    Headers(PlainHeaders),
}
#[derive(Serialize)]
pub(super) struct Output {
    pub(super) materialized: Option<PlainHeaders>,
    pub(super) failure: (Option<(u16, Option<String>)>, String),
    pub(super) strip: Flag,
    pub(super) admission: Flag,
    pub(super) explicit: Flag,
    pub(super) raw: Option<String>,
    pub(super) formatted: Option<String>,
    #[serde(flatten)]
    pub(super) forwarding: Forwarding,
    #[serde(flatten)]
    pub(super) tokens: Tokens,
    pub(super) retry: Flag,
    pub(super) consumes: Flag,
    pub(super) fanout: Flag,
    pub(super) stdio: Option<PlainHeaders>,
    pub(super) spec: Option<bool>,
}

pub(super) fn expose_headers(headers: Option<&Headers>) -> Option<PlainHeaders> {
    headers.map(|values| {
        values
            .iter()
            .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
            .collect()
    })
}

pub(super) fn wire_credential(value: Option<&AuthValue>) -> Option<Credential> {
    value.map(|credential| match credential {
        AuthValue::Text(text) => Credential::Text(text.expose_secret().to_owned()),
        AuthValue::Headers(headers) => Credential::Headers(
            headers
                .iter()
                .map(|(name, secret)| (name.clone(), secret.expose_secret().to_owned()))
                .collect(),
        ),
    })
}

#[derive(Serialize)]
pub(super) struct Forwarding {
    pub(super) client: Option<PlainHeaders>,
    pub(super) popped: (Option<String>, Option<PlainHeaders>),
    pub(super) openapi: Openapi,
    pub(super) selected: (Openapi, Option<String>),
}

#[derive(Serialize)]
pub(super) struct Tokens {
    pub(super) bearer: Option<String>,
    pub(super) subject: Option<String>,
    pub(super) obo: Option<String>,
}
