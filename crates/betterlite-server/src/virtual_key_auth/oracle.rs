#[path = "oracle/error.rs"]
pub mod error;

use self::error::Error;
use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::virtual_key_auth::Denied;
use crate::virtual_key_auth::authorize;
use crate::virtual_key_auth::websocket::{self, SocketAnswer, SocketRequest};

pub(super) fn config(source: &str) -> Result<Config, Error> {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .map_err(|source| Error::Config(Box::new(source)))
}

pub(super) fn state(config: Config) -> Result<Arc<ServerState>, Error> {
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1))
        .map_err(|source| Error::Setup(Box::new(source)))?;
    let shared = Arc::new(
        shared(
            Arc::clone(&executor.bundled_catalog),
            executor.client.clone(),
            BTreeMap::new(),
        )
        .map_err(|source| Error::Shared(Box::new(source)))?,
    );
    Ok(Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        shared,
    )))
}

pub(super) fn state_yaml(source: &str, has_database: bool) -> Result<Arc<ServerState>, Error> {
    let mut state = state(config(source)?)?;
    if has_database {
        let Some(slot) = Arc::get_mut(&mut state) else {
            return Err(Error::SharedState);
        };
        slot.auth_key_validation.has_database = true;
        *slot
            .master_database_auth
            .resolver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(OracleUnknownKey));
    }
    Ok(state)
}

pub(super) fn header_map(headers: &[(&str, &str)]) -> Result<HeaderMap, Error> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(Error::HeaderName)?;
        let value = HeaderValue::from_str(value).map_err(Error::HeaderValue)?;
        map.insert(name, value);
    }
    Ok(map)
}

pub(super) fn request(
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Result<Request<Body>, Error> {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder
        .body(Body::from(body.to_owned()))
        .map_err(Error::Request)
}

pub(super) async fn authorized(
    state: &Arc<ServerState>,
    master_key: Option<SecretString>,
    request: Request<Body>,
) -> Result<Request<Body>, Denied> {
    let mut request = request;
    request.extensions_mut().insert(Arc::clone(state));
    Box::pin(authorize(
        Arc::clone(state),
        master_key,
        request,
        crate::auth::failures::stage_failure_response,
    ))
    .await
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ObserveInput {
    pub mode: String,
    #[serde(default)]
    pub master_key: Option<String>,
    #[serde(default)]
    pub allow_user_auth: Option<bool>,
    #[serde(default)]
    pub metrics_required: Option<bool>,
    #[serde(default)]
    pub has_database: Option<bool>,
    #[serde(default)]
    pub litellm_key_header_name: Option<String>,
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Observed {
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close: Option<u16>,
}

#[must_use]
pub async fn observe(input: ObserveInput) -> Result<Observed, Error> {
    let source = generated_config(&input);
    let state = state_yaml(&source, input.has_database.unwrap_or(false))?;
    let headers = header_map(
        &input
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect::<Vec<(&str, &str)>>(),
    )?;
    let master = input.master_key.as_deref().map(SecretString::from);
    let observed = if input.mode == "websocket" {
        observe_websocket(&input, state, master, &headers).await
    } else {
        observe_http(&input, state, master).await
    };
    Ok(observed)
}

fn generated_config(input: &ObserveInput) -> String {
    let allow = input.allow_user_auth.unwrap_or(false);
    let metrics = input.metrics_required.unwrap_or(false);
    let key_header = input
        .litellm_key_header_name
        .as_ref()
        .map_or_else(String::new, |name| {
            format!("  litellm_key_header_name: {name}\n")
        });
    match &input.master_key {
        Some(key) => format!(
            "general_settings:\n  master_key: {key}\n  allow_user_auth: {allow}\n{key_header}litellm_settings:\n  require_auth_for_metrics_endpoint: {metrics}\n"
        ),
        None => format!(
            "general_settings:\n  allow_user_auth: {allow}\n{key_header}litellm_settings:\n  require_auth_for_metrics_endpoint: {metrics}\n"
        ),
    }
}

struct OracleUnknownKey;

#[async_trait::async_trait]
impl MasterKeyResolver for OracleUnknownKey {
    async fn resolve(&self, _hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        Err(AuthFailure::Http {
            detail: "Authentication Error, Invalid proxy server token passed.".to_owned(),
            param: None,
            status_code: 401,
            invalid_virtual_key: false,
        })
    }
}

async fn observe_websocket(
    input: &ObserveInput,
    state: Arc<ServerState>,
    master: Option<SecretString>,
    headers: &HeaderMap,
) -> Observed {
    let socket = SocketRequest {
        headers,
        query: None,
        scope_path: Some(input.path.as_str()),
        root_path: None,
        app_root_path: None,
        body: format!(
            "{{\"model\": \"{}\"}}",
            input.model.as_deref().unwrap_or_default()
        )
        .into_bytes(),
    };
    match Box::pin(websocket::authenticate(state, master, socket)).await {
        SocketAnswer::Authenticated(_) => Observed {
            outcome: "allowed".to_owned(),
            status: None,
            close: None,
        },
        SocketAnswer::Denied(denied) => {
            let close = denied.close_code.or(match &denied.exception {
                websocket::SocketException::WebSocket { code } => Some(*code),
                websocket::SocketException::Http { .. } => None,
            });
            let status = match &denied.exception {
                websocket::SocketException::Http { status, .. } => Some(*status),
                websocket::SocketException::WebSocket { .. } => None,
            };
            Observed {
                outcome: "denied".to_owned(),
                status,
                close,
            }
        }
    }
}

async fn observe_http(
    input: &ObserveInput,
    state: Arc<ServerState>,
    master: Option<SecretString>,
) -> Observed {
    let method = if input.method.is_empty() {
        "GET"
    } else {
        input.method.as_str()
    };
    let path = if input.path.is_empty() {
        "/"
    } else {
        input.path.as_str()
    };
    let request = request(
        method,
        path,
        &input
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect::<Vec<(&str, &str)>>(),
        &input.body,
    );
    let Ok(request) = request else {
        return Observed {
            outcome: "denied".to_owned(),
            status: Some(400),
            close: None,
        };
    };
    match Box::pin(authorized(&state, master, request)).await {
        Ok(_) => Observed {
            outcome: "allowed".to_owned(),
            status: None,
            close: None,
        },
        Err(denied) => Observed {
            outcome: "denied".to_owned(),
            status: Some(denied.response.status().as_u16()),
            close: None,
        },
    }
}
