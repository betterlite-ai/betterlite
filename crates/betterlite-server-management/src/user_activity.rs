pub mod error;
pub mod metadata;
pub mod pages;
pub mod query;

mod tests;

use std::sync::{Arc, PoisonError};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::postgres_store::session::PostgresStore;

use self::error::{UserActivityError, scope_failure};
use self::metadata::{PostgresUserRows, UserMetadataResolver};
use self::pages::{PageFailure, UserActivityPageRequest, UserActivityPages};
use self::query::UserActivityQuery;
// ast-grep-ignore: no-long-names
use crate::user_activity_scope::resolve_user_daily_activity_entity_ids;

pub async fn get_user_daily_activity<Pages>(
    database: Option<&PostgresStore>,
    query: &UserActivityQuery,
    auth: &UserAPIKeyAuth,
    pages: &Pages,
) -> Result<Pages::Page, UserActivityError>
where
    Pages: UserActivityPages,
{
    let Some(database) = database else {
        return Err(UserActivityError::DatabaseNotConnected);
    };
    let (Some(start_date), Some(end_date)) = (&query.start_date, &query.end_date) else {
        return Err(UserActivityError::MissingDates);
    };
    // ast-grep-ignore: no-long-names
    let entity_ids = resolve_user_daily_activity_entity_ids(query.user_id.as_deref(), auth)
        .map_err(scope_failure)?;
    let request = UserActivityPageRequest {
        entity_ids,
        start_date: start_date.clone(),
        end_date: end_date.clone(),
        model: query.model.clone(),
        api_key_hash: query.api_key_hash.clone(),
        page: query.page,
        page_size: query.page_size,
        timezone_offset_minutes: query.timezone,
        include_current_utc_day: query.include_current_utc_day,
    };
    let users = UserMetadataResolver::new(Arc::new(PostgresUserRows {
        store: database.clone(),
    }));
    let resolved = pages.page(database, &request, users.clone()).await;
    let page = page_or_error(resolved)?;
    record_failure(&users, page)
}

fn page_or_error<Page>(resolved: Result<Page, PageFailure>) -> Result<Page, UserActivityError> {
    match resolved {
        Ok(page) => Ok(page),
        Err(PageFailure::Public(error)) => Err(UserActivityError::Public {
            status_code: error.status_code,
            error: error.detail.error,
        }),
        Err(PageFailure::Failed { message }) => {
            tracing::error!("/spend/daily/analytics: Exception occured - {message}");
            Err(UserActivityError::Analytics { message })
        }
    }
}

fn record_failure<Page>(
    users: &UserMetadataResolver,
    page: Page,
) -> Result<Page, UserActivityError> {
    let failure = users
        .failure
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    match failure {
        Some(message) => {
            tracing::error!("/spend/daily/analytics: Exception occured - {message}");
            Err(UserActivityError::Analytics { message })
        }
        None => Ok(page),
    }
}
