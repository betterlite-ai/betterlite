mod decode;
mod error;
mod tests;

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::header::{CONTENT_TYPE, HeaderValue};
use axum::response::Response;
use axum::routing::post;
use axum::{Json, Router};
use betterlite_auth::request_body_safety::{RequestBodySafety, is_request_body_safe};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_prompts::dotprompt_templates::preview::render;
use tokio::sync::Semaphore;

use self::decode::{Converted, decode_preview_body, decode_prompt_upload};
use self::error::ToolError;
use super::chat::prompt_execution::Execution;
use super::with_request_timeout;
use crate::api::request_intake::IntakeCaller;
use crate::auth::body_buffering::{BufferError, read_body};
use crate::auth::request_body_safety::{CoreMetadata, request_model};
use crate::state::ServerState;

const PREVIEW: &str = "/prompts/test";
pub(crate) const CONVERT: &str = "/utils/dotprompt_json_converter";

struct Tools {
    server: Arc<ServerState>,
    execution: Execution,
    capacity: Arc<Semaphore>,
    limits: ApiLimits,
}

pub(super) fn routes(state: &Arc<ServerState>) -> Router {
    let tools = Arc::new(Tools {
        server: Arc::clone(state),
        execution: Execution::new(state),
        capacity: Arc::new(Semaphore::new(4)),
        limits: ApiLimits::default(),
    });
    let router = Router::new()
        .route(PREVIEW, post(preview))
        .route(CONVERT, post(convert))
        .with_state(tools);
    with_request_timeout(router)
}

impl Tools {
    async fn process<T, F>(&self, body: Body, decode: F) -> Result<T, ToolError>
    where
        T: Send + 'static,
        F: FnOnce(Bytes, &ApiLimits) -> Result<T, ToolError> + Send + 'static,
    {
        let permit = Arc::clone(&self.capacity).acquire_owned().await?;
        let limits = self.limits;
        let bytes = read_body(body, limits.max_json_bytes)
            .await
            .map_err(|error| match error {
                BufferError::TooLarge { observed } => ToolError::Size {
                    observed,
                    limit: limits.max_json_bytes,
                },
                BufferError::Unreadable(source) => ToolError::Read(source),
            })?;
        // A timeout can drop this future while the blocking pool still owns the render.
        self.server
            .shared
            .http
            .tracker
            .spawn_blocking(move || {
                let _permit = permit;
                decode(bytes, &limits)
            })
            .await?
    }
}

async fn preview(
    State(tools): State<Arc<Tools>>,
    caller: IntakeCaller,
    request: Request,
) -> Result<Response, ToolError> {
    let (parts, body) = request.into_parts();
    let data = tools
        .process(body, |bytes, limits| {
            let input = decode_preview_body(&bytes, limits)?;
            Ok(render(input)?)
        })
        .await?;
    let slot = &tools.server.request_body_safety;
    is_request_body_safe(&RequestBodySafety {
        body: &data,
        model: request_model(&data),
        allow_client_side_credentials: slot.settings.allow_client_side_credentials,
        allowed_hosts: &slot.settings.allowed_hosts,
        grants: slot,
        metadata: &CoreMetadata,
        max_fallbacks: slot.settings.max_fallbacks,
    })?;
    Ok(Box::pin(tools.execution.run(&caller, &parts, &data)).await?)
}

async fn convert(
    State(tools): State<Arc<Tools>>,
    mut request: Request,
) -> Result<Json<Converted>, ToolError> {
    let content_type = request.headers_mut().remove(CONTENT_TYPE);
    tools
        .process(request.into_body(), move |bytes, limits| {
            let header = content_type
                .as_ref()
                .map(HeaderValue::as_bytes)
                .unwrap_or_default();
            decode_prompt_upload(header, &bytes, limits)
                .map(Json)
                .map_err(ToolError::from)
        })
        .await
}
