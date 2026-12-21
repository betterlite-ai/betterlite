mod authorize_route;
pub mod cookie_auth;
pub(crate) mod oauth2_gate;
pub mod ports;
pub(crate) mod register_route;
mod route_auth;
mod token_route;
pub mod wire;

mod tests;

use std::error::Error as StdError;
use std::fmt::Display;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_error::envelope::{DetailBody, ErrorObject, ErrorResponse, WireField};
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json as JsonValue;
use secrecy::SecretString;
use serde::Serialize;
use thiserror::Error;

use self::ports::{FlowError, OauthFlows, RequestParts, RouteAuth, SessionLookup};
use betterlite_server_base::error_body::denial_response;
use betterlite_server_base::request_form::{FormError, ValidationDetail};
use betterlite_server_guardrails::failure_hook::ports::Clock;

pub const AUTHORIZE_PATH: &str = "/v1/mcp/server/oauth/{server_id}/authorize";
pub const TOKEN_PATH: &str = "/v1/mcp/server/oauth/{server_id}/token";
pub const REGISTER_PATH: &str = "/v1/mcp/server/oauth/{server_id}/register";
// LiteLLM declares these routes with include_in_schema=False, so no OpenAPI document may list them.
pub const DOCUMENTED_IN_OPENAPI: bool = false;

pub(crate) const MAX_BODY_BYTES: usize = 0x0100_0000;
pub(crate) const BODY_TOO_LARGE: &str = "the request body is too large";
const MISSING_CLIENT_ID: &str = "No client_id available for this MCP server. Either configure the server with a client_id or supply one in the request.";

pub struct OauthRoutes<Flows, Auth, Sessions>
where
    Flows: OauthFlows,
    Auth: RouteAuth,
    Sessions: SessionLookup,
{
    pub flows: Flows,
    pub route_auth: Auth,
    pub sessions: Sessions,
    pub registry: SharedRegistry,
    pub master_key: Option<SecretString>,
    pub clock: Arc<dyn Clock>,
}

impl<Flows, Auth, Sessions> OauthRoutes<Flows, Auth, Sessions>
where
    Flows: OauthFlows + 'static,
    Auth: RouteAuth + 'static,
    Sessions: SessionLookup + 'static,
{
    pub fn router(self) -> Router {
        Router::new()
            .route(
                AUTHORIZE_PATH,
                get(authorize_route::authorize_endpoint::<Flows, Auth, Sessions>),
            )
            .route(
                TOKEN_PATH,
                post(token_route::token_endpoint::<Flows, Auth, Sessions>),
            )
            .route(
                REGISTER_PATH,
                post(register_route::register_endpoint::<Flows, Auth, Sessions>),
            )
            .with_state(Arc::new(self))
    }

    pub(crate) async fn lookup_server(
        &self,
        server_id: &str,
        auth: &UserAPIKeyAuth,
        request: &RequestParts,
    ) -> Result<MCPServer, OauthRouteError<Sessions::Error>> {
        self.sessions
            .lookup_temporary_server(
                server_id,
                auth,
                request.client_ip.as_deref(),
                &self.registry,
            )
            .await
            .map_err(OauthRouteError::Session)
    }
}

#[derive(Debug, Error)]
pub(crate) enum OauthRouteError<SessionFailure>
where
    SessionFailure: StdError + Send + Sync + 'static,
{
    #[error("the MCP server session could not be resolved")]
    Session(#[from] SessionFailure),
    #[error("the upstream OAuth flow failed")]
    Flow(#[source] Box<FlowError>),
    #[error("the request could not be authenticated")]
    Auth(#[source] Box<AuthFailure>),
    #[error("the anonymous principal could not be built")]
    Anonymous(#[source] AuthError),
    #[error("the request body could not be decoded")]
    Body(#[source] RequestBodyError),
    #[error("the request body is too large")]
    BodyTooLarge,
    #[error("the field {field} has the wrong type")]
    WrongType {
        field: &'static str,
        expected: &'static str,
    },
    #[error("the MCP server does not use OAuth")]
    NotOAuth2 { message: String },
    #[error("no client_id is available for this MCP server")]
    MissingClientId,
    #[error("the query parameter {field} is required")]
    MissingQuery { field: &'static str },
    #[error("the token form is invalid")]
    Form(DetailBody<Vec<ValidationDetail>>),
    #[error("the request form could not be decoded")]
    FormRejected(#[source] FormError),
    #[error("the request body could not be converted")]
    Json(#[source] serde_json::Error),
}

impl<SessionFailure> IntoResponse for OauthRouteError<SessionFailure>
where
    SessionFailure: IntoResponse + StdError + Send + Sync + 'static,
{
    fn into_response(self) -> Response {
        match self {
            Self::Session(error) => error.into_response(),
            Self::Flow(error) => (
                error.status,
                Json(Detail {
                    detail: error.detail,
                }),
            )
                .into_response(),
            Self::Auth(failure) => {
                denial_response(as_proxy_exception(failure.as_ref()).exception())
            }
            Self::Anonymous(error) => server_error(&error),
            Self::Body(error) => body_failure(&error),
            Self::BodyTooLarge => text_response(BODY_TOO_LARGE.to_owned()),
            Self::WrongType { field, expected } => {
                text_response(format!("the {field} field must be {expected}"))
            }
            Self::NotOAuth2 { message } => rejection_response("server_not_oauth2", message),
            Self::MissingClientId => {
                rejection_response("missing_client_id", MISSING_CLIENT_ID.to_owned())
            }
            Self::MissingQuery { field } => missing_query_response(&[field]),
            Self::Form(body) => (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response(),
            Self::FormRejected(error) => text_response(error.detail().to_owned()),
            Self::Json(error) => server_error(&error),
        }
    }
}

pub(crate) fn text_response(message: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(Detail {
            detail: JsonValue::Text(message),
        }),
    )
        .into_response()
}

fn rejection_response(error: &'static str, message: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(Detail {
            detail: RejectionDetail { error, message },
        }),
    )
        .into_response()
}

// FastAPI's query validation body, one entry per missing field
pub(crate) fn missing_query_response(fields: &[&'static str]) -> Response {
    let detail: Vec<MissingField> = fields
        .iter()
        .copied()
        .map(|field| MissingField {
            kind: "missing",
            loc: ["query", field],
            msg: "Field required",
            input: NullInput,
        })
        .collect();
    (StatusCode::UNPROCESSABLE_ENTITY, Json(Detail { detail })).into_response()
}

fn server_error<Source>(error: &Source) -> Response
where
    Source: Display,
{
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(Detail {
            detail: error.to_string(),
        }),
    )
        .into_response()
}

// a body ProxyException carries message, type, param and code, and its status comes from the same facts
#[must_use]
pub fn body_failure(error: &RequestBodyError) -> Response {
    let facts = error.facts();
    let body = ErrorResponse {
        error: ErrorObject {
            message: error.to_string(),
            error_type: WireField::Text(facts.error_type.to_owned()),
            param: WireField::Text(facts.param.to_owned()),
            code: WireField::Text(facts.code.to_owned()),
        },
    };
    let status = StatusCode::from_u16(facts.status).unwrap_or(StatusCode::BAD_REQUEST);
    (status, Json(body)).into_response()
}

#[derive(Serialize)]
pub(crate) struct Detail<T> {
    pub(crate) detail: T,
}

#[derive(Serialize)]
struct RejectionDetail {
    error: &'static str,
    message: String,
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
