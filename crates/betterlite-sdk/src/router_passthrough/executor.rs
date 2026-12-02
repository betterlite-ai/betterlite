use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::passthrough_call::ports::PassthroughPorts;
use betterlite_core::api::passthrough_call::success::PassthroughLog;
use betterlite_core::api::passthrough_call::{
    PassthroughCallArgs, PassthroughCallError, PassthroughReply, allm_passthrough_route,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use tokio::sync::Mutex;

use super::PassthroughRuntime;
use super::args::read_args;
use super::logging::hop_log;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

pub(crate) struct PassthroughCallRequest<'call> {
    pub args: PassthroughCallArgs,
    pub logging: Arc<Mutex<PassthroughLog>>,
    pub http: &'call ProxiedClient,
    pub environment: &'call BTreeMap<String, String>,
    pub ports: &'call PassthroughPorts,
}

// A seam so a test records exactly what the executor handed the SDK call
#[async_trait]
pub(crate) trait PassthroughCall: Send + Sync {
    async fn call(
        &self,
        request: PassthroughCallRequest<'_>,
    ) -> Result<PassthroughReply, PassthroughCallError>;
}

pub(crate) struct SdkPassthroughCall;

#[async_trait]
impl PassthroughCall for SdkPassthroughCall {
    async fn call(
        &self,
        request: PassthroughCallRequest<'_>,
    ) -> Result<PassthroughReply, PassthroughCallError> {
        allm_passthrough_route(
            request.args,
            &request.logging,
            request.http,
            request.environment,
            request.ports,
        )
        .await
    }
}

pub(crate) struct PassthroughExecutor {
    pub(crate) call: Arc<dyn PassthroughCall>,
    pub(crate) http: ProxiedClient,
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) ports: PassthroughPorts,
    pub(crate) success: Option<Arc<OwnedSuccessHandler>>,
    pub(crate) runtime: PassthroughRuntime,
}

#[async_trait]
impl GenericCallExecutor for PassthroughExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let GenericRequest {
            call_type: _,
            args: mut map,
        } = request;
        let logging = Arc::new(Mutex::new(hop_log(
            &mut map,
            self.success.clone(),
            &self.runtime,
        )?));
        let args = read_args(map)?;
        let answer = self
            .call
            .call(PassthroughCallRequest {
                args,
                logging,
                http: &self.http,
                environment: &self.environment,
                ports: &self.ports,
            })
            .await;
        answer.map(GenericOutcome::Http).map_err(GenericError::from)
    }
}
