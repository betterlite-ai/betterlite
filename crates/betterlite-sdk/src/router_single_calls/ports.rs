use std::sync::Arc;

use async_trait::async_trait;

use crate::call_setup::RequestMap;
use crate::router_completion::types::{
    Deployment, FallbackRun, RouterError, SyncAnswer, SyncAttempt,
};

// B306's Router.function_with_fallbacks, the blocking walk B8352's embedding, image and text calls run; its num_retries is what text_completion fills in when the request has none.
#[async_trait]
pub trait BlockingFallbacks: Send + Sync {
    fn num_retries(&self) -> i64;
    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError>;
}

// B364's routing_strategy_pre_call_checks(deployment=deployment), raised when a deployment is over its limit before a blocking call reaches it.
pub trait PreCallChecks: Send + Sync {
    fn check(&self, deployment: &Deployment, request: &RequestMap) -> Result<(), RouterError>;
}
