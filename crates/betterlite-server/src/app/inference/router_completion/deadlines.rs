use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_error::error::details::{TimeoutDetails, TimeoutStatus};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::provider::Provider;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router::routing_timeouts::plan::{
    DeploymentTimeouts, RequestTimeouts, RouterTimeouts, select_timeouts,
};
use betterlite_router::routing_timeouts::seconds::Seconds;
use betterlite_router_ports::completion_ports::clients::ClientsAdapter;
use betterlite_router_ports::router_source::RouterSource;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::{CallError, field_error, plain_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::completion_request::error::CompletionRequestError;
use betterlite_sdk::router_completion::ports::DeploymentClients;
use betterlite_sdk::router_completion::types::{Deployment, DeploymentSlot, RouterError};
use serde_json::Number;
use tokio::time::{sleep, timeout};

use super::chat_target::ChatTarget;
use super::identity::catalog::{installed_rows, selection};
use super::identity::{STARTUP_INDEX, StartupRow, attempt_calls, position, startup_ids};
use super::inputs::Inputs;
use crate::routes::chat::streaming::ChatCalls;
use crate::routing::routing_timeouts::TimeoutSettings;

pub(super) struct TimedClients {
    inner: ClientsAdapter,
    timeouts: RouterTimeouts,
    startup: BTreeMap<String, StartupRow>,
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
            startup = installed_rows(config, &router.catalog_snapshot(), &startup);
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
        request: &RequestMap,
        router: &RouterTimeouts,
        stream: bool,
    ) -> Result<Seconds, CallError> {
        let loaded = position(request)
            .and_then(|index| self.deployments.get(index))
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
        request.shift_remove("aws_bedrock_runtime_endpoint");
        request.shift_remove("aws_sts_endpoint");
        let stream = matches!(request.get("stream"), Some(Json::Bool(true)));
        let current = self.inner.source.current()?;
        let index = selection(&self.startup, &current, deployment, request);
        let marker = index.map_or(Json::Null, |value| Json::Number(Number::from(value)));
        request.insert(STARTUP_INDEX.to_owned(), marker);
        let applied = current.applied_settings();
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
        selected_destination(self.inner.sync_client(deployment, request), deployment)
    }

    fn async_client(&self, deployment: &Deployment, request: &RequestMap) -> Json {
        selected_destination(self.inner.async_client(deployment, request), deployment)
    }

    fn slot(
        &self,
        deployment: &Deployment,
        request: &RequestMap,
    ) -> Result<Option<Box<dyn DeploymentSlot>>, RouterError> {
        self.inner.slot(deployment, request)
    }
}

fn selected_destination(mut client: Json, deployment: &Deployment) -> Json {
    if let Json::Object(fields) = &mut client {
        let base = text(&deployment.litellm_params, "api_base").unwrap_or_default();
        let group = Json::Text(deployment.model_name.clone());
        fields.insert("model_group".to_owned(), group);
        fields.insert("api_base".to_owned(), Json::Text(base.to_owned()));
    }
    client
}

// Intake strips the body flag and sets it only for caller deadlines.
pub(super) fn record_deadline(
    handle: &LoggingHandle,
    request: &RequestMap,
) -> Result<(), CallError> {
    let mut state = handle
        .state
        .lock()
        .map_err(|poisoned| CallError::from(plain_error(&poisoned.to_string())))?;
    state.model_call_details.shift_remove("api_call_start_time");
    let caller = matches!(request.get("client_side_timeout"), Some(Json::Bool(true)));
    // The attempt stamp copies these parameters into model_call_details before dispatch.
    let params = &mut state.litellm_params;
    params.insert("client_side_timeout".to_owned(), Json::Bool(caller));
    let limit = request.get("timeout").cloned().unwrap_or(Json::Null);
    params.insert("timeout".to_owned(), limit);
    Ok(())
}

pub(super) async fn bounded_calls(
    target: &ChatTarget,
    deployment: &ChatDeployment,
    request: &RequestMap,
) -> Result<Arc<ChatCalls>, CallError> {
    let (message, provider) = if matches!(request.get("mock_timeout"), Some(Json::Bool(true))) {
        sleep(deployment.timeout).await;
        (CompletionRequestError::MockTimeout.to_string(), "openai")
    } else {
        let building = attempt_calls(target, deployment, request);
        if let Ok(result) = timeout(deployment.timeout, building).await {
            return result.map_err(|error| CallError::from(plain_error(&error.to_string())));
        }
        let call_id = deployment.model_id.clone();
        let expired = DispatchError::DeadlineExpired { call_id };
        (expired.to_string(), Provider::slug(deployment))
    };
    let context = ErrorContext {
        message: target
            .client
            .calls
            .executor
            .redactor
            .redact_string(&message),
        model: Some(deployment.litellm_model.clone()),
        provider: Some(provider.to_owned()),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    };
    let details = TimeoutDetails {
        context,
        original_status: TimeoutStatus::default(),
    };
    Err(CallError::from(ErrorClass::Timeout(Box::new(details))))
}
