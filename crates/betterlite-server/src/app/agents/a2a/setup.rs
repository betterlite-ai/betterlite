use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_management::pre_call::failure::PreCallError;
use betterlite_server_management::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};

use crate::app::pass_through::IntakeDone;

// route_match's deadline covers key auth, the agent lookup and this step; the agent call that follows keeps its own timeout
pub(crate) struct SetupDeadline {
    pub(crate) step: Arc<dyn PreCall<UserAPIKeyAuth>>,
}

#[async_trait]
impl PreCall<UserAPIKeyAuth> for SetupDeadline {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        let intake = input.request.extensions.get::<IntakeDone>().cloned();
        let prepared = self.step.pre_call(input).await;
        // a failed step still runs the failure hook, so that answer stays under the deadline
        if let (Ok(_), Some(IntakeDone(done))) = (&prepared, intake) {
            done.notify_one();
        }
        prepared
    }
}
