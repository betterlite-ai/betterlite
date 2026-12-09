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

#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::Router;
use axum::extract::Extension;
use axum::routing::get;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_db::postgres_store::session::PostgresStore;

use self::handlers::{cache_leakage_keys, key_page, model_top_keys};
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

// The routes one resolver answers, in LiteLLM's per-prefix order: key page, model leaders and, for the user entity, cache leakage
pub fn routes(resolver: &'static EntityScopeResolver, state: DailyActivityRouteState) -> Router {
    let mut router: Router<DailyActivityRouteState> = Router::new();
    for prefix in resolver.route_prefixes {
        let aggregated = format!("{prefix}/daily/activity/aggregated");
        router = router
            .route(
                &format!("{aggregated}/keys"),
                get(key_page).layer(Extension(*resolver)),
            )
            .route(
                &format!("{aggregated}/model_top_keys"),
                get(model_top_keys).layer(Extension(*resolver)),
            );
        if resolver.operation_names.cache_leakage_keys.is_some() {
            router = router.route(
                &format!("{aggregated}/cache_leakage_keys"),
                get(cache_leakage_keys).layer(Extension(*resolver)),
            );
        }
    }
    router.with_state(state)
}
