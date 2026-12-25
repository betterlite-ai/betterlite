use std::sync::{Arc, PoisonError};

use axum::body::{Body, Bytes};
use axum::http::{Request, header};
use betterlite_auth::auth_errors::conversion::other_message_exception;
use betterlite_auth::auth_request_models::catalog::RequestModelResolver;
use betterlite_auth::budget_admission_handoff::overlay::{
    apply_key_default_budget, key_default_budget_gate,
};
use betterlite_auth::budget_admission_handoff::token_identity;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_body::ParsedBody;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_tokenizer::count::Counter;

use super::auth_common_checks::rule::CommonChecksRule;
use super::auth_identity::StageFailure;
use super::central_auth_checks::facts::{RequestFacts, ReserveTargets, reserve, skip_checks};
use super::{query_json, resolver_for};
use crate::auth::request_body_safety::request_object;
use crate::key_headers::headers_json;
use crate::state::ServerState;
use crate::state::budget_admission_handoff::Slot;

pub(crate) mod tests;

// the handoff's owned view of the request: Request<Body> is Send but not Sync, so no borrow of it survives into an await
pub(crate) struct HandoffRequest {
    state: Arc<ServerState>,
    rule: Arc<CommonChecksRule>,
    body: JsonObject,
    resolver: Arc<RequestModelResolver>,
    route: String,
    headers: JsonObject,
    query: JsonObject,
    release: Option<ReservationSlot<ReservationHandle>>,
    counter: Option<Arc<Counter>>,
}

// the handoff runs after the stage loop, so a failure here takes the same 401/422/429/503 shape as any stage's
pub(crate) fn run(request: &Request<Body>, body: Option<&Bytes>) -> Option<HandoffRequest> {
    let state = request
        .extensions()
        .get::<Arc<ServerState>>()
        .map(Arc::clone)?;
    // the token and rows common checks last wrote; until B855 inserts the rule the handoff is inert
    let rule = request
        .extensions()
        .get::<Arc<CommonChecksRule>>()
        .map(Arc::clone)?;
    Some(HandoffRequest {
        state,
        rule,
        body: request_data(request, body),
        resolver: resolver_for(request),
        route: request.uri().path().to_owned(),
        headers: headers_json(request.headers()),
        query: query_json(request.uri().query()),
        release: request
            .extensions()
            .get::<ReservationSlot<ReservationHandle>>()
            .cloned(),
        counter: request.extensions().get::<Arc<Counter>>().cloned(),
    })
}

impl HandoffRequest {
    pub(crate) async fn execute(self) -> Result<(), StageFailure> {
        let slot = &self.state.budget_admission_handoff;
        let Some(mut token) = current_token(&self.rule) else {
            return Ok(());
        };
        overlay_end_user(&mut token, &self.rule, slot).await?;
        let facts = self.facts();
        let skip = skip_checks(&facts, &token).map_err(StageFailure::BudgetAdmissionHandoff)?;
        let identity = token_identity(&token);
        let targets = ReserveTargets {
            team: self
                .rule
                .team
                .as_ref()
                .or_else(|| self.rule.team_cached.as_ref().map(|cached| &cached.team)),
            user: self.rule.user.as_ref(),
            end_user: self.rule.end_user.as_ref(),
            end_user_id: identity.end_user_id.as_deref(),
        };
        reserve(&facts, &mut token, skip, targets)
            .await
            .map_err(StageFailure::BudgetAdmissionHandoff)?;
        *self
            .rule
            .tenant
            .applied
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(token);
        Ok(())
    }

    fn facts(&self) -> RequestFacts<'_> {
        RequestFacts {
            state: &self.state,
            body: &self.body,
            resolver: self.resolver.as_ref(),
            route: &self.route,
            headers: &self.headers,
            query: &self.query,
            catalog: self.rule.catalog.as_deref(),
            release: self.release.as_ref(),
            reservation_counters: self.rule.reservation_counters.as_deref(),
            counter: self.counter.as_ref(),
        }
    }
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
