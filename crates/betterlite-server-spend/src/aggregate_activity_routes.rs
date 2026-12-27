pub mod state;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

mod aggregated;
mod error;
mod fold;
mod query;
mod request;
mod search;

mod tests;

use axum::Router;
use axum::extract::Extension;
use axum::routing::get;
use std::sync::Arc;

use self::aggregated::aggregated;
use self::search::search;
use self::state::AggregateActivityState;
use crate::daily_activity_entities::agent::AgentScopes;
use crate::daily_activity_entities::entity_resolver;
use crate::daily_activity_scopes::resolvers::Entity;

pub const USER_AGGREGATED_DESCRIPTION: &str = concat!(
    "Aggregated analytics for a user's daily activity without pagination.\n",
    "Returns the same response shape as the paginated endpoint with page metadata set to single-page.\n\n",
    "Reads daily spend records that only ever accumulate and are never affected by budget\n",
    "resets. Their total can legitimately exceed the `spend` field returned by\n",
    "`/v2/user/info`, which is a running budget counter that every budget reset sets back\n",
    "to zero (or to the overage above `max_budget` when `budget_rollover` is enabled).",
);

pub const TEAM_AGGREGATED_DESCRIPTION: &str = concat!(
    "Aggregated daily activity for teams without pagination, including per-team breakdown.\n\n",
    "One SQL GROUPING SETS pass returns every day in the range regardless of row\n",
    "volume, so callers never reassemble pages. Same response shape as the\n",
    "paginated endpoint with page metadata pinned to a single page.\n\n",
    "Args:\n",
    "    team_ids (Optional[str]): Comma-separated list of team IDs to filter by. If not provided, returns data for all teams.\n",
    "    start_date (Optional[str]): Start date for the activity period (YYYY-MM-DD).\n",
    "    end_date (Optional[str]): End date for the activity period (YYYY-MM-DD).\n",
    "    model (Optional[str]): Filter by model name.\n",
    "    api_key (Optional[str]): Filter by API key.\n",
    "    exclude_team_ids (Optional[str]): Comma-separated list of team IDs to exclude.\n",
    "    timezone (Optional[int]): Timezone offset in minutes from UTC, matching JavaScript's Date.getTimezoneOffset() convention.\n",
    "Returns:\n",
    "    SpendAnalyticsPaginatedResponse: Response containing all daily activity data for the range.",
);

// the aggregated report and its key search on every prefix the entity's resolver owns; /end_user is the customer alias
pub fn routes<Agents>(entity: Entity, state: AggregateActivityState, agents: Arc<Agents>) -> Router
where
    Agents: AgentScopes,
{
    let mut router = Router::new();
    for prefix in entity_resolver(entity).route_prefixes {
        router = router
            .route(
                &format!("{prefix}/daily/activity/aggregated"),
                get(aggregated::<Agents>).layer(Extension(entity)),
            )
            .route(
                &format!("{prefix}/daily/activity/aggregated/search"),
                get(search::<Agents>).layer(Extension(entity)),
            );
    }
    router.layer(Extension(agents)).with_state(state)
}
