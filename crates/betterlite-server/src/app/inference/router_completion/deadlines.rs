use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router::model_catalog_lookup::fields::text;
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
use super::identity::{STARTUP_INDEX, StartupRow, startup_ids};
use super::inputs::Inputs;
use crate::routing::routing_timeouts::TimeoutSettings;

pub(super) struct TimedClients {
    inner: ClientsAdapter,
    timeouts: RouterTimeouts,
    startup: BTreeMap<String, Vec<StartupRow>>,
    deployments: Vec<DeploymentTimeouts>,
}

impl TimedClients {
    pub(super) fn new(
        source: Arc<dyn RouterSource>,
        config: &Config,
        settings: &TimeoutSettings,
    ) -> Self {
        let mut startup = startup_ids(config);
        if let Ok(router) = source.current() {
            startup = installed_rows(&router.catalog_snapshot(), &startup);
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

    fn attempt_timeout(
        &self,
        deployment: &Deployment,
        request: &mut RequestMap,
        router: &RouterTimeouts,
        stream: bool,
    ) -> Result<Seconds, CallError> {
        let index = text(&deployment.model_info, "id")
            .and_then(|id| self.startup.get(id))
            .and_then(|rows| rows.iter().find_map(|row| row.selected(deployment)));
        request.insert(
            STARTUP_INDEX.to_owned(),
            index.map_or(Json::Null, |value| Json::Number(Number::from(value))),
        );
        let loaded = index
            .and_then(|selected| self.deployments.get(selected))
            .copied()
            .unwrap_or_default();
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
        // B303 keeps credentials on the selected upstream even when a caller supplies another URL.
        request.shift_remove("api_base");
        request.shift_remove("base_url");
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
        destination(self.inner.sync_client(deployment, request), deployment)
    }

    fn async_client(&self, deployment: &Deployment, request: &RequestMap) -> Json {
        destination(self.inner.async_client(deployment, request), deployment)
    }

    fn slot(
        &self,
        deployment: &Deployment,
        request: &RequestMap,
    ) -> Result<Option<Box<dyn DeploymentSlot>>, RouterError> {
        self.inner.slot(deployment, request)
    }
}

// The cached client description can come from an earlier attempt with the same public ID.
fn destination(mut client: Json, deployment: &Deployment) -> Json {
    if let Json::Object(fields) = &mut client {
        let base = text(&deployment.litellm_params, "api_base").unwrap_or_default();
        let group = Json::Text(deployment.model_name.clone());
        fields.insert("model_group".to_owned(), group);
        fields.insert("api_base".to_owned(), Json::Text(base.to_owned()));
    }
    client
}
