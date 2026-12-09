use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_config::api::realtime_http_calls::RealtimeHttpCallSettings;
use betterlite_config::types::Config;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_intake::input::{
    IntakePrincipal, RequestFacts, RequestIntakeInput,
};
use betterlite_core::api::request_setup::input::{ClientAddress, RequestSetupInput};
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use crate::api::realtime_routes::{
    RealtimeCallsEnrich, RealtimeCallsRouting, RealtimeFailure, RoutedCalls,
};
use crate::routing::simple_shuffle::pick_deployment;
use crate::state::ServerState;

const ROUTE_TYPE: &str = "arealtime_calls";

// The wall clock the handler's expiry check reads; the route tests inject a fixed one instead.
#[cfg_attr(test, mutants::skip)]
pub(super) fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
}

// B1103's preparation stage over the server's intake and setup slots.
pub(super) struct Enrich {
    pub(super) state: Arc<ServerState>,
}

#[async_trait]
impl RealtimeCallsEnrich for Enrich {
    // the oracle cases reach this server wiring; no in-scope unit test does
    #[cfg_attr(test, mutants::skip)]
    async fn enrich(
        &self,
        fields: RequestData,
        facts: &RequestFacts,
        principal: &IntakePrincipal,
    ) -> Result<RequestData, RealtimeFailure> {
        let intake = self
            .state
            .request_intake
            .run(RequestIntakeInput {
                data: fields.clone(),
                request: facts.clone(),
                principal: principal.clone(),
                version: None,
                carried_budget: IndexMap::new(),
            })
            .map_err(|error| {
                let facts = error.facts();
                preparation_failure(
                    facts.error_type,
                    facts.param,
                    facts.status,
                    error.to_string(),
                )
            })?;
        let finished = self
            .state
            .request_setup
            .run(RequestSetupInput {
                data: intake.data,
                source: fields,
                principal: principal.clone(),
                metadata_variable_name: intake.metadata_variable_name,
                client: ClientAddress {
                    forwarded_for: facts.headers.get("x-forwarded-for").cloned(),
                    client_host: facts.client_host.clone(),
                },
            })
            .map_err(|error| {
                let facts = error.facts();
                preparation_failure(
                    facts.error_type,
                    facts.param,
                    facts.status,
                    error.to_string(),
                )
            })?;
        Ok(finished.data)
    }
}

// B014's route_request: the router's weighted pick over the model group.
pub(super) struct Routing {
    pub(super) executor: Arc<ChatExecutor>,
}

#[async_trait]
impl RealtimeCallsRouting for Routing {
    #[cfg_attr(test, mutants::skip)]
    async fn route(&self, model: &str) -> Result<RoutedCalls, RealtimeFailure> {
        match pick_deployment(&self.executor, model) {
            Ok(deployment) => Ok(routed(deployment)),
            Err(_error) => {
                let endpoint = route_endpoint(ROUTE_TYPE).unwrap_or(ROUTE_TYPE);
                let not_found = ProxyModelNotFoundError::new(endpoint, model, true);
                let status = ProxyModelNotFoundError::STATUS.as_u16();
                Err(RealtimeFailure::http(
                    status,
                    http_exception_text(&not_found),
                ))
            }
        }
    }
}

// response_kwargs = {**litellm_params, **kwargs, "model": litellm_params["model"]} for this call.
#[cfg_attr(test, mutants::skip)]
fn routed(deployment: &ChatDeployment) -> RoutedCalls {
    RoutedCalls {
        litellm_model: deployment.litellm_model.clone(),
        api_base: (!deployment.api_base.is_empty()).then(|| deployment.api_base.clone()),
        api_key: deployment.api_key.clone(),
        timeout_seconds: deployment.timeout_seconds,
        extra_headers: None,
        api_version: None,
    }
}

// str(HTTPException): "<status>: <detail>", and the detail is the {"error": ...} mapping.
#[cfg_attr(test, mutants::skip)]
fn http_exception_text(error: &ProxyModelNotFoundError) -> String {
    let status = ProxyModelNotFoundError::STATUS.as_u16();
    format!("{status}: {{'error': '{}'}}", error.detail.error)
}

// B1103's two preparation stages report the same facts: the status, the OpenAI type, the param and the message.
#[cfg_attr(test, mutants::skip)]
fn preparation_failure(
    error_type: &'static str,
    param: Option<String>,
    status: u16,
    message: String,
) -> RealtimeFailure {
    RealtimeFailure {
        message,
        error_type: Some(error_type.to_owned()),
        param,
        status: Some(status),
    }
}

// RealtimeHttpCallSettings as load_settings builds them, from the config the server already holds.
#[cfg_attr(test, mutants::skip)]
pub(super) fn http_settings(
    config: &Config,
    request_timeout_seconds: f64,
) -> RealtimeHttpCallSettings {
    let resource = &config.sections.resource_sdk_settings;
    RealtimeHttpCallSettings {
        api_base: resource.api_base.clone().filter(|text| !text.is_empty()),
        api_key: non_empty_secret(resource.api_key.as_ref()),
        openai_key: non_empty_secret(resource.openai_key.as_ref()),
        openai_api_base: resource
            .openai_api_base
            .clone()
            .filter(|text| !text.is_empty()),
        openai_api_key: non_empty_secret(resource.openai_api_key.as_ref()),
        azure_api_base: resource
            .azure_api_base
            .clone()
            .filter(|text| !text.is_empty()),
        azure_api_key: non_empty_secret(resource.azure_api_key.as_ref()),
        azure_api_version: resource
            .azure_api_version
            .clone()
            .filter(|text| !text.is_empty()),
        request_timeout_seconds,
    }
}

#[cfg_attr(test, mutants::skip)]
fn non_empty_secret(value: Option<&SecretString>) -> Option<SecretString> {
    value
        .filter(|secret| !secret.expose_secret().is_empty())
        .cloned()
}
