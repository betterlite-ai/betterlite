pub(crate) mod messages_hooks;
pub(crate) mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::pre_call::failure::PreCallError;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};

// a route that reads its caller as a MessagesKey hands the production step the key it was built from
pub(crate) struct MessagesStep(pub(crate) Arc<dyn PreCall<UserAPIKeyAuth>>);

#[async_trait]
impl PreCall<MessagesKey> for MessagesStep {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, MessagesKey>,
    ) -> Result<PreCallOutput, PreCallError> {
        self.0
            .pre_call(PreCallInput {
                data: input.data,
                request: input.request,
                key: &input.key.auth,
                route_type: input.route_type,
                version: input.version,
                model: input.model,
                skip_guardrails: input.skip_guardrails,
            })
            .await
    }
}
