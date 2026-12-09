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
use betterlite_db::postgres_store::session::PostgresStore;

use self::decode::ReportKind;
use self::handlers::key_report;
use self::repository::KeyActivityRepository;
use crate::daily_activity_scopes::resolvers::EntityScopeResolver;

// The collaborators B8482's mount passes once: the writer pool, the user lookup and, in tests, a scripted repository
#[derive(Clone)]
pub struct DailyActivityRouteState {
    pub(crate) database: Option<Arc<PostgresStore>>,
    pub(crate) lookup: Option<Arc<UserLookup>>,
    pub(crate) repository: Option<Arc<dyn KeyActivityRepository>>,
}

impl DailyActivityRouteState {
    #[must_use]
    pub const fn new(
        database: Option<Arc<PostgresStore>>,
        lookup: Option<Arc<UserLookup>>,
    ) -> Self {
        Self {
            database,
            lookup,
            repository: None,
        }
    }

    #[cfg(any(test, feature = "testing"))]
    #[must_use]
    pub(crate) fn with_repository(mut self, repository: Arc<dyn KeyActivityRepository>) -> Self {
        self.repository = Some(repository);
        self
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
pub fn routes(resolver: &'static EntityScopeResolver, state: DailyActivityRouteState) -> Router {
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
                get(key_report).layer(Extension(report)),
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
                get(key_report).layer(Extension(report)),
            );
        }
    }
    router.with_state(state)
}
