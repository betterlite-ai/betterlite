use axum::body::Body;
use axum::http::{HeaderValue, Response, StatusCode, header};
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::toolset_scope::ToolsetScopeError;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use serde::Serialize;

use super::shared::{apply_headers, header_map};
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::transport_checks::gates::proxy_error_to_http;

mod tests;

const FORBIDDEN_DETAIL: &str = "mcp-session-id is bound to a different caller.";
const TOO_MANY_DETAIL: &str = "Too many active MCP sessions for this caller.";

// handle_streamable_http_mcp's except clauses, in the order LiteLLM catches them
pub enum Failure {
    Http(McpHttpError),
    UpstreamAuth(UpstreamAuthError),
    Proxy {
        code: Option<String>,
        message: String,
        headers: Vec<(String, String)>,
    },
    Other(String),
}

// MCPUpstreamAuthError becomes an HTTPException, a ProxyException keeps its code, anything else answers 500
pub fn failure_result(
    failure: Failure,
    base_url: &str,
    original_path: Option<&str>,
    rewritten_path: &str,
) -> Result<Response<Body>, McpHttpError> {
    match failure {
        Failure::Http(error) => Err(error),
        Failure::UpstreamAuth(error) => {
            let request_path = original_path
                .filter(|path| !path.is_empty())
                .unwrap_or(rewritten_path);
            let exception = error.to_http_exception(Some(base_url), Some(request_path));
            let headers = exception.headers.into_iter().collect();
            Err(McpHttpError {
                status: exception.status_code,
                detail: JsonValue::String(exception.detail),
                headers,
            })
        }
        Failure::Proxy {
            code,
            message,
            headers,
        } => Err(proxy_error_to_http(
            code.as_deref(),
            &message,
            &header_map(&headers),
        )),
        Failure::Other(message) => {
            tracing::error!("Error handling MCP request: {message}");
            Ok(generic_failure_response(&message))
        }
    }
}

#[must_use]
pub fn toolset_failure(error: ToolsetScopeError) -> Failure {
    match error {
        ToolsetScopeError::Forbidden(detail) => Failure::Http(McpHttpError {
            status: 403,
            detail: JsonValue::String(detail),
            headers: Vec::new(),
        }),
        ToolsetScopeError::Port(detail) => Failure::Other(detail),
    }
}

// B8591's HTTPException handler: {"detail": ...} with the exception's own status and headers
#[must_use]
pub fn http_exception_response(error: &McpHttpError) -> Response<Body> {
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = DetailBody {
        detail: &error.detail,
    };
    let mut response = json_response(status, &body);
    apply_headers(&mut response, &error.headers);
    response
}

// the version refusal is a JSONResponse built before any send wrapper, so its body is the error object
#[must_use]
pub fn version_refusal_response(error: &McpHttpError) -> Response<Body> {
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = &error.detail;
    json_response(status, body)
}

// the two session refusals LiteLLM answers with a JSONResponse
#[derive(Clone, Copy)]
pub enum SessionRefusal {
    ForeignOwner,
    OverCap,
}

#[must_use]
pub fn session_refusal_response(refusal: SessionRefusal) -> Response<Body> {
    match refusal {
        SessionRefusal::ForeignOwner => json_response(
            StatusCode::FORBIDDEN,
            &ErrorBody {
                error: "Forbidden",
                details: FORBIDDEN_DETAIL,
            },
        ),
        SessionRefusal::OverCap => json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &ErrorBody {
                error: "Too Many Requests",
                details: TOO_MANY_DETAIL,
            },
        ),
    }
}

fn generic_failure_response(message: &str) -> Response<Body> {
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        &ErrorBody {
            error: "MCP request failed",
            details: message,
        },
    )
}

fn json_response<Value>(status: StatusCode, value: &Value) -> Response<Body>
where
    Value: Serialize + ?Sized,
{
    let payload = serde_json::to_string(value).unwrap_or_default();
    let mut response = Response::new(Body::from(payload));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

#[derive(Serialize)]
struct DetailBody<'detail> {
    detail: &'detail JsonValue,
}

#[derive(Serialize)]
struct ErrorBody<'details> {
    error: &'static str,
    details: &'details str,
}
