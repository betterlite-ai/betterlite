use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError};

use axum::body::{Body, Bytes};
use axum::http::{Request, header};
use betterlite_auth::auth_context_sources::context::{ModelContext, context_failure};
use betterlite_auth::auth_errors::conversion::{budget_details_exception, other_message_exception};
use betterlite_auth::auth_request_models::catalog::Collaborators;
use betterlite_auth::auth_request_models::sources::DispatchContext;
use betterlite_auth::budget_admission_handoff::overlay::{
    apply_key_default_budget, key_default_budget_gate,
};
use betterlite_auth::budget_admission_handoff::reservation::{
    RequestState, ReservationError, ReserveInput, reserve_after_common_checks,
};
use betterlite_auth::budget_admission_handoff::skip::{SkipError, should_skip_budget_checks};
use betterlite_auth::budget_admission_handoff::token_identity;
use betterlite_auth::reservation_admission::error::AdmissionError;
use betterlite_auth::reservation_request::error::ReservationRequestError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_body::ParsedBody;
use betterlite_core::api::request_destination::parameters::tags_from_request_body;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;

use super::auth_common_checks::rule::CommonChecksRule;
use super::auth_identity::StageFailure;
use super::auth_key_lookup::key_headers::headers_json;
use super::{query_json, resolver_for};
use crate::auth::request_body_safety::request_object;
use crate::state::ServerState;
use crate::state::budget_admission_handoff::{ReservationParts, Slot};

mod tests;

// _raise_reservation_unavailable's HTTPException detail, which the handler keeps as the message
const UNAVAILABLE_DETAIL: &str = "Budget enforcement unavailable: the budget reservation could not be written to the spend counter backend, and fail_closed_budget_enforcement is enabled, so the request was rejected to avoid exceeding the configured budget. Retry shortly.";

// the handoff runs after the stage loop, so a failure here takes the same 401/422/429/503 shape as any stage's
pub(crate) async fn run(request: &Request<Body>, body: Option<&Bytes>) -> Result<(), StageFailure> {
    let Some(state) = request.extensions().get::<Arc<ServerState>>() else {
        return Ok(());
    };
    let slot = &state.budget_admission_handoff;
    // the token and rows common checks last wrote; until B855 inserts the rule the handoff is inert
    let Some(rule) = request.extensions().get::<Arc<CommonChecksRule>>().cloned() else {
        return Ok(());
    };
    let Some(mut token) = current_token(&rule) else {
        return Ok(());
    };
    let body_data = request_data(request, body);
    overlay_end_user(&mut token, &rule, slot).await?;
    let skip = skip_checks(request, &body_data, &token, &rule)?;
    reserve(ReserveCall {
        request,
        token: &mut token,
        body: &body_data,
        skip,
        rule: rule.as_ref(),
        slot,
    })
    .await?;
    *rule
        .tenant
        .applied
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(token);
    Ok(())
}

// the request_data both owned functions take: the rewrite's parsed body when one ran, else the buffered bytes
fn request_data(request: &Request<Body>, body: Option<&Bytes>) -> JsonObject {
    if let Some(parsed) = request.extensions().get::<ParsedBody>() {
        return rewritten_request_data(parsed);
    }
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    body.and_then(|bytes| request_object(bytes, content_type))
        .unwrap_or_default()
}

// ParsedBody holds the core crate's sorted map, so it joins the request_data dict through JSON
fn rewritten_request_data(parsed: &ParsedBody) -> JsonObject {
    serde_json::to_vec(&parsed.visible())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

// the token common_checks last wrote, or the one it began from: the object _reserve_budget_after_common_checks receives
fn current_token(rule: &CommonChecksRule) -> Option<UserAPIKeyAuth> {
    let applied = rule
        .tenant
        .applied
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    applied.or_else(|| rule.auth.clone())
}

// the builder's gate over the token's own end user and key metadata; no lookup installed means no overlay
async fn overlay_end_user(
    token: &mut UserAPIKeyAuth,
    rule: &CommonChecksRule,
    slot: &Slot,
) -> Result<(), StageFailure> {
    let Some(gate) = key_default_budget_gate(token) else {
        return Ok(());
    };
    let Some(source) = slot.default_budget.as_deref() else {
        return Ok(());
    };
    let applied = apply_key_default_budget(
        token,
        rule.end_user.as_ref(),
        &gate.budget_id,
        source,
        gate.keep_token_limits,
    )
    .await;
    applied.map_err(|error| {
        let exception = other_message_exception(&error.to_string());
        StageFailure::BudgetAdmissionHandoff(Box::new(exception))
    })
}

// _should_skip_budget_checks over the request the stage loop left: body, route, headers, query, and the token's team
fn skip_checks(
    request: &Request<Body>,
    body: &JsonObject,
    token: &UserAPIKeyAuth,
    rule: &CommonChecksRule,
) -> Result<bool, StageFailure> {
    let resolver = resolver_for(request);
    let headers = headers_json(request.headers());
    let query = query_json(request.uri().query());
    let path_params = BTreeSet::new();
    let identity = token_identity(token);
    let context = ModelContext {
        route: request.uri().path(),
        body,
        headers: Some(&headers),
        query: Some(&query),
        dispatch: DispatchContext {
            endpoint_marker: None,
            path_params: &path_params,
        },
        team_id: identity.team_id.as_deref(),
    };
    let collaborators = Collaborators {
        catalog: Some(resolver.catalog.as_ref()),
        decoders: resolver.decoders.as_ref(),
    };
    should_skip_budget_checks(&context, &collaborators, rule.catalog.as_deref())
        .map_err(skip_failure)
}

fn skip_failure(error: SkipError) -> StageFailure {
    let SkipError::Model(error) = error;
    let exception = context_failure(&error);
    StageFailure::BudgetAdmissionHandoff(Box::new(exception))
}

// the request facts _reserve_budget_after_common_checks runs over, gathered from the stage loop's request
struct ReserveCall<'call> {
    request: &'call Request<Body>,
    token: &'call mut UserAPIKeyAuth,
    body: &'call JsonObject,
    skip: bool,
    rule: &'call CommonChecksRule,
    slot: &'call Slot,
}

// _reserve_budget_after_common_checks over the same facts, with the release layer's slot as request.state
async fn reserve(call: ReserveCall<'_>) -> Result<(), StageFailure> {
    let resolver = resolver_for(call.request);
    let tag_names = tags_from_request_body(call.body);
    let identity = token_identity(call.token);
    let release = ReleaseSlot(
        call.request
            .extensions()
            .get::<ReservationSlot<ReservationHandle>>(),
    );
    let team = call
        .rule
        .team
        .as_ref()
        .or_else(|| call.rule.team_cached.as_ref().map(|c| &c.team));
    let input = ReserveInput {
        token: call.token,
        body: call.body,
        route: call.request.uri().path(),
        catalog: Some(resolver.catalog.as_ref()),
        decoders: resolver.decoders.as_ref(),
        team,
        user: call.rule.user.as_ref(),
        end_user_id: identity.end_user_id.as_deref(),
        end_user: call.rule.end_user.as_ref(),
        tag_names: &tag_names,
        settings: call.slot.settings,
        skip_budget_checks: call.skip,
        request: Some(&release),
    };
    let services = call
        .slot
        .reservation
        .as_deref()
        .map(ReservationParts::services);
    let reserved = reserve_after_common_checks(input, services.as_ref()).await;
    reserved.map(|_reservation| ()).map_err(reservation_failure)
}

// the release layer's slot the handoff writes through; an absent slot takes nothing, like no request state
struct ReleaseSlot<'slot>(Option<&'slot ReservationSlot<ReservationHandle>>);

impl RequestState for ReleaseSlot<'_> {
    fn stamp_budget_reservation(&self, reservation: Option<&ReservationHandle>) {
        let Some(handle) = reservation else {
            return;
        };
        let Some(slot) = self.0 else {
            return;
        };
        slot.set(handle.clone());
    }
}

fn reservation_failure(error: ReservationError) -> StageFailure {
    let ReservationError::Request(error) = error;
    let exception = reservation_exception(&error);
    StageFailure::BudgetAdmissionHandoff(Box::new(exception))
}

// _as_proxy_exception: a budget rejection keeps its type and status, an HTTPException its 503, anything else is a 401
fn reservation_exception(error: &ReservationRequestError) -> ProxyException {
    match error {
        ReservationRequestError::Admission(AdmissionError::BudgetExceeded { details }) => {
            budget_details_exception(details)
        }
        ReservationRequestError::Admission(AdmissionError::Unavailable { .. }) => {
            ProxyException::new(ProxyExceptionInit {
                message: UNAVAILABLE_DETAIL.to_owned(),
                error_type: "auth_error".to_owned(),
                param: Some("None".to_owned()),
                code: ExceptionCode::Status(503_i64),
                headers: BTreeMap::new(),
                openai_code: None,
                provider_specific_fields: BTreeMap::new(),
            })
        }
        ReservationRequestError::Model(error) => context_failure(error),
        ReservationRequestError::Admission(
            AdmissionError::Overflow | AdmissionError::Settlement(_),
        )
        | ReservationRequestError::Counters(_)
        | ReservationRequestError::Cost(_) => other_message_exception(&error.to_string()),
    }
}
