use std::sync::Arc;

use axum::extract::{FromRequest as _, Request, State, rejection::JsonRejection};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Extension, Json, Router};
use betterlite_auth::auth_admission::destinations::safe_headers;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::mcp_env_values::StdioPolicy;
use betterlite_error::envelope::DetailBody;
use betterlite_mcp::mcp_preview::PreviewRequest;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::request_headers::raw_headers::RawHeaders;
use betterlite_mcp::server_payload::request::NewMCPServerRequest;
use betterlite_prompts::arguments::json::Json as Input;
use betterlite_server_base::auth_context::AuthContext;
use secrecy::SecretString;

use self::reply::{Detail, denied, validation_response};
use self::runner::{Operation, Runner};
use crate::mcp::preview_staging::openapi::{SpecLoader, preview_openapi_tools};
use crate::mcp::preview_staging::stage_server_test;

mod reply;
pub mod runner;
mod tests;

pub struct PreviewState<Run, Specs> {
    pub registry: SharedRegistry,
    pub runner: Arc<Run>,
    pub specs: Arc<Specs>,
    pub stdio: StdioPolicy,
}

pub fn router<Run, Specs>(initial: PreviewState<Run, Specs>) -> Router
where
    Run: Runner,
    Specs: SpecLoader,
{
    Router::new()
        .route(
            "/mcp-rest/test/connection",
            post(
                async |State(state): State<Arc<PreviewState<Run, Specs>>>,
                       Extension(auth): Extension<AuthContext>,
                       request: Request| {
                    dispatch(state.as_ref(), &auth, request, Operation::Connection).await
                },
            ),
        )
        .route(
            "/mcp-rest/test/tools/list",
            post(
                async |State(state): State<Arc<PreviewState<Run, Specs>>>,
                       Extension(auth): Extension<AuthContext>,
                       request: Request| {
                    dispatch(state.as_ref(), &auth, request, Operation::Tools).await
                },
            ),
        )
        .with_state(Arc::new(initial))
}

async fn dispatch<Run, Specs>(
    state: &PreviewState<Run, Specs>,
    auth: &AuthContext,
    request: Request,
    operation: Operation,
) -> Response
where
    Run: Runner,
    Specs: SpecLoader,
{
    if !auth
        .principal
        .source_key
        .0
        .as_ref()
        .is_some_and(auth_is_proxy_admin)
    {
        return denied(operation);
    }
    let staged = match prepare(state, request).await {
        Ok(staged) => staged,
        Err(response) => return *response,
    };
    if operation == Operation::Tools
        && let Some(path) = staged
            .server
            .spec_path
            .as_deref()
            .filter(|path| !path.is_empty())
    {
        return Json(preview_openapi_tools(path, state.specs.as_ref()).await).into_response();
    }
    match state.runner.run(staged, operation).await {
        Ok(result) => Json(result).into_response(),
        Err(_cancelled) => StatusCode::REQUEST_TIMEOUT.into_response(),
    }
}

async fn prepare<Run, Specs>(
    state: &PreviewState<Run, Specs>,
    request: Request,
) -> Result<PreviewRequest, Box<Response>>
where
    Run: Runner,
    Specs: SpecLoader,
{
    let headers = request_headers(request.headers())?;
    let raw_headers = safe_headers(Some(request.headers()))
        .into_iter()
        .map(|(name, value)| (name, SecretString::from(value)))
        .collect();
    let Json(input) = Json::<Input>::from_request(request, &())
        .await
        .map_err(JsonRejection::into_response)
        .map_err(Box::new)?;
    let payload = NewMCPServerRequest::from_value(&input, &state.stdio)
        .map_err(|error| Box::new(validation_response(error, input)))?;
    let staged = {
        let registry = state.registry.read().await;
        stage_server_test(payload, &headers, &registry).map_err(|error| {
            tracing::error!("Could not stage MCP preview: {error}");
            Box::new(StatusCode::INTERNAL_SERVER_ERROR.into_response())
        })?
    };
    Ok(PreviewRequest {
        server: staged.request,
        mcp_auth_header: staged.mcp_auth_header,
        oauth2_headers: staged.oauth2_headers.unwrap_or_default(),
        raw_headers,
    })
}

fn request_headers(headers: &HeaderMap) -> Result<RawHeaders, Box<Response>> {
    let pairs: Vec<_> = headers
        .iter()
        .map(|(name, value)| (name.as_str().as_bytes(), value.as_bytes()))
        .collect();
    RawHeaders::from_pairs(&pairs).map_err(|error| {
        Box::new(
            (
                StatusCode::BAD_REQUEST,
                Json(DetailBody {
                    detail: Detail {
                        error: error.to_string(),
                    },
                }),
            )
                .into_response(),
        )
    })
}
