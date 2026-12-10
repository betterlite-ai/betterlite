use std::sync::Arc;

use axum::Json as AxumJson;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::thread_runs::records::RunReply;

use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView};
use crate::state::ServerState;

use super::super::dispatch::{RunDispatch, RunDispatched};
use super::super::errors::ExceptionView;
use super::super::errors::failures::dispatch_exception;
use super::super::state::RunRouteState;
use super::{RunCall, RunRequest};

// The polling answer: update_request_status is scheduled, then the shared custom headers are built.
pub(super) async fn polled(
    call: &RunCall<'_>,
    dispatch: Arc<dyn RunDispatch>,
    request: RunRequest,
) -> Response {
    let dispatched = match dispatch.dispatch(&request.thread_id, &request.data).await {
        Ok(dispatched) => dispatched,
        Err(error) => {
            return call
                .fail(
                    request.key.as_ref(),
                    &request.hook_data,
                    dispatch_exception(&error),
                )
                .await;
        }
    };
    match dispatched {
        RunDispatched::Polled(reply) => polling_response(call.server, call.run, &request, *reply),
        RunDispatched::Streaming(_entry) => {
            let view =
                ExceptionView::plain(String::from("the polled request returned a streaming run"));
            call.fail(request.key.as_ref(), &request.hook_data, view)
                .await
        }
    }
}

fn polling_response(
    server: &ServerState,
    run: &RunRouteState,
    request: &RunRequest,
    reply: Option<RunReply>,
) -> Response {
    let call_id = match request.data.get("litellm_call_id") {
        Some(Json::Text(text)) => text.as_str(),
        _ => "",
    };
    run.hooks.success_status(call_id);
    let key_view = request
        .key
        .as_ref()
        .and_then(|key| KeyHeaderView::from_key(key).ok())
        .unwrap_or_default();
    let model_region = key_view.allowed_model_region.clone();
    let headers = custom_headers(
        &CustomHeadersInput {
            key: key_view,
            call_id: None,
            model_id: None,
            cache_key: None,
            api_base: None,
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            model_region,
            response_cost: None,
            hidden_params: JsonMap::new(),
            fastest_batch: None,
            request_data: request.hook_data.clone(),
            timeout: None,
            logging: None,
            read_timing_from_logging: false,
            extra: Vec::new(),
        },
        server.config.sections.detailed_timing,
    );
    (StatusCode::OK, headers, AxumJson(reply)).into_response()
}
