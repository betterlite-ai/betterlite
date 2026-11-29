mod authorize;
mod callback;
mod connect;
pub mod ports;
mod register;
pub mod reply;
mod routes;
mod tests;
pub mod vendor_state;

use std::sync::Arc;

use axum::Json;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_mcp::gateway_authorize::contract::native_client_auth_contract;
use betterlite_mcp::gateway_authorize::reply::{FlowTokenSource, RenderConsentPage};
use betterlite_mcp::gateway_dcr::ports::{LookupConsentTeams, LookupServerReachability};
use betterlite_mcp::gateway_dcr::single_use::{ClaimBackend, SingleUseGuard};
use betterlite_mcp::oauth_resource::challenge::TOKEN_NO_CACHE_HEADERS;
use betterlite_mcp::oauth_state::SealCipher;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::servers::{ServerRegistry, SharedRegistry};
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json as WireJson;
use serde::Serialize;
use thiserror::Error;

use self::ports::{CredentialRead, RedirectTrust, SessionReader};
use crate::api::request_form::{FormError, ValidationBody};
use crate::failure_hook::ports::Clock;
use crate::mcp::oauth_routes::ports::{FlowError, OauthFlows};

pub const CALLBACK_PATH: &str = "/callback";
pub const AUTHORIZE_MCP_SESSION_PATH: &str = "/authorize/mcp-session";
pub const AUTHORIZE_PATH: &str = "/authorize";
pub const SERVER_AUTHORIZE_PATH: &str = "/{mcp_server_name}/authorize";
pub const REGISTER_PATH: &str = "/register";
pub const SERVER_REGISTER_PATH: &str = "/{mcp_server_name}/register";
pub const AUTHORIZE_FLOW_PATH: &str = "/authorize/flow";
pub const AUTHORIZE_COMPLETE_PATH: &str = "/authorize/complete";
pub const CLI_AUTH_PATH: &str = "/.well-known/litellm-cli-auth";

const BODY_TOO_LARGE: &str = "the request body is too large";

// clippy's type_complexity threshold rejects the nested OauthBrowser<...> spelled out in a handler signature
pub(crate) type BrowserState<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials> =
    State<Arc<OauthBrowser<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>>>;

pub struct OauthBrowser<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials> {
    pub registry: SharedRegistry,
    pub seal_cipher: Arc<dyn SealCipher + Send + Sync>,
    pub flows: Flows,
    pub cipher: DbCipher,
    pub tokens: Arc<dyn FlowTokenSource>,
    pub consent_page: Arc<dyn RenderConsentPage>,
    pub guard: SingleUseGuard<Guard>,
    pub consent_teams: Teams,
    pub reachability: Reach,
    pub sessions: Sessions,
    pub redirects: Redirects,
    pub credentials: Credentials,
    pub clock: Arc<dyn Clock>,
    pub trusted_network: TrustedNetworkSettings,
    pub token_exchange_available: bool,
    pub native_callbacks: Vec<String>,
    pub token_expiry_buffer_seconds: i64,
}

// name first, then id: the order LiteLLM's root endpoints use, unlike the cookie-auth routes
async fn find_server(
    registry: &SharedRegistry,
    lookup: Option<&str>,
    fallback: bool,
    client_ip: Option<&str>,
) -> Option<MCPServer> {
    let servers = registry.read().await;
    let found = lookup.and_then(|name| {
        servers
            .server_by_name(name, client_ip)
            .or_else(|| servers.server_by_id(name, client_ip))
            .cloned()
    });
    if found.is_some() || !fallback {
        return found;
    }
    single_oauth2_server(&servers, client_ip)
}

fn single_oauth2_server(servers: &ServerRegistry, client_ip: Option<&str>) -> Option<MCPServer> {
    let mut oauth2 = servers
        .filtered_registry(client_ip)
        .into_iter()
        .filter(|(_server_id, server)| server.fields.auth_type == Some(MCPAuth::Oauth2));
    let first = oauth2.next()?;
    if oauth2.next().is_some() {
        return None;
    }
    Some(first.1.clone())
}

async fn cli_auth_endpoint<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>(
    State(browser): BrowserState<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>,
    request: Request,
) -> Response
where
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
{
    let (parts, _body) = request.into_parts();
    let base_url = reply::request_context(&parts, &browser.trusted_network).base_url;
    let contract = native_client_auth_contract(&base_url, browser.token_exchange_available);
    let mut response = Json(contract).into_response();
    for (name, value) in TOKEN_NO_CACHE_HEADERS {
        reply::append_named(&mut response, name, value);
    }
    response
}

#[derive(Debug, Error)]
pub(crate) enum OauthBrowserError {
    #[error("required query parameters are missing")]
    MissingQuery { fields: Vec<&'static str> },
    #[error("the request form is missing a required field")]
    Form(ValidationBody),
    #[error("the request form could not be decoded")]
    FormRejected(#[source] FormError),
    #[error("the request body could not be decoded")]
    Body(#[source] RequestBodyError),
    #[error("the request body is too large")]
    BodyTooLarge,
    #[error("the field {field} has the wrong type")]
    WrongType {
        field: &'static str,
        expected: &'static str,
    },
    #[error("the OAuth flow failed")]
    Flow(#[source] Box<FlowError>),
    #[error("the request was rejected")]
    Rejected {
        status: StatusCode,
        detail: WireJson,
    },
}

impl IntoResponse for OauthBrowserError {
    fn into_response(self) -> Response {
        match self {
            Self::MissingQuery { fields } => missing_query_response(&fields),
            Self::Form(body) => (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response(),
            Self::FormRejected(error) => text_response(error.detail().to_owned()),
            Self::Body(error) => body_failure(&error),
            Self::BodyTooLarge => text_response(BODY_TOO_LARGE.to_owned()),
            Self::WrongType { field, expected } => {
                text_response(format!("the {field} field must be {expected}"))
            }
            Self::Flow(error) => {
                let FlowError { status, detail } = *error;
                (status, Json(Detail { detail })).into_response()
            }
            Self::Rejected { status, detail } => (status, Json(Detail { detail })).into_response(),
        }
    }
}

pub(crate) fn detail_object(error: &'static str, message: String) -> WireJson {
    let entries = [
        ("error".to_owned(), WireJson::Text(error.to_owned())),
        ("message".to_owned(), WireJson::Text(message)),
    ];
    WireJson::Object(entries.into_iter().collect())
}

fn text_response(message: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(Detail {
            detail: WireJson::Text(message),
        }),
    )
        .into_response()
}

fn missing_query_response(fields: &[&'static str]) -> Response {
    let detail: Vec<MissingField> = fields
        .iter()
        .map(|field| MissingField {
            kind: "missing",
            loc: ["query", field],
            msg: "Field required",
            input: NullInput,
        })
        .collect();
    (StatusCode::UNPROCESSABLE_ENTITY, Json(Detail { detail })).into_response()
}

// a body ProxyException carries message, type, param and code, and its status comes from the same facts
fn body_failure(error: &RequestBodyError) -> Response {
    let facts = error.facts();
    let body = ErrorResponse {
        error: ErrorObject {
            message: error.to_string(),
            error_type: WireField::Text(facts.error_type.to_owned()),
            param: WireField::Text(facts.param.to_owned()),
            code: WireField::Text(facts.code.to_owned()),
        },
    };
    let status = StatusCode::from_u16(facts.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(body)).into_response()
}

#[derive(Serialize)]
struct Detail<T> {
    detail: T,
}

#[derive(Serialize)]
struct MissingField {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: [&'static str; 2],
    msg: &'static str,
    input: NullInput,
}

#[derive(Serialize)]
struct NullInput;
