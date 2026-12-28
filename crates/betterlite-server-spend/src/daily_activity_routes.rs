mod decode;
mod entity_query;
mod error;
mod handlers;
mod mapping;
mod pydantic;
mod repository;
mod request;
mod response;
mod wrapper;

mod tests;

use std::sync::Arc;

use axum::Router;
use axum::extract::Extension;
use axum::routing::get;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_db::database_replica::stores::RoutedStores;

use self::decode::ReportKind;
use self::handlers::key_report;
use self::repository::KeyActivityRepository;
use crate::daily_activity_entities::agent::AgentScopes;
use crate::daily_activity_scopes::resolvers::EntityScopeResolver;

// The collaborators B8482's mount passes once: prisma_client.db, the user lookup and, in tests, a scripted repository
#[derive(Clone)]
pub struct DailyActivityRouteState {
    pub(crate) database: Option<RoutedStores>,
    pub(crate) lookup: Option<Arc<UserLookup>>,
    pub(crate) repository: Option<Arc<dyn KeyActivityRepository>>,
}

impl DailyActivityRouteState {
    #[must_use]
    pub const fn new(database: Option<RoutedStores>, lookup: Option<Arc<UserLookup>>) -> Self {
        Self {
            database,
            lookup,
            repository: None,
        }
    }
}

// What one path answers: the resolver that scopes it, the report it serves and the management operation name it logs under
#[derive(Clone, Copy)]
pub(crate) struct ReportRoute {
    pub(crate) resolver: &'static EntityScopeResolver,
    pub(crate) kind: ReportKind,
    pub(crate) operation: &'static str,
}

// The routes one resolver answers, in LiteLLM's per-prefix order: key page, model leaders and, for the user entity, cache leakage
pub fn routes<Agents>(
    resolver: &'static EntityScopeResolver,
    state: DailyActivityRouteState,
    agents: Arc<Agents>,
) -> Router
where
    Agents: AgentScopes,
{
    let mut router: Router<DailyActivityRouteState> = Router::new();
    for prefix in resolver.route_prefixes {
        let aggregated = format!("{prefix}/daily/activity/aggregated");
        for (path, kind, operation) in [
            (
                "/keys",
                ReportKind::KeyPage,
                resolver.operation_names.key_page,
            ),
            (
                "/model_top_keys",
                ReportKind::ModelTopKeys,
                resolver.operation_names.model_top_keys,
            ),
        ] {
            let report = ReportRoute {
                resolver,
                kind,
                operation,
            };
            router = router.route(
                &format!("{aggregated}{path}"),
                get(key_report::<Agents>).layer(Extension(report)),
            );
        }
        if let Some(operation) = resolver.operation_names.cache_leakage_keys {
            let report = ReportRoute {
                resolver,
                kind: ReportKind::CacheLeakage,
                operation,
            };
            router = router.route(
                &format!("{aggregated}/cache_leakage_keys"),
                get(key_report::<Agents>).layer(Extension(report)),
            );
        }
    }
    router.layer(Extension(agents)).with_state(state)
}
