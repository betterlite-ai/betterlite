use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;

use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};

// every production route takes the step over the whole key, so only a test hands a standalone MessagesKey step a route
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
