use betterlite_models::decisions::Json;
use betterlite_router::routing_timeouts::plan::{
    DeploymentTimeouts, RequestTimeouts, RouterTimeouts, select_timeouts,
};
use betterlite_router::routing_timeouts::seconds::Seconds;
use betterlite_router_ports::completion_ports::clients::ClientsAdapter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::DeploymentClients;
use betterlite_sdk::router_completion::types::{Deployment, DeploymentSlot, RouterError};
use serde_json::Number;

use super::chat_target::seconds;

pub(super) struct TimedClients {
    pub(super) inner: ClientsAdapter,
    pub(super) timeouts: RouterTimeouts,
}

impl DeploymentClients for TimedClients {
    // This is the last step before finish_arguments merges the caller's keys into the deployment.
    fn update(&self, deployment: &Deployment, request: &mut RequestMap) -> Result<(), RouterError> {
        self.inner.update(deployment, request)?;
        let caller = RequestTimeouts {
            stream: matches!(request.get("stream"), Some(Json::Bool(true))),
            timeout: seconds(request, "timeout").map(Seconds),
            request_timeout: seconds(request, "request_timeout").map(Seconds),
            stream_timeout: seconds(request, "stream_timeout").map(Seconds),
        };
        let params = &deployment.litellm_params;
        let configured = DeploymentTimeouts {
            timeout: seconds(params, "timeout").map(Seconds),
            request_timeout: seconds(params, "request_timeout").map(Seconds),
            stream_timeout: seconds(params, "stream_timeout").map(Seconds),
        };
        let applied = self.inner.source.current()?.applied_settings();
        let router = applied.router_timeouts(self.timeouts);
        let selected = select_timeouts(&caller, &configured, &router);
        let number = Number::from_f64(selected.attempt.0)
            .ok_or_else(|| RouterError::from("timeout must be finite"))?;
        if caller.stream {
            request.insert("stream_timeout".to_owned(), Json::Number(number.clone()));
        }
        request.insert("timeout".to_owned(), Json::Number(number));
        Ok(())
    }

    fn sync_client(&self, deployment: &Deployment, request: &RequestMap) -> Json {
        self.inner.sync_client(deployment, request)
    }

    fn async_client(&self, deployment: &Deployment, request: &RequestMap) -> Json {
        self.inner.async_client(deployment, request)
    }

    fn slot(
        &self,
        deployment: &Deployment,
        request: &RequestMap,
    ) -> Result<Option<Box<dyn DeploymentSlot>>, RouterError> {
        self.inner.slot(deployment, request)
    }
}
