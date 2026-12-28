use std::sync::Arc;

use async_trait::async_trait;
use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;
use betterlite_db::daily_activity_repository::database::PostgresDailyActivityDatabase;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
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

// B3091's get_daily_activity over the routed stores; the port keeps the spend crate out of management.
pub(crate) struct DatabaseTagDailyActivity {
    pub(crate) stores: RoutedStores,
}

#[async_trait]
impl TagDailyActivity for DatabaseTagDailyActivity {
    async fn daily_activity(
        &self,
        request: TagDailyActivityRequest,
    ) -> Result<DailySpendPage, DailyActivityFailure> {
        let (writer, reader) =
            self.stores
                .sessions()
                .await
                .map_err(|error| DailyActivityFailure::Failed {
                    message: format!("Failed to fetch analytics: {error}"),
                })?;
        let repository = daily_activity_repository(
            PostgresDailyActivityDatabase {
                writer: &writer,
                reader: reader.as_ref(),
            },
            self.stores.writer.as_ref().clone(),
            Arc::new(SpendLogHistory::default()),
        );
        let page_request = daily_page_request(&request);
        get_daily_activity(&repository, &page_request)
            .await
            .map_err(activity_failure)
    }
}

// get_tag_daily_activity passes the split tags as entity_id, the key filter and pydantic's page defaults.
fn daily_page_request(request: &TagDailyActivityRequest) -> DailyActivityPageRequest<'_> {
    DailyActivityPageRequest {
        table: DailyActivityTable::Tag,
        entity_id_field: TAG_ID_FIELD,
        entity_id: request.tags.clone().map(ScopeIds::Many),
        exclude_entity_ids: Vec::new(),
        start_date: request.start_date.as_deref(),
        end_date: request.end_date.as_deref(),
        model: request.model.as_deref(),
        api_key: key_scope(&request.api_key),
        page: request.page,
        page_size: request.page_size,
        timezone_offset_minutes: None,
        include_current_utc_day: false,
        entity_metadata: None,
        callbacks: PageCallbacks::default(),
    }
}

fn key_scope(api_key: &TagApiKeyFilter) -> Option<ScopeIds> {
    match api_key {
        TagApiKeyFilter::Requested(None) => None,
        TagApiKeyFilter::Requested(Some(key)) => Some(ScopeIds::One(key.clone())),
        TagApiKeyFilter::Keys(keys) => Some(ScopeIds::Many(keys.clone())),
    }
}

// get_daily_activity's except block wraps every failure; only its explicit date range stays a bare reason.
fn activity_failure(error: PagesError) -> DailyActivityFailure {
    match error {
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
    }
}
