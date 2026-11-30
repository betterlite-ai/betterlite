use std::collections::BTreeMap;
use std::str::FromStr as _;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::request_batch::lock;
use rust_decimal::Decimal;
use serde_json::Number;

use crate::auth_request_models::catalog::{ManagedIdDecoders, ModelCatalog};
use crate::reservation_request::error::ReservationRequestError;
use crate::reservation_request::{
    ReservationRequest, ReservationServices, reserve_budget_for_request,
};
use crate::reservation_settlement::entry::ReservationEntry;
use crate::reservation_settlement::handle::ReservationHandle;
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::Settings;

#[derive(Debug, thiserror::Error)]
pub enum ReservationError {
    #[error(transparent)]
    Request(#[from] ReservationRequestError),
}

// request.state.budget_reservation: LiteLLM assigns it on every call, the None of a skipped reservation included
pub trait RequestState {
    fn stamp_budget_reservation(&self, reservation: Option<&ReservationHandle>);
}

// the authenticated request facts _reserve_budget_after_common_checks hands to reserve_budget_for_request
pub struct ReserveInput<'a> {
    pub token: &'a mut UserAPIKeyAuth,
    pub body: &'a JsonObject,
    pub route: &'a str,
    pub catalog: Option<&'a dyn ModelCatalog>,
    pub decoders: &'a dyn ManagedIdDecoders,
    pub team: Option<&'a LiteLLMTeamTable>,
    pub user: Option<&'a LiteLLMUserTable>,
    pub end_user_id: Option<&'a str>,
    pub end_user: Option<&'a LiteLLMEndUserTable>,
    pub tag_names: &'a [String],
    pub settings: Settings,
    pub skip_budget_checks: bool,
    pub request: Option<&'a dyn RequestState>,
}

// user_api_key_auth_obj.end_user_id: the end user _reserve_budget_after_common_checks hands to the planner
#[must_use]
pub fn token_end_user_id(token: &UserAPIKeyAuth) -> Option<String> {
    token.view.end_user_id.clone()
}

// _reserve_budget_after_common_checks: the token always loses its old reservation, the reservation runs only
// when nothing asked to skip it, and a failure leaves request.state untouched. No services means no planner
// is installed yet, so only the clear and the state write happen.
pub async fn reserve_budget_after_common_checks(
    input: ReserveInput<'_>,
    services: Option<&ReservationServices<'_>>,
) -> Result<Option<ReservationHandle>, ReservationError> {
    input.token.extra.budget_reservation = None;
    let skip = input.skip_budget_checks || input.settings.disable_budget_reservation;
    let fail_closed = input.settings.fail_closed_budget_enforcement
        || input.token.extra.billing_agent_policy.is_some();
    let typed = typed_request(&input, fail_closed);
    let reservation = reserve_when_allowed(&typed, services, skip).await?;
    if let Some(handle) = &reservation {
        input.token.extra.budget_reservation = Some(reservation_payload(handle));
    }
    if let Some(state) = input.request {
        state.stamp_budget_reservation(reservation.as_ref());
    }
    Ok(reservation)
}

fn typed_request<'a>(input: &'a ReserveInput<'_>, fail_closed: bool) -> ReservationRequest<'a> {
    ReservationRequest {
        body: input.body,
        route: input.route,
        catalog: input.catalog,
        decoders: input.decoders,
        token: Some(&*input.token),
        team: input.team,
        user: input.user,
        end_user_id: input.end_user_id,
        end_user: input.end_user,
        tag_names: input.tag_names,
        apply_user_budget_to_team_keys: input.settings.apply_user_budget_to_team_keys,
        fail_closed_budget_enforcement: fail_closed,
    }
}

// the reservation itself: skipped by a free model or the disable flag, and absent while no planner is installed
async fn reserve_when_allowed(
    request: &ReservationRequest<'_>,
    services: Option<&ReservationServices<'_>>,
    skip: bool,
) -> Result<Option<ReservationHandle>, ReservationError> {
    let Some(services) = services else {
        return Ok(None);
    };
    if skip {
        return Ok(None);
    }
    Ok(reserve_budget_for_request(request, services).await?)
}

// the dict reserve_budget_for_request answers: what the request keeps while it runs
fn reservation_payload(handle: &ReservationHandle) -> Payload {
    let state = lock(&handle.0);
    let entries: Vec<JsonData> = state.entries.iter().map(entry_fields).collect();
    Payload(BTreeMap::from([
        (
            "reserved_cost".to_owned(),
            decimal_json(state.reserved_cost),
        ),
        ("entries".to_owned(), JsonData::Array(entries)),
        ("finalized".to_owned(), JsonData::Bool(state.finalized)),
        (
            "callback_bound".to_owned(),
            JsonData::Bool(state.callback_bound),
        ),
        ("input_cost".to_owned(), decimal_json(state.input_cost)),
    ]))
}

fn entry_fields(entry: &ReservationEntry) -> JsonData {
    let mut fields = BTreeMap::new();
    if let Some(counter_key) = &entry.counter_key {
        fields.insert(
            "counter_key".to_owned(),
            JsonData::String(counter_key.clone()),
        );
    }
    fields.insert(
        "entity_type".to_owned(),
        JsonData::String(entry.entity_type.wire_value().to_owned()),
    );
    fields.insert(
        "entity_id".to_owned(),
        JsonData::String(entry.entity_id.clone()),
    );
    if let Some(reserved_cost) = entry.reserved_cost {
        fields.insert("reserved_cost".to_owned(), decimal_json(reserved_cost));
    }
    fields.insert(
        "applied_adjustment".to_owned(),
        decimal_json(entry.applied_adjustment),
    );
    JsonData::Object(fields)
}

// A Decimal's plain text is always a JSON number; Null keeps an impossible one out of the record.
fn decimal_json(amount: Decimal) -> JsonData {
    match Number::from_str(&amount.normalize().to_string()) {
        Ok(number) => JsonData::Number(number),
        Err(_error) => JsonData::Null,
    }
}
