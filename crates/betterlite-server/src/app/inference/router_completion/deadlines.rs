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

use super::identity::StartupRows;
use super::identity::catalog::installed_rows;
use super::inputs::Inputs;
use crate::routing::routing_timeouts::TimeoutSettings;

pub(super) struct TimedClients {
    inner: ClientsAdapter,
    timeouts: RouterTimeouts,
    startup: StartupRows,
    deployments: Vec<DeploymentTimeouts>,
}

impl TimedClients {
    pub(super) fn new(
        source: Arc<dyn RouterSource>,
        config: &Config,
        settings: &TimeoutSettings,
    ) -> Self {
        let mut startup = StartupRows::new(config);
        if let Ok(router) = source.current() {
            startup.ids = installed_rows(config, &router.catalog_snapshot(), &startup.ids);
        }
        Self {
            inner: ClientsAdapter {
                source,
                config: Arc::new(Inputs::clients_config(config)),
            },
            timeouts: settings.router,
            startup,
            deployments: settings.deployments.clone(),
        }
    }

    // Live deployments have no section index, even if an old startup row used the same id.
    fn loaded(&self, deployment: &Deployment, request: &RequestMap) -> DeploymentTimeouts {
        let info = &deployment.model_info;
        if let Some(Json::Text(id)) = info.get("id")
            && !matches!(info.get("db_model"), Some(Json::Bool(true)))
        {
            self.startup
                .alternate(id, request)
                .or_else(|| self.startup.ids.get(id).copied())
                .and_then(|index| self.deployments.get(index))
                .copied()
                .unwrap_or_default()
        } else {
            DeploymentTimeouts::default()
        }
    }

    fn attempt_timeout(
        &self,
        deployment: &Deployment,
        request: &RequestMap,
        router: &RouterTimeouts,
        stream: bool,
    ) -> Result<Seconds, CallError> {
        let loaded = self.loaded(deployment, request);
        let defaults = select_timeouts(&RequestTimeouts::default(), &loaded, router);
        let params = &deployment.litellm_params;
        if stream {
            if let Some(value) = seconds(request, "stream_timeout")? {
                return Ok(value);
            }
            if let Some(value) = seconds(params, "stream_timeout")?.or(defaults.stream) {
                return Ok(value);
            }
        }
        if let Some(value) = ordinary_timeout(request, None)? {
            return Ok(value);
        }
        Ok(ordinary_timeout(params, loaded.timeout)?.unwrap_or(defaults.non_stream))
    }
}

pub(super) fn ordinary_timeout(
    fields: &RequestMap,
    loaded: Option<Seconds>,
) -> Result<Option<Seconds>, CallError> {
    if let Some(value) = seconds(fields, "timeout")?.or(loaded) {
        return Ok(Some(value));
    }
    seconds(fields, "request_timeout")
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
        let stream = matches!(request.get("stream"), Some(Json::Bool(true)));
        let applied = self.inner.source.current()?.applied_settings();
        let router = applied.router_timeouts(self.timeouts);
        let selected = self.attempt_timeout(deployment, request, &router, stream)?;
        let number = Number::from_f64(selected.0)
            .ok_or_else(|| RouterError::from("timeout must be finite"))?;
        if stream {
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
