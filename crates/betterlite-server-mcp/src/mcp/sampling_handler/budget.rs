use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::virtual_key_routes::caller::RouteCaller;
use betterlite_auth::virtual_key_routes::route_checks::{CalledRoute, check_virtual_key_route};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_principal_metadata::tags::apply_header_tags;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_mcp::sampling_convert::response::SamplingErrorData;
use betterlite_models::decisions::Json;

use super::ports::SamplingBudgetRequest;
use super::request::{build_sampling_request, header_map};
use super::wiring::{SamplingContext, SamplingWiring};

const CHAT_COMPLETIONS_ROUTE: &str = "/chat/completions";

// _run_budget_checks: load the rows, gate the route, merge header tags, then run common_checks
pub async fn check_budgets(
    model: &str,
    context: &SamplingContext<'_>,
    wiring: &SamplingWiring<'_>,
    caller: &UserAPIKeyAuth,
) -> Option<SamplingErrorData> {
    let identity = key_identity(caller);
    let team = read_team(identity.team_id.as_deref(), wiring).await;
    let user = read_user(identity.user_id.as_deref(), wiring).await;
    let request = build_sampling_request(context, wiring.route_exclusions);
    let route = CalledRoute {
        route: CHAT_COMPLETIONS_ROUTE,
        method: Some("POST"),
    };
    if let Err(exception) =
        check_virtual_key_route(route, &RouteCaller::of_key(caller), wiring.route_registry)
    {
        return Some(SamplingErrorData {
            code: -1,
            message: format!(
                "Sampling denied: virtual key is not allowed to call /chat/completions. {exception}"
            ),
        });
    }
    let mut body = RequestData::new();
    body.insert("model".to_owned(), Json::Text(model.to_owned()));
    // header tags reach the tag budget check only when they are merged before common_checks runs
    apply_header_tags(&mut body, &header_map(&request), ApiLimits::default());
    let budget = SamplingBudgetRequest {
        body: &mut body,
        team: team.as_ref(),
        user: user.as_ref(),
        request: &request,
        token: caller,
    };
    match wiring.budget.common_checks(budget).await {
        Ok(()) => None,
        Err(error) => Some(SamplingErrorData {
            code: -1,
            message: format!("Sampling denied: {error}"),
        }),
    }
}

// get_team_object: a failed read leaves the team scope unchecked
async fn read_team(team_id: Option<&str>, wiring: &SamplingWiring<'_>) -> Option<LiteLLMTeamTable> {
    let entities = wiring.access.entities?;
    let identifier = team_id.filter(|identifier| !identifier.is_empty())?;
    entities.team(identifier).await.ok().flatten()
}

// get_user_object: read even for a team key, since the member budget scope reads the same row
async fn read_user(user_id: Option<&str>, wiring: &SamplingWiring<'_>) -> Option<LiteLLMUserTable> {
    let entities = wiring.access.entities?;
    let identifier = user_id.filter(|identifier| !identifier.is_empty())?;
    entities.user(identifier).await.ok().flatten()
}
