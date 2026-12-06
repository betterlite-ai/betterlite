use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_auth::auth_context_sources::context::{ModelContext, context_failure};
use betterlite_auth::auth_errors::conversion::{budget_details_exception, other_message_exception};
use betterlite_auth::auth_pricing::catalog::PricingCatalog;
use betterlite_auth::auth_request_models::catalog::{Collaborators, RequestModelResolver};
use betterlite_auth::auth_request_models::sources::DispatchContext;
use betterlite_auth::budget_admission_handoff::reservation::{
    RequestState, ReservationError, ReserveInput, reserve_after_common_checks,
};
use betterlite_auth::budget_admission_handoff::skip::{SkipError, should_skip_budget_checks};
use betterlite_auth::budget_admission_handoff::token_identity;
use betterlite_auth::reservation_admission::error::AdmissionError;
use betterlite_auth::reservation_request::error::ReservationRequestError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::parameters::tags_from_request_body;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;

use crate::state::ServerState;
use crate::state::budget_admission_handoff::ReservationParts;

// _raise_reservation_unavailable's HTTPException detail, which the handler keeps as the message
pub(super) const UNAVAILABLE_DETAIL: &str = "Budget enforcement unavailable: the budget reservation could not be written to the spend counter backend, and fail_closed_budget_enforcement is enabled, so the request was rejected to avoid exceeding the configured budget. Retry shortly.";

// The request facts the handoff and the central policy ports read; one struct keeps both callers on the same code.
pub(crate) struct RequestFacts<'request> {
    pub(crate) state: &'request Arc<ServerState>,
    pub(crate) body: &'request JsonObject,
    pub(crate) resolver: &'request RequestModelResolver,
    pub(crate) route: &'request str,
    pub(crate) headers: &'request JsonObject,
    pub(crate) query: &'request JsonObject,
    pub(crate) catalog: Option<&'request dyn PricingCatalog>,
    pub(crate) release: Option<&'request ReservationSlot<ReservationHandle>>,
}

pub(crate) struct ReserveTargets<'request> {
    pub(crate) team: Option<&'request LiteLLMTeamTable>,
    pub(crate) user: Option<&'request LiteLLMUserTable>,
    pub(crate) end_user: Option<&'request LiteLLMEndUserTable>,
    pub(crate) end_user_id: Option<&'request str>,
}

type ChecksAnswer<Answer> = Result<Answer, Box<ProxyException>>;

// the empty path-parameter set every non-dispatched request context carries
static EMPTY_PATH_PARAMS: BTreeSet<String> = BTreeSet::new();

// the request the stage loop left, as the model sources read it: body, route, headers, query, and the token's team
fn skip_context<'request>(
    facts: &'request RequestFacts<'request>,
    token: &'request UserAPIKeyAuth,
) -> ModelContext<'request> {
    let identity = token_identity(token);
    ModelContext {
        route: facts.route,
        body: facts.body,
        headers: Some(facts.headers),
        query: Some(facts.query),
        dispatch: DispatchContext {
            endpoint_marker: None,
            path_params: &EMPTY_PATH_PARAMS,
        },
        team_id: identity.team_id.as_deref(),
    }
}

fn request_collaborators(facts: &RequestFacts<'_>) -> Collaborators<'_> {
    Collaborators {
        catalog: Some(facts.resolver.catalog.as_ref()),
        decoders: facts.resolver.decoders.as_ref(),
    }
}

// _should_skip_budget_checks over the request the stage loop left: body, route, headers, query, and the token's team
pub(crate) fn skip_checks(facts: &RequestFacts<'_>, token: &UserAPIKeyAuth) -> ChecksAnswer<bool> {
    let context = skip_context(facts, token);
    let collaborators = request_collaborators(facts);
    should_skip_budget_checks(&context, &collaborators, facts.catalog)
        .map_err(|SkipError::Model(cause)| Box::new(context_failure(&cause)))
}

// _reserve_budget_after_common_checks over the same facts, with the release layer's slot as request.state
pub(crate) async fn reserve(
    facts: &RequestFacts<'_>,
    token: &mut UserAPIKeyAuth,
    skip: bool,
    targets: ReserveTargets<'_>,
) -> ChecksAnswer<()> {
    let slot = &facts.state.budget_admission_handoff;
    let tag_names = tags_from_request_body(facts.body);
    let release = ReleaseSlot(facts.release);
    let catalog = Some(facts.resolver.catalog.as_ref());
    let decoders = facts.resolver.decoders.as_ref();
    let input = ReserveInput {
        token,
        body: facts.body,
        route: facts.route,
        catalog,
        decoders,
        team: targets.team,
        user: targets.user,
        end_user_id: targets.end_user_id,
        end_user: targets.end_user,
        tag_names: &tag_names,
        settings: slot.settings,
        skip_budget_checks: skip,
        request: Some(&release),
    };
    let services = slot.reservation.as_deref().map(ReservationParts::services);
    reserve_after_common_checks(input, services.as_ref())
        .await
        .map(|_reservation| ())
        .map_err(|error| {
            let ReservationError::Request(cause) = error;
            Box::new(reservation_exception(&cause))
        })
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
        ReservationRequestError::Model(cause) => context_failure(cause),
        ReservationRequestError::Admission(
            AdmissionError::Overflow | AdmissionError::Settlement(_),
        )
        | ReservationRequestError::Counters(_)
        | ReservationRequestError::Cost(_) => other_message_exception(&error.to_string()),
    }
}
