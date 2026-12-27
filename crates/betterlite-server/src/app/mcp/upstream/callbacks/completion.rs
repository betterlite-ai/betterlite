use std::sync::Arc;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_principal_metadata::tags::apply_header_tags;
use betterlite_mcp::server_utils::synthetic::SyntheticMcpRequest;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_server_mcp::mcp::sampling_handler::ports::{SamplingCallError, SamplingPipeline};
use betterlite_server_mcp::mcp::sampling_handler::request::{build_sampling_request, header_map};
use betterlite_server_mcp::mcp::sampling_handler::wiring::SamplingContext;
use http::Request;
use tower::ServiceExt as _;

use super::Gateway;
use crate::auth::master_database_auth::{master_context, project};
use crate::routes::chat::chat_routes_with_call_id;
use crate::state::ServerState;

pub(super) fn chat_request(
    state: &Arc<ServerState>,
    caller: &UserAPIKeyAuth,
    synthetic: &SyntheticMcpRequest,
    body: Body,
) -> Result<Request<Body>, http::Error> {
    let identity = master_context(caller).unwrap_or_else(|| project(caller, None, false));
    let mut request = Request::post("/chat/completions")
        .extension(Arc::clone(state))
        .extension(state.shared.http.tracker.clone())
        .extension(identity);
    for (name, value) in &synthetic.headers {
        request = request.header(name.as_slice(), value.as_slice());
    }
    request.body(body)
}

#[async_trait]
impl SamplingPipeline for Gateway {
    async fn enrich(
        &self,
        mut data: RequestData,
        request: &SyntheticMcpRequest,
        _token: &UserAPIKeyAuth,
    ) -> Result<RequestData, SamplingCallError> {
        apply_header_tags(&mut data, &header_map(request), ApiLimits::default());
        Ok(data)
    }

    async fn guardrails(
        &self,
        data: RequestData,
        _token: &UserAPIKeyAuth,
    ) -> Result<RequestData, SamplingCallError> {
        // The in-process chat route runs pre-call guardrails on the enriched request before dispatch.
        Ok(data)
    }

    async fn complete(&self, data: RequestData) -> Result<ChatResponse, SamplingCallError> {
        let caller = self
            .caller
            .as_ref()
            .ok_or_else(|| SamplingCallError::Failed("Missing MCP caller".to_owned()))?;
        let context = SamplingContext {
            raw_headers: Some(&self.headers),
            client_ip: self.client_ip.as_deref(),
        };
        let synthetic = build_sampling_request(&context, &[]);
        let bytes = serde_json::to_vec(&data)
            .map_err(|error| SamplingCallError::Failed(error.to_string()))?;
        let request = chat_request(&self.state, caller, &synthetic, Body::from(bytes))
            .map_err(|error| SamplingCallError::Failed(error.to_string()))?;
        let calls = self
            .state
            .chat_calls()
            .map_err(|error| SamplingCallError::Failed(error.to_string()))?;
        let router = chat_routes_with_call_id(calls, false)
            .map_err(|error| SamplingCallError::Failed(error.to_string()))?;
        let Ok(response) = router.oneshot(request).await;
        let status = response.status();
        if !status.is_success() {
            return Err(SamplingCallError::Failed(format!(
                "chat completion returned {status}"
            )));
        }
        let limit = self.state.shared.http.limits.body_bytes;
        let body = to_bytes(response.into_body(), limit)
            .await
            .map_err(|error| SamplingCallError::Failed(error.to_string()))?;
        serde_json::from_slice(&body).map_err(|error| SamplingCallError::Failed(error.to_string()))
    }
}
