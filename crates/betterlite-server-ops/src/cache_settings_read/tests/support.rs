#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::body::to_bytes;
use axum::http::Request;
use axum::http::StatusCode;
use betterlite_auth::auth_identity::records::SourceKey;
use betterlite_auth::auth_identity::records::{CredentialRef, NetworkContext, Principal};
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::auth_identity::roles::PrincipalType;
use betterlite_auth::auth_identity::roles::Role;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings};
use secrecy::SecretString;
use serde_json::{Map, Value};
use tokio::runtime::Builder;
use tokio::sync::Mutex as AsyncMutex;
use tower::ServiceExt as _;

use betterlite_server_base::auth_context::AuthContext;

use super::overlay::overlay_environment;
use super::stored::CacheConfigStore;

pub(crate) fn parse(text: &str) -> Value {
    serde_json::from_str(text).expect("valid JSON fixture")
}

pub(crate) fn obj(text: &str) -> Map<String, Value> {
    parse(text).as_object().expect("object fixture").clone()
}

pub(crate) fn environment(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

pub(crate) fn secrets(entries: &[(&str, &str)]) -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment(entries))),
    }
}

// the overlay a sync test reads, run on a runtime of its own since get_secret's read is async
pub(crate) fn overlaid(
    stored: &Map<String, Value>,
    entries: &[(&str, &str)],
) -> Map<String, Value> {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a test runtime");
    runtime
        .block_on(overlay_environment(stored, &secrets(entries)))
        .expect("an environment-only read")
}

pub(crate) fn cipher_settings(key: Option<&str>) -> CipherSettings {
    CipherSettings {
        signing_key: key.map(SecretString::from),
        algorithm: Algorithm::XSalsa20Poly1305,
    }
}

pub(crate) enum StoreReply {
    Settings(Value),
    Missing,
    Failing,
}

pub(crate) struct FakeCacheConfigStore {
    reply: StoreReply,
}

impl FakeCacheConfigStore {
    pub(crate) fn new(reply: StoreReply) -> Self {
        Self { reply }
    }
}

#[async_trait]
impl CacheConfigStore for FakeCacheConfigStore {
    async fn stored_cache_settings(&self) -> Result<Option<Value>, TableError> {
        match &self.reply {
            StoreReply::Settings(raw) => Ok(Some(raw.clone())),
            StoreReply::Missing => Ok(None),
            StoreReply::Failing => Err(TableError::MissingRow),
        }
    }
}

pub(crate) fn caller(subject: &str, roles: Vec<Role>) -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::ServiceAccount,
            subject: subject.to_owned(),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles,
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey::default(),
        },
    }
}

pub(crate) async fn get(application: Router, auth: Option<AuthContext>) -> (StatusCode, String) {
    let mut request = Request::get("/cache/settings")
        .body(Body::empty())
        .expect("a GET request");
    if let Some(context) = auth {
        request.extensions_mut().insert(context);
    }
    let response = application
        .oneshot(request)
        .await
        .expect("the route answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body is readable");
    (
        status,
        String::from_utf8(bytes.to_vec()).expect("the body is UTF-8"),
    )
}
