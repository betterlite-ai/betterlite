pub(super) mod executor;
pub(super) mod projection;
mod provider;
mod reply;
mod routing;
mod sdk;
pub(crate) mod tests;

use std::collections::BTreeMap;

use aws_lc_rs::signature::RsaKeyPair;
use axum::http::{Method, Uri, header::ALLOW, request::Parts};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::route_match::templates::check_route_access;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::vertex_credential_sources::credential_source::{
    CredentialSource, decode_vertex_credentials,
};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::{DecodedJson, RequestBodyError};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_server_base::request_body::decode_request_body;
use rustls::pki_types::{PrivatePkcs8KeyDer, pem::PemObject as _};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;

use self::executor::Action;
use super::anthropic_messages_routes::errors::blocked::decision_json;
use super::vector_file_routes::{self, failure::detail_response};
use super::vector_management_read::query::QueryError;
use super::vector_search_routes::{Routes, registry::Stores, search_id};
use crate::app::inference::vector_files::mount::state::FILE_PATHS;
use crate::mcp::oauth_routes::body_failure;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operation<'path> {
    Retrieve(&'path str),
    List,
    Update(&'path str),
    Delete(&'path str),
}

impl<'path> Operation<'path> {
    // Match after decoding, since search shares the wildcard and accepts slashes inside its id.
    pub(crate) fn resolve(path: &'path str, method: &str) -> Option<Self> {
        let route = path.strip_prefix("/v1").unwrap_or(path);
        if route == "/vector_stores" {
            return (method == "GET").then_some(Self::List);
        }
        let id = route.strip_prefix("/vector_stores/")?;
        if id.is_empty() || id.contains('/') {
            return None;
        }
        match method {
            "GET" => Some(Self::Retrieve(id)),
            "POST" => Some(Self::Update(id)),
            "DELETE" => Some(Self::Delete(id)),
            _ => None,
        }
    }

    async fn data(
        self,
        stores: &Stores,
        key: &UserAPIKeyAuth,
        parts: &Parts,
        body: &[u8],
    ) -> Result<(Action, Object), Box<Response>> {
        let (id, route, mut data) = match self {
            Self::List => {
                return list(&parts.uri)
                    .map(|data| (Action::List, data))
                    .map_err(|error| Box::new(error.into_response()));
            }
            Self::Retrieve(id) => (id, Action::Retrieve, Object::new()),
            Self::Delete(id) => (id, Action::Delete, Object::new()),
            Self::Update(id) => {
                let data = update(body).map_err(|error| Box::new(body_failure(&error)))?;
                if let Some(field) = ACCOUNT_FIELDS
                    .into_iter()
                    .find(|field| data.contains_key(*field))
                {
                    return Err(Box::new(reserved_account(field)));
                }
                validate_destination(&data)?;
                (id, Action::Update, data)
            }
        };
        // A body id (even null) selects the SDK target, while the path still selects the access check.
        data.entry("vector_store_id")
            .or_insert_with(|| JsonValue::from(id));
        stores.overlay(&mut data, id, Some(key)).await?;
        Ok((route, data))
    }
}

fn update(body: &[u8]) -> Result<Object, RequestBodyError> {
    match decode_request_body(body, &ApiLimits::default())? {
        DecodedJson::Parsed { body: fields, .. } => Ok(fields.into_iter().collect()),
        DecodedJson::Unreadable(_) => Err(RequestBodyError::InvalidJson),
    }
}

fn list(uri: &Uri) -> Result<Object, QueryError> {
    let mut fields: BTreeMap<_, _> =
        form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let mut data = Object::new();
    for cursor in ["after", "before"] {
        if let Some(value) = fields.remove(cursor) {
            data.insert(cursor.to_owned(), JsonValue::String(value));
        }
    }
    let limit = fields
        .get("limit")
        .map_or(Ok(20_i64), |raw| raw.trim().parse())
        .map_err(|source| QueryError::NotAnInteger {
            name: "limit",
            source,
        })?;
    let order = fields.remove("order").unwrap_or_else(|| "desc".to_owned());
    data.insert("limit".to_owned(), JsonValue::from(limit));
    data.insert("order".to_owned(), JsonValue::String(order));
    Ok(data)
}

pub(super) struct Call<'request> {
    pub(super) state: &'request Routes,
    pub(super) stores: &'request Stores,
    pub(super) key: &'request UserAPIKeyAuth,
    pub(super) request: &'request Parts,
}

pub(crate) const ACCOUNT_FIELDS: [&str; 2] = ["vertex_credentials", "vertex_ai_credentials"];

pub(crate) fn reserved_account(field: &str) -> Response {
    detail_response(
        400,
        &format!("{field} is reserved for server configuration"),
    )
}

pub(super) fn validate_destination(data: &Object) -> Result<(), Box<Response>> {
    // Validate both caller credentials before the trusted store overlay can hide either one.
    if let Some(field) = ["api_base", "base_url", "extra_headers", "mock_response"]
        .into_iter()
        .chain(["vertex_project", "vertex_ai_project"])
        .chain(["vertex_location", "vertex_ai_location"])
        .find(|field| data.contains_key(*field))
        .or_else(|| {
            ACCOUNT_FIELDS.into_iter().find(|field| {
                data.get(*field)
                    .is_some_and(|value| !valid_account(&decision_json(value)))
            })
        })
    {
        return Err(Box::new(reserved_account(field)));
    }
    Ok(())
}

// The general loader also accepts untagged accounts and discards URL fields.
#[derive(Deserialize)]
struct CallerAccount {
    #[serde(rename = "type")]
    kind: String,
    private_key: SecretString,
    #[serde(flatten)]
    fields: BTreeMap<String, String>,
}

pub(crate) fn valid_account(value: &Json) -> bool {
    match value {
        Json::Text(text) => inline_account(text.as_bytes()),
        Json::Object(fields) => {
            serde_json::to_vec(fields).is_ok_and(|bytes| inline_account(&bytes))
        }
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) => false,
    }
}

#[must_use]
pub fn inline_account(bytes: &[u8]) -> bool {
    let Ok(CredentialSource::ServiceAccount(account)) = decode_vertex_credentials(bytes) else {
        return false;
    };
    let Ok(caller) = serde_json::from_slice::<CallerAccount>(bytes) else {
        return false;
    };
    let pem = caller.private_key.expose_secret().as_bytes();
    let Ok(key) = PrivatePkcs8KeyDer::from_pem_slice(pem) else {
        return false;
    };
    caller.kind == "service_account"
        && !account.client_email.trim().is_empty()
        && caller
            .fields
            .iter()
            .all(|(name, text)| google_field(name, text))
        && RsaKeyPair::from_pkcs8(key.secret_pkcs8_der()).is_ok()
}

fn google_field(name: &str, value: &str) -> bool {
    match name {
        "client_email" | "client_id" | "project_id" | "private_key_id" => true,
        "universe_domain" => value == "googleapis.com",
        "token_uri" => value == "https://oauth2.googleapis.com/token",
        "auth_uri" => value == "https://accounts.google.com/o/oauth2/auth",
        "auth_provider_x509_cert_url" => value == "https://www.googleapis.com/oauth2/v1/certs",
        "client_x509_cert_url" => {
            value.starts_with("https://www.googleapis.com/robot/v1/metadata/x509/")
        }
        _ => false,
    }
}

// The shared wildcard must report a method mismatch before route admission or authentication.
pub(crate) fn search_method_error(path: &str, method: &Method) -> Option<Response> {
    // LiteLLM mounts the POST-only search route ahead of the file routes, so it answers every method the file retrieve and delete don't take
    let allow = if search_id(path).is_some() {
        let item = [
            vector_file_routes::RETRIEVE_PATH,
            vector_file_routes::V1_RETRIEVE_PATH,
        ];
        let file_method = [Method::GET, Method::DELETE].contains(method);
        if method == Method::POST || (file_method && check_route_access(path, &item)) {
            return None;
        }
        "POST"
    } else if method == Method::HEAD && check_route_access(path, &FILE_PATHS) {
        // FastAPI routes take no HEAD, and the first file route on a path is the create on a list path and the read elsewhere
        let lists = [
            vector_file_routes::LIST_PATH,
            vector_file_routes::V1_LIST_PATH,
        ];
        if check_route_access(path, &lists) {
            "POST"
        } else {
            "GET"
        }
    } else {
        return None;
    };
    let response = detail_response(405, "Method Not Allowed");
    Some(([(ALLOW, allow)], response).into_response())
}
