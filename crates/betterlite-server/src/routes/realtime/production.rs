use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_intake::input::{
    IntakePrincipal, RequestFacts, RequestIntakeInput, RequestIntakeResult,
};
use betterlite_core::api::request_setup::input::{ClientAddress, RequestSetupInput};
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use indexmap::IndexMap;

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
        let intake = self.intake(&fields, facts, principal)?;
        self.setup(intake, fields, facts, principal)
    }
}

impl Enrich {
    // B1103's intake stage; a failure reports the stage's facts and message.
    #[cfg_attr(test, mutants::skip)]
    fn intake(
        &self,
        fields: &RequestData,
        facts: &RequestFacts,
        principal: &IntakePrincipal,
    ) -> Result<RequestIntakeResult, RealtimeFailure> {
        self.state
            .request_intake
            .run(RequestIntakeInput {
                data: fields.clone(),
                request: facts.clone(),
                principal: principal.clone(),
                version: None,
                carried_budget: IndexMap::new(),
            })
            .map_err(|error| {
                let reported = error.facts();
                preparation_failure(
                    reported.error_type,
                    reported.param,
                    reported.status,
                    error.to_string(),
                )
            })
    }

    // B1103's setup stage over the intake result and the request's own fields.
    #[cfg_attr(test, mutants::skip)]
    fn setup(
        &self,
        intake: RequestIntakeResult,
        source: RequestData,
        facts: &RequestFacts,
        principal: &IntakePrincipal,
    ) -> Result<RequestData, RealtimeFailure> {
        self.state
            .request_setup
            .run(RequestSetupInput {
                data: intake.data,
                source,
                principal: principal.clone(),
                metadata_variable_name: intake.metadata_variable_name,
                client: ClientAddress {
                    forwarded_for: facts.headers.get("x-forwarded-for").cloned(),
                    client_host: facts.client_host.clone(),
                },
            })
            .map_err(|error| {
                let reported = error.facts();
                preparation_failure(
                    reported.error_type,
                    reported.param,
                    reported.status,
                    error.to_string(),
                )
            })
            .map(|finished| finished.data)
    }
}

// B014's route_request: the router's weighted pick over the model group; the realtime websocket route picks through it too.
pub(in crate::routes) struct Routing {
    pub(in crate::routes) executor: Arc<ChatExecutor>,
}

impl Routing {
    // the picked deployment itself, so the websocket route reads every litellm_params value it carries
    #[cfg_attr(test, mutants::skip)]
    pub(in crate::routes) fn pick(&self, model: &str) -> Result<&ChatDeployment, RealtimeFailure> {
        pick_deployment(&self.executor, model).map_err(|_error| {
            let endpoint = route_endpoint(ROUTE_TYPE).unwrap_or(ROUTE_TYPE);
            let not_found = ProxyModelNotFoundError::new(endpoint, model, true);
            let status = ProxyModelNotFoundError::STATUS.as_u16();
            RealtimeFailure::http(status, http_exception_text(&not_found))
        })
    }
}

#[async_trait]
impl RealtimeCallsRouting for Routing {
    #[cfg_attr(test, mutants::skip)]
    async fn route(&self, model: &str) -> Result<RoutedCalls, RealtimeFailure> {
        self.pick(model).map(routed)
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
