use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::Extension;
use axum::extract::RawQuery;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use axum::response::Response;
use axum::routing::get;
use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::daily_activity_repository::DailyActivityRepository;
use betterlite_db::daily_activity_repository::database::PostgresDailyActivityDatabase;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_server_management::organization_activity::DailyActivityFailure;
use betterlite_server_management::organization_activity::DailyActivityRequest;
use betterlite_server_management::organization_activity::DailyActivityService;
use betterlite_server_management::organization_activity::OrganizationActivityQuery;
use betterlite_server_management::organization_activity::error::OrganizationActivityError;
use betterlite_server_management::organization_activity::organization_daily_activity;
use betterlite_server_management::organization_activity::query::InvalidPaginationParameter;
use betterlite_server_management::organization_activity::query::decode;
use betterlite_server_management::organization_activity::scope::OrganizationActivityCaller;
use betterlite_server_management::organization_activity::store::PostgresActivityStore;
use betterlite_server_spend::daily_activity::pages::error::PagesError;
use betterlite_server_spend::daily_activity::pages::metadata::EntityMetadata;
use betterlite_server_spend::daily_activity::pages::read::DailyActivityPageRequest;
use betterlite_server_spend::daily_activity::pages::read::PageCallbacks;
use betterlite_server_spend::daily_activity::pages::read::get_daily_activity;
use betterlite_server_spend::daily_activity::recovery::reads::ProxyDailyActivityReads;
use betterlite_server_spend::daily_activity::recovery::repository::daily_activity_repository;
use betterlite_server_spend::daily_activity::recovery::scope::ScopeIds;
use chrono::{DateTime, Utc};
use deadpool_postgres::Client;
use indexmap::IndexMap;
use serde::Serialize;

use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::caller_identity::caller_identity;
use crate::error_body::json_error;
use crate::management_guards::caller::caller_has_admin_view;
use crate::spend::totals::responses::detail_error;
use crate::state::ServerState;
use crate::tracing_routes::router::unauthenticated;

const ORGANIZATION_ACTIVITY_PATH: &str = "/organization/daily/activity";
const ORGANIZATION_ALIAS_FIELD: &str = "organization_alias";

mod tests;

type SpendRepository<'db> = DailyActivityRepository<
    PostgresDailyActivityDatabase<'db>,
    ProxyDailyActivityReads,
    fn() -> DateTime<Utc>,
>;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route(ORGANIZATION_ACTIVITY_PATH, get(daily_activity))
        .with_state(cli_writer_store(state))
}

#[derive(Serialize)]
struct ValidationIssue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: [&'static str; 2],
    msg: &'static str,
    input: String,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: Vec<ValidationIssue>,
}

async fn daily_activity(
    State(database): State<Option<Arc<PostgresStore>>>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let requested = match decode(raw_query.as_deref()) {
        Ok(requested) => requested,
        Err(invalid) => return invalid_pagination(&invalid.issues),
    };
    let Some(store) = database else {
        return database_missing();
    };
    respond(store, &context, requested).await
}

async fn respond(
    store: Arc<PostgresStore>,
    context: &AuthContext,
    requested: OrganizationActivityQuery,
) -> Response {
    let identity = match caller_identity(&context.principal) {
        Ok(identity) => identity,
        Err(error) => {
            tracing::warn!(error = %error, "the organization activity caller could not be read");
            return internal_error();
        }
    };
    let availability = Availability::default();
    let prisma = PrismaClient {
        writer: store.as_ref(),
        reader: store.as_ref(),
        availability: &availability,
    };
    let scope_store = PostgresActivityStore { client: prisma };
    let session = match store.session().await {
        Ok(session) => session,
        Err(error) => {
            tracing::warn!(error = %error, "the organization activity database is unavailable");
            return internal_error();
        }
    };
    let repository = activity_repository(store.as_ref(), &session);
    let activity = SpendDailyActivity {
        repository: &repository,
    };
    let caller = OrganizationActivityCaller {
        user_id: identity.user_id.as_deref(),
        admin_view: caller_has_admin_view(&context.principal),
    };
    match organization_daily_activity(Some(&scope_store), caller, requested, &activity).await {
        Ok(page) => Json(page).into_response(),
        Err(error) => activity_error(error),
    }
}

#[cfg_attr(test, mutants::skip)]
fn activity_repository<'db>(
    store: &'db PostgresStore,
    session: &'db Client,
) -> SpendRepository<'db> {
    daily_activity_repository(
        PostgresDailyActivityDatabase {
            writer: session,
            reader: Some(session),
        },
        PostgresStore::clone(store),
        Arc::new(SpendLogHistory::default()),
    )
}

fn database_missing() -> Response {
    detail_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        CommonProxyErrors::DbNotConnectedError.as_str(),
    )
}

fn activity_error(error: OrganizationActivityError) -> Response {
    match error {
        OrganizationActivityError::DatabaseNotConnected => database_missing(),
        forbidden @ OrganizationActivityError::Forbidden { .. } => {
            detail_error(StatusCode::FORBIDDEN, &forbidden.to_string())
        }
        OrganizationActivityError::Activity(DailyActivityFailure::InvalidDate { reason }) => {
            detail_error(StatusCode::BAD_REQUEST, &reason)
        }
        other @ (OrganizationActivityError::Database(_)
        | OrganizationActivityError::Organizations(_)
        | OrganizationActivityError::Activity(DailyActivityFailure::Failed { .. })) => {
            tracing::warn!(error = %other, "the organization daily activity read failed");
            internal_error()
        }
    }
}

fn invalid_pagination(issues: &[InvalidPaginationParameter]) -> Response {
    let detail = issues
        .iter()
        .map(|issue| ValidationIssue {
            kind: "int_parsing",
            loc: ["query", issue.parameter],
            msg: "Input should be a valid integer, unable to parse string as an integer",
            input: issue.input.clone(),
        })
        .collect();
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody { detail }),
    )
        .into_response()
}

fn internal_error() -> Response {
    json_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Internal server error",
        "internal_server_error",
        "500",
    )
}

struct SpendDailyActivity<'db> {
    repository: &'db SpendRepository<'db>,
}

impl DailyActivityService for SpendDailyActivity<'_> {
    fn daily_activity(
        &self,
        request: DailyActivityRequest,
    ) -> impl Future<Output = Result<DailySpendPage, DailyActivityFailure>> + Send {
        spend_daily_activity(self.repository, request)
    }
}

#[cfg_attr(test, mutants::skip)]
async fn spend_daily_activity(
    repository: &SpendRepository<'_>,
    request: DailyActivityRequest,
) -> Result<DailySpendPage, DailyActivityFailure> {
    let entity_metadata = organization_metadata(&request.organization_metadata);
    let page_request = DailyActivityPageRequest {
        table: request.table,
        entity_id_field: request.entity_id_field,
        entity_id: request.entity_ids.map(ScopeIds::Many),
        exclude_entity_ids: request.exclude_entity_ids,
        start_date: request.start_date.as_deref(),
        end_date: request.end_date.as_deref(),
        model: request.model.as_deref(),
        api_key: request.api_key.map(ScopeIds::One),
        page: request.page,
        page_size: request.page_size,
        timezone_offset_minutes: None,
        include_current_utc_day: false,
        entity_metadata: Some(&entity_metadata),
        callbacks: PageCallbacks::default(),
    };
    get_daily_activity(repository, &page_request)
        .await
        .map_err(pages_failure)
}

fn pages_failure(error: PagesError) -> DailyActivityFailure {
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
            message: other.to_string(),
        },
    }
}

// the entity_metadata_field LiteLLM hands get_daily_activity: organization_id -> {organization_alias}
fn organization_metadata(metadata: &BTreeMap<String, Option<String>>) -> EntityMetadata {
    metadata
        .iter()
        .map(|(organization_id, alias)| {
            let mut fields = IndexMap::new();
            let alias_value = alias
                .as_ref()
                .map_or(DecisionJson::Null, |text| DecisionJson::Text(text.clone()));
            fields.insert(String::from(ORGANIZATION_ALIAS_FIELD), alias_value);
            (organization_id.clone(), fields)
        })
        .collect()
}
