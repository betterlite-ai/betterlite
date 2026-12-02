mod tests;

use std::convert::Infallible;
use std::fmt::Display;
use std::future::ready;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, FromRequestParts, OriginalUri};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, Uri};
use betterlite_auth::budget_primitives::carried::carried_metadata;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_intake::error::RequestIntakeError;
use betterlite_core::api::request_intake::input::{
    IntakePrincipal, RequestFacts, RequestIntakeInput, RequestIntakeResult,
};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use indexmap::IndexMap;
use secrecy::SecretString;
use url::form_urlencoded;

use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;

const METHOD: &str = "POST";
// keys intake adds for the call itself: none of them belongs in the provider request body
const CLIENT_MOCK_KEYS: [&str; 2] = ["mock_response", "mock_tool_calls"];
// the intake-added root keys that do belong on the provider call
const PROVIDER_FACING_KEYS: [&str; 4] = ["api_version", "ttl", "drop_params", "extra_headers"];

// everything the handler needs off the request before the body is decoded
pub(crate) struct IntakeCaller {
    pub(crate) server: Option<Arc<ServerState>>,
    pub(crate) auth: Option<AuthContext>,
    pub(crate) uri: Uri,
    pub(crate) headers: HeaderMap,
    pub(crate) host: Option<String>,
    pub(crate) client_host: Option<String>,
}

impl<S> FromRequestParts<S> for IntakeCaller
where
    S: Send + Sync,
{
    type Rejection = Infallible;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        let uri = parts
            .extensions
            .get::<OriginalUri>()
            .map_or_else(|| parts.uri.clone(), |original| original.0.clone());
        let host = parts
            .headers
            .get("host")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        ready(Ok(Self {
            server: parts.extensions.get::<Arc<ServerState>>().cloned(),
            auth: parts.extensions.get::<AuthContext>().cloned(),
            uri,
            headers: parts.headers.clone(),
            host,
            client_host: parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(address)| address.ip().to_string()),
        }))
    }
}

pub(crate) struct IntakeOutcome {
    pub(crate) request: ChatRequest,
    pub(crate) result: RequestIntakeResult,
}

#[derive(Debug)]
pub(crate) struct IntakeFailure {
    pub(crate) status: StatusCode,
    pub(crate) error_type: &'static str,
    pub(crate) param: Option<String>,
    pub(crate) message: String,
}

impl IntakeFailure {
    fn from_intake(error: &RequestIntakeError) -> Self {
        let facts = error.facts();
        Self {
            status: StatusCode::from_u16(facts.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            error_type: facts.error_type,
            param: facts.param,
            message: error.to_string(),
        }
    }

    fn error<E>(status: StatusCode, error_type: &'static str, error: &E) -> Self
    where
        E: Display + ?Sized,
    {
        Self {
            status,
            error_type,
            param: None,
            message: error.to_string(),
        }
    }
}

pub(crate) fn run(
    server: &ServerState,
    caller: &IntakeCaller,
    original: &ChatRequest,
    body: &[u8],
) -> Result<IntakeOutcome, IntakeFailure> {
    let key = caller
        .auth
        .as_ref()
        .and_then(|auth| auth.principal.source_key.0.as_ref());
    let input = RequestIntakeInput {
        data: decode_body(body)?,
        request: request_facts(caller),
        principal: intake_principal(key)?,
        // the proxy passes the installed LiteLLM version; betterlite has no such string to report
        version: None,
        carried_budget: carried_budget(key)?,
    };
    let result = server
        .request_intake
        .run(input)
        .map_err(|error| IntakeFailure::from_intake(&error))?;
    Ok(IntakeOutcome {
        request: replay(&result, original)?,
        result,
    })
}

fn decode_body(body: &[u8]) -> Result<RequestData, IntakeFailure> {
    // LiteLLM's body reader treats an empty body as {}
    if body.is_empty() {
        return Ok(RequestData::new());
    }
    serde_json::from_slice::<RequestData>(body).map_err(|error| {
        IntakeFailure::error(StatusCode::BAD_REQUEST, "invalid_request_error", &error)
    })
}

fn request_facts(caller: &IntakeCaller) -> RequestFacts {
    let mut headers = IndexMap::new();
    for (name, value) in caller_headers(&caller.headers) {
        headers.insert(name, value);
    }
    RequestFacts {
        method: METHOD.to_owned(),
        url: request_url(caller),
        route: caller.uri.path().to_owned(),
        query: query_pairs(&caller.uri),
        query_unavailable: false,
        headers,
        client_host: caller.client_host.clone(),
        // intake keeps the arrival time on the result for the record; no state stamp exists on this edge
        received_at: None,
        parent_span: None,
    }
}

fn caller_headers(headers: &HeaderMap) -> impl Iterator<Item = (String, String)> + '_ {
    // Starlette decodes headers with lowercase names, which is what the callable tests for
    headers.iter().filter_map(|(name, value)| {
        Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
    })
}

fn request_url(caller: &IntakeCaller) -> String {
    let host = caller.host.as_deref().unwrap_or("localhost");
    let path = caller
        .uri
        .path_and_query()
        .map_or_else(|| caller.uri.path().to_owned(), ToString::to_string);
    format!("http://{host}{path}")
}

fn query_pairs(uri: &Uri) -> Vec<(String, String)> {
    uri.query()
        .map(|query| {
            form_urlencoded::parse(query.as_bytes())
                .map(|(name, value)| (name.into_owned(), value.into_owned()))
                .collect()
        })
        .unwrap_or_default()
}

fn intake_principal(key: Option<&UserAPIKeyAuth>) -> Result<IntakePrincipal, IntakeFailure> {
    let Some(key) = key else {
        return Ok(IntakePrincipal::default());
    };
    let encoded = serde_json::to_vec(key).map_err(|error| {
        IntakeFailure::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_server_error",
            &error,
        )
    })?;
    let mut principal = serde_json::from_slice::<IntakePrincipal>(&encoded).map_err(|error| {
        IntakeFailure::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_server_error",
            &error,
        )
    })?;
    // the authentication path already proved this key through the virtual-key record
    principal.via_virtual_key = true;
    Ok(principal)
}

fn carried_budget(key: Option<&UserAPIKeyAuth>) -> Result<IndexMap<String, Json>, IntakeFailure> {
    let Some(key) = key else {
        return Ok(IndexMap::new());
    };
    let mut budget = IndexMap::new();
    let carried = carried_metadata(key).map_err(|error| {
        IntakeFailure::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_server_error",
            &error,
        )
    })?;
    for (name, raw) in carried {
        let value = serde_json::from_str::<Json>(raw.get()).map_err(|error| {
            IntakeFailure::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_server_error",
                &error,
            )
        })?;
        budget.insert(name, value);
    }
    Ok(budget)
}

fn replay(
    result: &RequestIntakeResult,
    original: &ChatRequest,
) -> Result<ChatRequest, IntakeFailure> {
    let encoded = Bytes::from(serde_json::to_vec(&result.data).map_err(|error| {
        IntakeFailure::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_server_error",
            &error,
        )
    })?);
    let mut request = ChatRequest::parse(&encoded).map_err(|error| {
        IntakeFailure::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_server_error",
            &error,
        )
    })?;
    // the client's own unmodelled parameters stay; intake-added call controls do not become body fields
    request.passthrough.retain(|name, _| {
        original.passthrough.contains_key(name) || PROVIDER_FACING_KEYS.contains(&name.as_str())
    });
    // a body-level mock control only survives when the authenticated key allows client mocks
    if !result.data.contains_key(CLIENT_MOCK_KEYS[0]) {
        request.passthrough.shift_remove(CLIENT_MOCK_KEYS[0]);
    }
    if !result.data.contains_key(CLIENT_MOCK_KEYS[1]) {
        request.passthrough.shift_remove(CLIENT_MOCK_KEYS[1]);
    }
    Ok(request)
}

// the lifted x-api-key replaces the configured credential, and header timeouts replace the deployment's
pub(crate) fn apply_edge_overrides(
    mut deployment: ChatDeployment,
    result: &RequestIntakeResult,
) -> ChatDeployment {
    if let Some(Json::Text(key)) = result.data.get("api_key") {
        deployment.api_key = Some(SecretString::from(key.clone()));
        deployment.authorization = None;
    }
    if let Some(organization) = &result.backend.organization {
        deployment.organization = Some(organization.clone());
    }
    if let Some(seconds) = result.backend.timeout {
        if let Ok(timeout) = Duration::try_from_secs_f64(seconds) {
            deployment.timeout = timeout;
            deployment.timeout_seconds = seconds;
        }
    }
    deployment
}
