use std::sync::Arc;

use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::embedding::{EmbeddingRequest, WireResponse};
use betterlite_models::decisions::HiddenParams;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::GenericError;

use super::{dispatch_embedding, failed_route, parse_request, vertex};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::text_executors::{Answer, Output, ProviderCall, failed};
use crate::pre_call::rewrites::resolve_call_id;
use crate::routes::chat::call_hooks::CallFailure;

impl ProviderCall<'_> {
    pub(crate) async fn embed(&mut self) -> Result<Answer, GenericError> {
        let encoded =
            serde_json::to_vec(&self.fields).map_err(|error| failed(500, &error.to_string()))?;
        let parsed = parse_request(&encoded).map_err(|error| failed(400, &error.to_string()))?;
        let server = &self.server;
        let calls = vertex::calls(
            Arc::clone(&server.executor),
            server.shared.cache_reinit.deps.vertex.clone(),
            server.embedding_runtimes(),
        );
        let request = EmbeddingRequest {
            call_id: resolve_call_id(self.intake.map(|sent| sent.id.as_str())),
            request: Box::new(parsed),
            model_id: self.row.model_id.clone(),
            calls,
        };
        let dispatch = Dispatch::new(
            vec![self.row.clone()],
            Arc::new(NoRules),
            Arc::new(TracingCallLog),
        );
        let result = Box::pin(dispatch_embedding(&dispatch, request, None))
            .await
            .map_err(|error| match error {
                CallFailure::Call(source) => {
                    let route = failed_route(source, &server.executor.redactor);
                    let raised = failed(route.failure.status, &route.message);
                    match route.upstream_headers {
                        Some(headers) => {
                            raised.with_response_headers(ResponseHeaders::from(&headers))
                        }
                        None => raised,
                    }
                }
                CallFailure::Hook(source) => failed(500, &source.to_string()),
            })?;
        let body = converted(WireResponse::from(&result.response))?;
        Ok(Answer {
            output: Output::Message(body),
            headers: result.upstream_headers,
            time: result.upstream_time,
            hidden: HiddenParams::new(),
        })
    }
}
