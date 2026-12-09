use std::sync::Arc;

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_analytics::canonical_date::PublicError;
use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_db::daily_activity_contracts::DailyActivityScope;
use betterlite_db::daily_activity_repository::DailyActivityRepositoryError;
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::proxy_helpers::checks::ProxyCheckError;

use crate::daily_activity::rollups::{EntityMetadata, get_daily_activity_aggregated};
use crate::daily_activity_common::dependencies::{
    DailyActivityDependencies, daily_activity_dependencies,
};

use super::error::{RouteError, dependency_failure};

// what B8482 hands the routes: the writer pool and the user lookup, plus a reporter only tests can replace
#[derive(Clone)]
pub struct AggregateActivityState {
    pub(super) database: Option<Arc<PostgresStore>>,
    pub(super) lookup: Option<Arc<UserLookup>>,
    reporter: Option<Arc<dyn ActivityReports>>,
    history: Arc<SpendLogHistory>,
}

impl AggregateActivityState {
    #[must_use]
    pub fn new(database: Option<Arc<PostgresStore>>, lookup: Option<Arc<UserLookup>>) -> Self {
        Self {
            database,
            lookup,
            reporter: None,
            history: Arc::new(SpendLogHistory::default()),
        }
    }

    #[cfg(any(test, feature = "testing"))]
    #[must_use]
    pub fn with_reporter(mut self, reporter: Arc<dyn ActivityReports>) -> Self {
        self.reporter = Some(reporter);
        self
    }
}

// the two reads the routes make, object-safe so a test can hand in a fake where production hands in the repository
#[async_trait]
pub trait ActivityReports: Send + Sync {
    async fn aggregated(
        &self,
        scope: &DailyActivityScope,
        entity_metadata: Option<&EntityMetadata>,
        include_entity_breakdown: bool,
        api_key_limit: i64,
    ) -> Result<DailySpendPage, PublicError>;

    async fn search_keys(
        &self,
        scope: &DailyActivityScope,
        search: &str,
        limit: i64,
    ) -> Result<Vec<String>, DailyActivityRepositoryError>;
}

#[async_trait]
impl ActivityReports for DailyActivityDependencies {
    async fn aggregated(
        &self,
        scope: &DailyActivityScope,
        entity_metadata: Option<&EntityMetadata>,
        include_entity_breakdown: bool,
        api_key_limit: i64,
    ) -> Result<DailySpendPage, PublicError> {
        get_daily_activity_aggregated(
            &self.repository,
            scope,
            entity_metadata,
            include_entity_breakdown,
            api_key_limit,
        )
        .await
    }

    async fn search_keys(
        &self,
        scope: &DailyActivityScope,
        search: &str,
        limit: i64,
    ) -> Result<Vec<String>, DailyActivityRepositoryError> {
        self.repository.search_keys(scope, search, limit).await
    }
}

// get_daily_activity_aggregated already answers its own 500, so its PublicError travels to the route unchanged
pub(super) enum ReportSource<'state> {
    Given(&'state dyn ActivityReports),
    Database(DailyActivityDependencies),
}

impl ReportSource<'_> {
    pub(super) fn as_reports(&self) -> &dyn ActivityReports {
        match self {
            Self::Given(reports) => *reports,
            Self::Database(dependencies) => dependencies,
        }
    }
}

// get_daily_activity_prisma_client and get_daily_activity_repository: the database handle is checked before any parameter
pub(super) fn dependencies(
    state: &AggregateActivityState,
) -> Result<(ReportSource<'_>, &UserLookup), RouteError> {
    let reports = report_source(state)?;
    let Some(lookup) = state.lookup.as_deref() else {
        return Err(RouteError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
        });
    };
    Ok((reports, lookup))
}

fn report_source(state: &AggregateActivityState) -> Result<ReportSource<'_>, RouteError> {
    if let Some(reports) = state.reporter.as_deref() {
        return Ok(ReportSource::Given(reports));
    }
    let store = state.database.as_ref().map_or_else(
        || PostgresStore { pool: None },
        |database| database.as_ref().clone(),
    );
    let daily =
        daily_activity_dependencies(state.database.as_ref(), store, Arc::clone(&state.history))
            .map_err(dependency_failure)?;
    Ok(ReportSource::Database(daily))
}
