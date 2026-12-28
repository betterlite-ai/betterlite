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
use betterlite_sdk::call_wrapper::error::{CallError, field_error};
use betterlite_sdk::router_completion::ports::DeploymentClients;
use betterlite_sdk::router_completion::types::{Deployment, DeploymentSlot, RouterError};
use serde_json::Number;

use super::identity::catalog::installed_rows;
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
        let mut ids = startup_ids(config, environment);
        if let Ok(router) = source.current() {
            ids = installed_rows(config, &router.catalog_snapshot(), &ids, environment);
        }
        let deployments = ids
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

    // User routers omit request_timeout from their typed entries. Live deployments have no section index.
    fn configured(&self, deployment: &Deployment) -> Result<DeploymentTimeouts, CallError> {
        let info = &deployment.model_info;
        let loaded = if let Some(Json::Text(id)) = info.get("id")
            && !matches!(info.get("db_model"), Some(Json::Bool(true)))
        {
            self.deployments.get(id).copied().unwrap_or_default()
        } else {
            DeploymentTimeouts::default()
        };
        let params = &deployment.litellm_params;
        Ok(DeploymentTimeouts {
            timeout: seconds(params, "timeout")?.or(loaded.timeout),
            request_timeout: seconds(params, "request_timeout")?.or(loaded.request_timeout),
            stream_timeout: seconds(params, "stream_timeout")?.or(loaded.stream_timeout),
        })
    }
}

// Database sync and file loading can leave resolved environment references as text.
pub(super) fn seconds(fields: &RequestMap, key: &str) -> Result<Option<Seconds>, CallError> {
    let invalid = || field_error(key, "a non-negative number of seconds");
    let value = match fields.get(key) {
        Some(Json::Number(number)) => Some(number.as_f64().ok_or_else(invalid)?),
        Some(Json::Text(text)) => {
            betterlite_env::number::<f64>(key, text).map_err(|_error| invalid())?
        }
        None | Some(Json::Null) => None,
        Some(Json::Bool(_) | Json::List(_) | Json::Object(_)) => return Err(invalid()),
    };
    value
        .map(|raw| Seconds::new(key, raw).map_err(|_error| invalid()))
        .transpose()
}

impl DeploymentClients for TimedClients {
    // This is the last step before finish_arguments merges the caller's keys into the deployment.
    fn update(&self, deployment: &Deployment, request: &mut RequestMap) -> Result<(), RouterError> {
        self.inner.update(deployment, request)?;
        let caller = RequestTimeouts {
            stream: matches!(request.get("stream"), Some(Json::Bool(true))),
            timeout: seconds(request, "timeout")?,
            request_timeout: seconds(request, "request_timeout")?,
            stream_timeout: seconds(request, "stream_timeout")?,
        };
        let configured = self.configured(deployment)?;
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
