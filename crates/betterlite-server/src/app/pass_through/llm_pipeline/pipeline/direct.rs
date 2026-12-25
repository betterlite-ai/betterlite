use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::passthrough_call::ports::PassthroughPorts;
use betterlite_core::api::passthrough_call::success::PassthroughLog;
use betterlite_core::api::passthrough_call::{
    PassthroughCallArgs, PassthroughCallError, PassthroughReply, allm_passthrough_route,
};
use betterlite_core::dispatch::llm_passthrough::ports::PassthroughCallPort;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use tokio::sync::Mutex;

// What the direct call shares across requests: the HTTP pool, the process environment, the AWS port with its counter, and the success handler
pub struct DirectParts {
    pub http: ProxiedClient,
    pub environment: BTreeMap<String, String>,
    pub ports: PassthroughPorts,
    pub success: Option<Arc<OwnedSuccessHandler>>,
}

// litellm.allm_passthrough_route on the direct branch, writing into this call's logging state
pub struct DirectCall {
    pub logging: Arc<Mutex<PassthroughLog>>,
    pub parts: Arc<DirectParts>,
}

#[async_trait]
impl PassthroughCallPort for DirectCall {
    async fn call(
        &self,
        args: PassthroughCallArgs,
    ) -> Result<PassthroughReply, PassthroughCallError> {
        let parts = &self.parts;
        allm_passthrough_route(
            args,
            &self.logging,
            &parts.http,
            &parts.environment,
            &parts.ports,
        )
        .await
    }
}
