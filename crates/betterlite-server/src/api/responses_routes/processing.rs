use std::sync::Arc;

use super::handler::{CreateState, execute};
use crate::api::anthropic_messages_routes::errors::answer::sse_wrap_failure;
use crate::auth::auth_identity::AuthContext;
use crate::custom_headers::input::{
    CustomHeadersError, CustomHeadersInput, KeyHeaderView, LoggingHeaderView,
};
use crate::first_byte_sse::{ProducedResponse, open_sse_before_first_byte};
use crate::keepalive_interval::{PingSetting, ttft_interval_for};
use crate::management_effects::wrapper::default_management_auth;
use crate::sse_error_frames::SseFailure;
use async_trait::async_trait;
use axum::http::HeaderValue;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object;
use betterlite_tokenizer::count::Counter;

use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};

use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::responses_read_routes::error::{failure_response, pre_call_failure};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call_step::{PreCall, PreCallInput, PreCallOutput};
use crate::sse_error_frames::exception_detail_parts;

pub(crate) struct Admission(pub(crate) Arc<dyn PreCall<MessagesKey>>);

#[async_trait]
impl PreCall<UserAPIKeyAuth> for Admission {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        let key = MessagesKey::new(input.key).map_err(|error| PreCallError {
            data: input.data.clone(),
            failure: PreCallFailure::Http {
                status: 500,
                detail: JsonValue::String(error.to_string()),
            },
        })?;
        self.0
            .pre_call(PreCallInput {
                data: input.data,
                request: input.request,
                key: &key,
                route_type: input.route_type,
                version: input.version,
                model: input.model,
                skip_guardrails: input.skip_guardrails,
            })
            .await
    }
}

pub(super) fn admission_failure(error: PreCallError) -> Response {
    if let PreCallFailure::Http { status, detail } = &error.failure {
        let (message, _) = exception_detail_parts(detail);
        return failure_response(&ProviderFailure::status(*status, message), None);
    }
    pre_call_failure(error)
}

pub(super) async fn respond(
    state: Arc<CreateState>,
    prepared: PreCallOutput,
    context: Option<AuthContext>,
    client_model: Option<String>,
    counter: Option<Arc<Counter>>,
) -> Response {
    let interval = keepalive(&state, &prepared);
    let call_id = prepared.logging.litellm_call_id.clone();
    let produced = async move {
        Ok::<ProducedResponse, SseFailure>(
            Box::pin(execute(&state, prepared, context, client_model, counter)).await,
        )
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
    ttft_interval_for(
        None,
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
    let PreCallOutput { data, logging } = prepared;
    let key = KeyHeaderView::from_key(&auth)?;
    let model_region = key.allowed_model_region.clone();
    Ok(CustomHeadersInput {
        key,
        call_id: Some(logging.litellm_call_id.clone()),
        version: Some(version.to_owned()),
        model_region,
        request_data: data.clone(),
        logging: Some(LoggingHeaderView {
            cost_breakdown: logging.cost_breakdown.as_ref().map(transcode).transpose()?,
            call_type: logging.call_type.clone(),
            litellm_params: Some(transcode(&logging.litellm_params)?),
            response_timing_metrics: Some(transcode(&logging.response_timing_metrics)?),
        }),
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
