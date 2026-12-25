use std::future::Future;

use betterlite_analytics::canonical_date::PublicError;
use betterlite_db::postgres_store::session::PostgresStore;
use serde::Serialize;

use super::metadata::UserMetadataResolver;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserActivityPageRequest {
    pub entity_ids: Option<Vec<String>>,
    pub start_date: String,
    pub end_date: String,
    pub model: Option<String>,
    pub api_key_hash: Option<String>,
    pub page: i64,
    pub page_size: i64,
    pub timezone_offset_minutes: Option<i64>,
    pub include_current_utc_day: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageFailure {
    Public(PublicError),
    Failed { message: String },
}

pub trait UserActivityPages: Send + Sync {
    type Page: Serialize + Send + Sync;

    fn page(
        &self,
        database: &PostgresStore,
        request: &UserActivityPageRequest,
        users: UserMetadataResolver,
    ) -> impl Future<Output = Result<Self::Page, PageFailure>> + Send;
}
