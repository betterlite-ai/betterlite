use std::sync::Arc;

use super::answer::{AnswerRequest, CalledRequest, answer};
use super::handler::{CreateCaller, CreateState, execute};
use crate::api::anthropic_messages_routes::errors::answer::sse_wrap_failure;
use crate::api::response_tail::{header_cost, logging_view};
use crate::api::responses_read_routes::error::internal;
use crate::custom_headers::input::{CustomHeadersError, CustomHeadersInput, KeyHeaderView};
use crate::first_byte_sse::{ProducedResponse, open_sse_before_first_byte};
use crate::keepalive_interval::{DeploymentLookup, PingSetting, ttft_interval_for};
use crate::management_effects::wrapper::default_management_auth;
use crate::sse_error_frames::SseFailure;
use axum::http::HeaderValue;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;

use crate::pre_call::step_port::PreCallOutput;

pub(super) async fn respond(
    state: Arc<CreateState>,
    prepared: PreCallOutput,
    caller: CreateCaller,
) -> Response {
    let interval = keepalive(&state, &prepared);
    let call_id = prepared.logging.litellm_call_id.clone();
    let produced = async move {
        Ok::<ProducedResponse, SseFailure>(Box::pin(execute(&state, prepared, caller)).await)
    };
    let mut response =
        match open_sse_before_first_byte(Box::pin(produced), interval, "text/event-stream", None)
            .await
        {
            Ok(response) => response,
            Err(error) => sse_wrap_failure(&error),
        };
    if let Ok(value) = HeaderValue::from_str(&call_id) {
        response.headers_mut().insert("x-litellm-call-id", value);
    }
    response
}

fn keepalive(state: &CreateState, prepared: &PreCallOutput) -> Option<PingSetting> {
    let view = state.server.shared.router_views.current();
    let lookup = view
        .as_ref()
        .map(|router| -> &dyn DeploymentLookup { router });
    ttft_interval_for(
        lookup,
        &JsonValue::Object(prepared.data.clone()),
        state
            .server
            .config
            .sections
            .assistant_keepalive
            // ast-grep-ignore: no-long-names - the shared config field retains its wire name
            .sse_keepalive_ping_interval_seconds
            .as_ref(),
    )
    .map(|duration| PingSetting::Seconds(duration.as_secs_f64()))
}

#[derive(Debug, thiserror::Error)]
pub(super) enum HeaderError {
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Key(#[from] CustomHeadersError),
    #[error(transparent)]
    Logging(#[from] ResponseRewriteError),
}

pub(super) fn headers(
    version: &str,
    prepared: &PreCallOutput,
    source_key: Option<&UserAPIKeyAuth>,
) -> Result<CustomHeadersInput, HeaderError> {
    let auth = default_management_auth(source_key)?;
    let (logging, request_data) = logging_view(prepared)?;
    let key = KeyHeaderView::from_key(&auth)?;
    let model_region = key.allowed_model_region.clone();
    Ok(CustomHeadersInput {
        key,
        call_id: Some(prepared.logging.litellm_call_id.clone()),
        version: Some(version.to_owned()),
        model_region,
        request_data,
        logging: Some(logging),
        read_timing_from_logging: true,
        model_id: None,
        cache_key: None,
        api_base: None,
        response_cost: None,
        hidden_params: Object::default(),
        fastest_batch: None,
        timeout: None,
        extra: Vec::new(),
    })
}

pub(super) async fn answered(
    state: &CreateState,
    created: ResponsesResult,
    headers: &mut CustomHeadersInput,
    request: &AnswerRequest<'_>,
    called: &mut CalledRequest,
) -> ProducedResponse {
    if let ResponsesResult::Responses(stamped) = &created {
        let mut hidden: Object = match transcode(&stamped.hidden) {
            Ok(fields) => fields,
            Err(error) => return ProducedResponse::Plain(internal(&error.to_string())),
        };
        // Native creation stamps a fresh provider map. Eden AI's reported cost survives on usage.
        let provider = hidden
            .get("custom_llm_provider")
            .and_then(JsonValue::as_str);
        let cost = stamped.response.usage.as_ref().and_then(|usage| usage.cost);
        if let (Some("edenai"), None | Some(JsonValue::Null), Some(Json::Number(amount))) = (
            provider,
            hidden.get("response_cost"),
            cost.map(decimal_json),
        ) {
            hidden.insert("response_cost".to_owned(), JsonValue::Number(amount));
        }
        headers.response_cost = header_cost(&hidden, &called.hooked.data);
        headers.hidden_params = hidden;
    }
    answer(state, created, request, &headers.hidden_params, called).await
}
