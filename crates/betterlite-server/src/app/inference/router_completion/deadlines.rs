use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router::routing_timeouts::plan::{
    DeploymentTimeouts, RequestTimeouts, RouterTimeouts, select_timeouts,
};
use betterlite_router::routing_timeouts::seconds::Seconds;
use betterlite_router_ports::completion_ports::clients::ClientsAdapter;
use betterlite_router_ports::router_source::RouterSource;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::DeploymentClients;
use betterlite_sdk::router_completion::types::{Deployment, DeploymentSlot, RouterError};
use serde_json::Number;

use super::chat_target::seconds;
use super::identity::startup_ids;
use super::inputs::Inputs;
use crate::routing::routing_timeouts::TimeoutSettings;

pub(super) struct TimedClients {
    inner: ClientsAdapter,
    timeouts: RouterTimeouts,
    deployments: BTreeMap<String, DeploymentTimeouts>,
}

impl TimedClients {
    pub(super) fn new(
        source: Arc<dyn RouterSource>,
        config: &Config,
        environment: &BTreeMap<String, String>,
        settings: &TimeoutSettings,
    ) -> Self {
        let deployments = startup_ids(config, environment)
            .into_iter()
            .filter_map(|(id, index)| Some((id, *settings.deployments.get(index)?)))
            .collect();
        Self {
            inner: ClientsAdapter {
                source,
                config: Arc::new(Inputs::clients_config(config)),
            },
            timeouts: settings.router,
            deployments,
        }
    }

    // User routers omit request_timeout from their typed entries and file routers can carry it as text.
    fn configured(&self, deployment: &Deployment) -> DeploymentTimeouts {
        let info = &deployment.model_info;
        let loaded = if let Some(Json::Text(id)) = info.get("id")
            && !matches!(info.get("db_model"), Some(Json::Bool(true)))
        {
            self.deployments.get(id).copied().unwrap_or_default()
        } else {
            DeploymentTimeouts::default()
        };
        let params = &deployment.litellm_params;
        DeploymentTimeouts {
            timeout: seconds(params, "timeout").map(Seconds).or(loaded.timeout),
            request_timeout: seconds(params, "request_timeout")
                .map(Seconds)
                .or(loaded.request_timeout),
            stream_timeout: seconds(params, "stream_timeout")
                .map(Seconds)
                .or(loaded.stream_timeout),
        }
    }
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
        let configured = self.configured(deployment);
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
