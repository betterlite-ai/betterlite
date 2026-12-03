use std::sync::Arc;

use async_trait::async_trait;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;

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
