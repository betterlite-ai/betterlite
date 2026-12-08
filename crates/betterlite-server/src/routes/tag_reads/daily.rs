use std::sync::Arc;

use async_trait::async_trait;
use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;
use betterlite_db::daily_activity_repository::database::PostgresDailyActivityDatabase;
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::organization_activity::DailyActivityFailure;
use betterlite_server_management::tag_reads::ports::{TagDailyActivity, TagDailyActivityRequest};
use betterlite_server_management::tag_reads::scope::TagApiKeyFilter;
use betterlite_server_spend::daily_activity::pages::error::PagesError;
use betterlite_server_spend::daily_activity::pages::read::{
    DailyActivityPageRequest, PageCallbacks, get_daily_activity,
};
use betterlite_server_spend::daily_activity::recovery::repository::daily_activity_repository;
use betterlite_server_spend::daily_activity::recovery::scope::ScopeIds;

// get_tag_daily_activity passes entity_id_field="tag" for litellm_dailytagspend.
const TAG_ID_FIELD: &str = "tag";

// B3091's get_daily_activity over the writer the CLI resolved; the port keeps the spend crate out of management.
pub(crate) struct DatabaseTagDailyActivity {
    store: Arc<PostgresStore>,
}

impl DatabaseTagDailyActivity {
    pub(crate) fn new(store: Arc<PostgresStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl TagDailyActivity for DatabaseTagDailyActivity {
    async fn daily_activity(
        &self,
        request: TagDailyActivityRequest,
    ) -> Result<DailySpendPage, DailyActivityFailure> {
        let session = self
            .store
            .session()
            .await
            .map_err(|error| DailyActivityFailure::Failed {
                message: format!("Failed to fetch analytics: {error}"),
            })?;
        let repository = daily_activity_repository(
            PostgresDailyActivityDatabase {
                writer: &session,
                reader: Some(&session),
            },
            (*self.store).clone(),
            Arc::new(SpendLogHistory::default()),
        );
        let TagDailyActivityRequest {
            tags,
            start_date,
            end_date,
            model,
            api_key,
            page,
            page_size,
        } = request;
        let api_key = match api_key {
            TagApiKeyFilter::Requested(None) => None,
            TagApiKeyFilter::Requested(Some(key)) => Some(ScopeIds::One(key)),
            TagApiKeyFilter::Keys(keys) => Some(ScopeIds::Many(keys)),
        };
        let page_request = DailyActivityPageRequest {
            table: DailyActivityTable::Tag,
            entity_id_field: TAG_ID_FIELD,
            entity_id: tags.map(ScopeIds::Many),
            exclude_entity_ids: Vec::new(),
            start_date: start_date.as_deref(),
            end_date: end_date.as_deref(),
            model: model.as_deref(),
            api_key,
            page,
            page_size,
            timezone_offset_minutes: None,
            include_current_utc_day: false,
            entity_metadata: None,
            callbacks: PageCallbacks::default(),
        };
        // get_daily_activity's except block wraps every failure; only its explicit date range stays a bare reason.
        get_daily_activity(&repository, &page_request)
            .await
            .map_err(|error| match error {
                PagesError::DateRange(range) => DailyActivityFailure::InvalidDate {
                    reason: range.reason,
                },
                other @ (PagesError::Scope(_)
                | PagesError::Repository(_)
                | PagesError::Date { .. }
                | PagesError::Overflow
                | PagesError::Task { .. }
                | PagesError::TaskMissing) => DailyActivityFailure::Failed {
                    message: format!("Failed to fetch analytics: {other}"),
                },
            })
    }
}
