use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_intake::input::{
    IntakePrincipal, RequestFacts, RequestIntakeInput, RequestIntakeResult,
};
use betterlite_core::api::request_setup::input::{ClientAddress, RequestSetupInput};
use betterlite_models::decisions::Json;
use betterlite_provider::api::realtime_http_transport::decode::decode_realtime_sdp;
use indexmap::IndexMap;

use crate::api::realtime_routes::{
    RealtimeCallsDispatch, RealtimeCallsEnrich, RealtimeCallsExchange, RealtimeCallsRouting,
    RealtimeFailure, RoutedCalls, UpstreamAnswer,
};
use crate::app::inference::router_calls::realtime_executors::CALLS;
use crate::app::inference::router_routing::realtime;
use crate::state::ServerState;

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

pub(super) struct Routing {
    pub(super) state: Arc<ServerState>,
}

// The handler asks for a model before it hands over the SDP. Selection waits for the full exchange.
#[async_trait]
impl RealtimeCallsRouting for Routing {
    async fn route(&self, model: &str) -> Result<RoutedCalls, RealtimeFailure> {
        Ok(RoutedCalls {
            litellm_model: model.to_owned(),
            api_base: None,
            api_key: None,
            api_version: None,
            timeout_seconds: self.state.realtime_timeout(),
            extra_headers: None,
        })
    }
}

#[async_trait]
impl RealtimeCallsDispatch for Routing {
    async fn exchange(
        &self,
        exchange: RealtimeCallsExchange<'_>,
    ) -> Result<UpstreamAnswer, RealtimeFailure> {
        let sdp = decode_realtime_sdp(&exchange.data.sdp_body, ApiLimits::default())
            .map_err(|error| RealtimeFailure::internal(error.to_string()))?;
        let mut data = exchange.data.fields.clone();
        data.insert(
            String::from("model"),
            Json::Text(exchange.routed.litellm_model.clone()),
        );
        data.insert(String::from("sdp_body"), Json::Text(sdp.to_owned()));
        realtime::send(&self.state, CALLS, &data, None)
            .await
            .map_err(|error| RealtimeFailure {
                status: error.code.parse().ok(),
                message: error.message,
                error_type: Some(error.error_type),
                param: error.param,
            })
    }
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
