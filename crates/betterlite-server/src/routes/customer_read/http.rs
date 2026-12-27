use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use axum::extract::{Extension, MatchedPath, RawQuery, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_db::daily_activity_repository::DailyActivityRepository;
use betterlite_db::daily_activity_repository::database::PostgresDailyActivityDatabase;
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_server_management::customer_read::error::{
    CustomerActivityError, CustomerReadError,
};
use betterlite_server_management::customer_read::query::decode_info;
use betterlite_server_management::customer_read::scope::require_activity_admin;
use betterlite_server_management::customer_read::service::{end_user_info, list_end_users};
use betterlite_server_management::customer_read::store::PostgresCustomerReadStore;
use betterlite_server_management::customer_read::{
    CUSTOMER_READ_ROUTES, CustomerDailyActivityRequest, CustomerDailyActivityService,
    CustomerReadEndpoint, customer_daily_activity,
};
use betterlite_server_management::organization_activity::DailyActivityFailure;
use betterlite_server_spend::daily_activity::pages::error::PagesError;
use betterlite_server_spend::daily_activity::pages::metadata::EntityMetadata;
use betterlite_server_spend::daily_activity::pages::read::{
    DailyActivityPageRequest, PageCallbacks, get_daily_activity,
};
use betterlite_server_spend::daily_activity::recovery::reads::ProxyDailyActivityReads;
use betterlite_server_spend::daily_activity::recovery::repository::daily_activity_repository;
use betterlite_server_spend::daily_activity::recovery::scope::ScopeIds;
use chrono::{DateTime, Utc};
use deadpool_postgres::Client;
use indexmap::IndexMap;
use serde::Serialize;

use crate::auth::auth_identity::AuthContext;
use crate::caller_identity::caller_identity;
use crate::error_body::unauthenticated;

use super::error::{activity_error, info_list_error, internal_error};
use super::query::decode_activity;
use super::state::CustomerReadState;

const END_USER_ALIAS_FIELD: &str = "alias";

type SpendRepository<'db> = DailyActivityRepository<
    PostgresDailyActivityDatabase<'db>,
    ProxyDailyActivityReads,
    fn() -> DateTime<Utc>,
>;

// The legacy /end_user paths answer the same handler; the table marks which the schema may list.
pub(crate) fn mount(state: Arc<CustomerReadState>) -> Router {
    let mut router = Router::<Arc<CustomerReadState>>::new();
    for route in CUSTOMER_READ_ROUTES {
        router = router.route(route.path, get(read));
    }
    router.with_state(state)
}

async fn read(
    State(state): State<Arc<CustomerReadState>>,
    caller: Option<Extension<AuthContext>>,
    matched: MatchedPath,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let Some(route) = CUSTOMER_READ_ROUTES
        .into_iter()
        .find(|route| route.path == matched.as_str())
    else {
        return internal_error();
    };
    match route.endpoint {
        CustomerReadEndpoint::Info => info_response(&state, raw_query.as_deref()).await,
        CustomerReadEndpoint::List => list_response(&state, &context).await,
        CustomerReadEndpoint::DailyActivity => {
            daily_activity_response(&state, &context, raw_query.as_deref()).await
        }
    }
}

async fn info_response(state: &CustomerReadState, raw_query: Option<&str>) -> Response {
    let end_user_id = match decode_info(raw_query) {
        Ok(end_user_id) => end_user_id,
        Err(error) => return error.into_response(),
    };
    let store = state
        .database
        .as_ref()
        .map(|stores| PostgresCustomerReadStore {
            store: stores.writer.as_ref(),
        });
    let outcome = end_user_info(store.as_ref(), &end_user_id).await;
    read_json(state, outcome)
}

async fn list_response(state: &CustomerReadState, context: &AuthContext) -> Response {
    let role = match caller_role(context, "the customer read caller could not be read") {
        Ok(role) => role,
        Err(response) => return *response,
    };
    let store = state
        .database
        .as_ref()
        .map(|stores| PostgresCustomerReadStore {
            store: stores.writer.as_ref(),
        });
    let outcome = list_end_users(store.as_ref(), role.as_deref()).await;
    read_json(state, outcome)
}

fn read_json<T>(state: &CustomerReadState, outcome: Result<T, CustomerReadError>) -> Response
where
    T: Serialize,
{
    match outcome {
        Ok(body) => Json(body).into_response(),
        Err(error) => info_list_error(state, &error),
    }
}

fn caller_role(
    context: &AuthContext,
    message: &'static str,
) -> Result<Option<String>, Box<Response>> {
    match caller_identity(&context.principal) {
        Ok(identity) => Ok(identity.user_role),
        Err(error) => {
            tracing::warn!(error = %error, "{message}");
            Err(Box::new(internal_error()))
        }
    }
}

async fn daily_activity_response(
    state: &CustomerReadState,
    context: &AuthContext,
    raw_query: Option<&str>,
) -> Response {
    let role = match caller_role(context, "the customer activity caller could not be read") {
        Ok(role) => role,
        Err(response) => return *response,
    };
    let requested = match decode_activity(raw_query) {
        Ok(query) => query,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_activity_admin(role.as_deref()) {
        return activity_error(&error);
    }
    let Some(stores) = state.database.as_ref() else {
        return activity_error(&CustomerActivityError::DatabaseNotConnected);
    };
    let (writer, reader) = match stores.sessions().await {
        Ok(opened) => opened,
        Err(error) => {
            tracing::warn!(error = %error, "the customer activity database is unavailable");
            return internal_error();
        }
    };
    let repository = activity_repository(&stores.writer, &writer, reader.as_ref());
    let activity = SpendCustomerActivity {
        repository: &repository,
    };
    let read_store = PostgresCustomerReadStore {
        store: stores.writer.as_ref(),
    };
    match customer_daily_activity(Some(&read_store), role.as_deref(), requested, &activity).await {
        Ok(page) => Json(page).into_response(),
        Err(error) => activity_error(&error),
    }
}

#[cfg_attr(test, mutants::skip)]
fn activity_repository<'db>(
    store: &'db PostgresStore,
    writer: &'db Client,
    reader: Option<&'db Client>,
) -> SpendRepository<'db> {
    daily_activity_repository(
        PostgresDailyActivityDatabase { writer, reader },
        PostgresStore::clone(store),
        Arc::new(SpendLogHistory::default()),
    )
}

struct SpendCustomerActivity<'db> {
    repository: &'db SpendRepository<'db>,
}

impl CustomerDailyActivityService for SpendCustomerActivity<'_> {
    fn customer_page(
        &self,
        request: CustomerDailyActivityRequest,
    ) -> impl Future<Output = Result<DailySpendPage, DailyActivityFailure>> + Send {
        spend_customer_page(self.repository, request)
    }
}

#[cfg_attr(test, mutants::skip)]
async fn spend_customer_page(
    repository: &SpendRepository<'_>,
    request: CustomerDailyActivityRequest,
) -> Result<DailySpendPage, DailyActivityFailure> {
    let entity_metadata = customer_metadata(&request.entity_metadata);
    let page_request = DailyActivityPageRequest {
        table: request.table,
        entity_id_field: request.entity_id_field,
        entity_id: request.entity_ids.map(ScopeIds::Many),
        exclude_entity_ids: request.exclude_entity_ids,
        start_date: request.filters.start_date.as_deref(),
        end_date: request.filters.end_date.as_deref(),
        model: request.filters.model.as_deref(),
        api_key: request.filters.api_key.map(ScopeIds::One),
        page: request.filters.page,
        page_size: request.filters.page_size,
        timezone_offset_minutes: None,
        include_current_utc_day: false,
        entity_metadata: Some(&entity_metadata),
        callbacks: PageCallbacks::default(),
    };
    get_daily_activity(repository, &page_request)
        .await
        .map_err(|error| pages_failure(&error))
}

fn pages_failure(error: &PagesError) -> DailyActivityFailure {
    match error {
        PagesError::DateRange(range) => DailyActivityFailure::InvalidDate {
            reason: range.reason.clone(),
        },
        PagesError::Scope(_)
        | PagesError::Repository(_)
        | PagesError::Date { .. }
        | PagesError::Overflow
        | PagesError::Task { .. }
        | PagesError::TaskMissing => DailyActivityFailure::Failed {
            message: error.to_string(),
        },
    }
}

// the entity_metadata_field get_daily_activity receives: end_user_id -> {alias}
fn customer_metadata(metadata: &BTreeMap<String, Option<String>>) -> EntityMetadata {
    let mut entity_metadata = EntityMetadata::new();
    for (end_user_id, alias) in metadata {
        let mut fields = IndexMap::new();
        let stored = alias
            .as_ref()
            .map_or(DecisionJson::Null, |text| DecisionJson::Text(text.clone()));
        fields.insert(END_USER_ALIAS_FIELD.to_owned(), stored);
        entity_metadata.insert(end_user_id.clone(), fields);
    }
    entity_metadata
}
