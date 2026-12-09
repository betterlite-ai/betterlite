use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;

use super::failure::HandledFailure;

// The slice of LiteLLM's ProxyLogging these legacy handlers call; B8399 swaps its ProxyLogging in later.
#[async_trait]
pub(crate) trait ObjectHooks: Send + Sync {
    // the request data the handler has built so far, and the exception it caught
    async fn post_call_failure_hook(
        &self,
        key: Option<&UserAPIKeyAuth>,
        data: &Json,
        exception: &HandledFailure,
    );

    fn update_request_status(&self, call_id: &str, status: &str);
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PassThroughHooks;

#[async_trait]
impl ObjectHooks for PassThroughHooks {
    async fn post_call_failure_hook(
        &self,
        _key: Option<&UserAPIKeyAuth>,
        _data: &Json,
        _exception: &HandledFailure,
    ) {
    }

    fn update_request_status(&self, _call_id: &str, _status: &str) {}
}
