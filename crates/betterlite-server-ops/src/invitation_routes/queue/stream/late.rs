use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::ExceptionCode;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::invitation_routes::state::QueueFailureHook;
use betterlite_server_base::first_byte_sse::{HookRaised, LateFailureHook};
use betterlite_server_base::sse_error_frames::{SseFailure, exception_from_sse};

mod tests;

pub(super) struct QueueLateFailure {
    pub(super) hook: Arc<dyn QueueFailureHook>,
    pub(super) caller: Principal,
    pub(super) data: JsonMap,
}

#[async_trait]
impl LateFailureHook for QueueLateFailure {
    async fn late_failure(&self, failure: &SseFailure) -> Result<Option<SseFailure>, HookRaised> {
        let exception = exception_from_sse(
            failure,
            &ProxyErrorTypes::AuthError.to_string(),
            ExceptionCode::Absent,
        );
        let answered = self
            .hook
            .post_call_failure(&self.caller, &exception, &self.data)
            .await
            .as_ref()
            .map(SseFailure::from);
        Ok(answered)
    }
}
