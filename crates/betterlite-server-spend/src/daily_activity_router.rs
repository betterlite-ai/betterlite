mod tests;

use std::sync::Arc;

use axum::{Extension, Router};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_db::database_replica::stores::RoutedStores;

use crate::aggregate_activity_routes;
use crate::aggregate_activity_routes::state::AggregateActivityState;
use crate::daily_activity_entities::agent::AgentScopes;
use crate::daily_activity_entities::entity_resolver;
use crate::daily_activity_export::route::{ExportRepositorySource, ExportState, export_paths};
use crate::daily_activity_routes::{self, DailyActivityRouteState};
use crate::daily_activity_scopes::resolvers::Entity;

// the order of LiteLLM's loop over the six resolvers, which is the order FastAPI lists their paths in /openapi.json
const ENTITIES: [Entity; 6] = [
    Entity::User,
    Entity::Team,
    Entity::Tag,
    Entity::Organization,
    Entity::Customer,
    Entity::Agent,
];

// register_daily_activity_routes adds these for every prefix, in this order, and cache leakage after them for the user entity
const REPORT_PATHS: [&str; 5] = [
    "/daily/activity/aggregated",
    "/daily/activity/aggregated/keys",
    "/daily/activity/aggregated/search",
    "/daily/activity/aggregated/model_top_keys",
    "/daily/activity/export",
];
const CACHE_LEAKAGE_PATH: &str = "/daily/activity/aggregated/cache_leakage_keys";
// every part registers this prefix with include_in_schema false
const HIDDEN_PREFIX: &str = "/end_user";

// One path the router answers, and whether /openapi.json lists it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredPath {
    pub path: String,
    pub documented: bool,
}

// The daily activity paths in LiteLLM's registration order, for the OpenAPI document to read
#[must_use]
pub fn registered_paths() -> Vec<RegisteredPath> {
    let mut paths = Vec::new();
    for entity in ENTITIES {
        let resolver = entity_resolver(entity);
        let cache_leakage = (entity == Entity::User).then_some(CACHE_LEAKAGE_PATH);
        for prefix in resolver.route_prefixes {
            for suffix in REPORT_PATHS.into_iter().chain(cache_leakage) {
                paths.push(RegisteredPath {
                    path: format!("{prefix}{suffix}"),
                    documented: *prefix != HIDDEN_PREFIX,
                });
            }
        }
    }
    paths
}

// The route-match stage runs this on every request, so it compares the path in place instead of building the list
#[must_use]
pub fn is_registered_path(route: &str) -> bool {
    ENTITIES.into_iter().any(|entity| {
        let cache_leakage = (entity == Entity::User).then_some(CACHE_LEAKAGE_PATH);
        entity_resolver(entity).route_prefixes.iter().any(|prefix| {
            route.strip_prefix(*prefix).is_some_and(|rest| {
                REPORT_PATHS
                    .into_iter()
                    .chain(cache_leakage)
                    .any(|suffix| suffix == rest)
            })
        })
    })
}

// Every daily activity route of the six resolvers, then the analytics router's cache activity route, as proxy_server includes them
pub fn routes<Agents>(
    database: Option<RoutedStores>,
    users: &Arc<UserLookup>,
    cache_activity: Router,
    agents: &Arc<Agents>,
) -> Router
where
    Agents: AgentScopes,
{
    let aggregate = AggregateActivityState::new(database.clone(), Some(Arc::clone(users)));
    let keys = DailyActivityRouteState::new(database.clone(), Some(Arc::clone(users)));
    let export = ExportState {
        database,
        users: Arc::clone(users),
        repository: ExportRepositorySource::Database,
    };
    let mut router = Router::new();
    for entity in ENTITIES {
        let resolver = entity_resolver(entity);
        router = router
            .merge(aggregate_activity_routes::routes(
                entity,
                aggregate.clone(),
                Arc::clone(agents),
            ))
            .merge(daily_activity_routes::routes(
                resolver,
                keys.clone(),
                Arc::clone(agents),
            ))
            .merge(
                export_paths::<Agents>(resolver.route_prefixes)
                    .layer(Extension(*resolver))
                    .layer(Extension(Arc::clone(agents)))
                    .with_state(export.clone()),
            );
    }
    router.merge(cache_activity)
}
