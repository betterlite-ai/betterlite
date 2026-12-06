use std::future::Future;
use std::sync::Arc;

use axum::extract::{Extension, RawQuery};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_analytics::canonical_date::{PublicFailure, raise_public};
use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;
use betterlite_db::daily_activity_repository::database::PostgresDailyActivityDatabase;
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::user_activity::error::UserActivityError;
use betterlite_server_management::user_activity::get_user_daily_activity;
use betterlite_server_management::user_activity::metadata::UserMetadataResolver;
use betterlite_server_management::user_activity::pages::{
    PageFailure, UserActivityPageRequest, UserActivityPages,
};
use betterlite_server_management::user_activity::query::{self, QueryIssue, UserActivityQuery};
use betterlite_server_spend::daily_activity::pages::error::PagesError;
use betterlite_server_spend::daily_activity::pages::read::{
    DailyActivityPageRequest, EntityMetadataResolver, PageCallbacks, get_daily_activity,
};
use betterlite_server_spend::daily_activity::pages::record::DailySpendRecord;
use betterlite_server_spend::daily_activity::recovery::repository::daily_activity_repository;
use betterlite_server_spend::daily_activity::recovery::scope::ScopeIds;
use serde::Serialize;

use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::error_handlers::request::failure_facts;
use crate::lens_access::scope::caller_key;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::state::ServerState;

const PATH: &str = "/user/daily/activity";
const FUNCTION: &str = "get_user_daily_activity";

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(_state: &Arc<ServerState>) -> Router {
    // user_api_key_auth has no layer here: the handler rejects a caller that carries no AuthContext
    Router::new().route(PATH, get(user_activity))
}

#[cfg_attr(test, mutants::skip)]
async fn user_activity(
    Extension(state): Extension<Arc<ServerState>>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let query = match query::decode(raw_query.as_deref()) {
        Ok(query) => query,
        Err(issues) => return validation(issues.0),
    };
    let auth = match caller_key(&context.principal) {
        Ok(auth) => auth,
        Err(error) => {
            return render(&UserActivityError::Internal {
                message: error.to_string(),
            });
        }
    };
    let pages = SpendPages {
        history: Arc::new(SpendLogHistory::default()),
    };
    Box::pin(wrapped(&state, &auth, &query, &pages)).await
}

#[cfg_attr(test, mutants::skip)]
async fn wrapped(
    state: &Arc<ServerState>,
    auth: &UserAPIKeyAuth,
    query: &UserActivityQuery,
    pages: &SpendPages,
) -> Response {
    let default_auth = match default_management_auth(Some(auth)) {
        Ok(default_auth) => default_auth,
        Err(error) => {
            return render(&UserActivityError::Internal {
                message: error.to_string(),
            });
        }
    };
    let limits = ApiLimits::default();
    let body_settings = RequestBodySettings::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &effects, &default_auth);
    let call = management_call(auth);
    // an async block, not an async fn: ManagementFailure is past result_large_err's cap
    let handler = async move {
        let database = cli_writer_store(state);
        get_user_daily_activity(database.as_deref(), query, auth, pages)
            .await
            .map_err(management_failure)
    };
    let result = management_endpoint_wrapper::<
        DailySpendPage,
        UserActivityError,
        _,
        NoEffects,
        NoEffects,
        NoEffects,
    >(call, deps, handler);
    finish(Box::pin(result).await)
}

#[cfg_attr(test, mutants::skip)]
fn management_call(auth: &UserAPIKeyAuth) -> ManagementCall<'_> {
    ManagementCall {
        function_name: FUNCTION,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(auth),
        parent_otel_span: None,
        http_request: None,
    }
}

#[cfg_attr(test, mutants::skip)]
fn management_failure(error: UserActivityError) -> ManagementFailure<UserActivityError> {
    ManagementFailure {
        exception: failure_facts(
            "HTTPException",
            error.to_string(),
            Some(error.status_code()),
        ),
        error,
    }
}

#[cfg_attr(test, mutants::skip)]
fn finish(result: Result<DailySpendPage, UserActivityError>) -> Response {
    match result {
        Ok(page) => Json(page).into_response(),
        Err(error) => render(&error),
    }
}

struct SpendPages {
    history: Arc<SpendLogHistory>,
}

impl UserActivityPages for SpendPages {
    type Page = DailySpendPage;

    fn page(
        &self,
        database: &PostgresStore,
        request: &UserActivityPageRequest,
        users: UserMetadataResolver,
    ) -> impl Future<Output = Result<Self::Page, PageFailure>> + Send {
        let history = Arc::clone(&self.history);
        let store = database.clone();
        async move {
            let client = store.session().await.map_err(|error| PageFailure::Failed {
                message: error.to_string(),
            })?;
            let repository = daily_activity_repository(
                PostgresDailyActivityDatabase {
                    writer: &client,
                    reader: None,
                },
                store,
                history,
            );
            let resolve = move |records: &[DailySpendRecord]| {
                users.clone().resolve(
                    records
                        .iter()
                        .map(|record| record.entity_id.clone())
                        .collect(),
                )
            };
            let daily_args = page_request(request, &resolve);
            get_daily_activity(&repository, &daily_args)
                .await
                .map_err(page_failure)
        }
    }
}

fn page_request<'text>(
    request: &'text UserActivityPageRequest,
    resolve: &'text EntityMetadataResolver,
) -> DailyActivityPageRequest<'text> {
    DailyActivityPageRequest {
        table: DailyActivityTable::User,
        entity_id_field: "user_id",
        entity_id: request.entity_ids.clone().map(ScopeIds::Many),
        exclude_entity_ids: Vec::new(),
        start_date: Some(&request.start_date),
        end_date: Some(&request.end_date),
        model: request.model.as_deref(),
        api_key: request.api_key_hash.clone().map(ScopeIds::One),
        page: request.page,
        page_size: request.page_size,
        timezone_offset_minutes: request.timezone_offset_minutes,
        include_current_utc_day: request.include_current_utc_day,
        entity_metadata: None,
        callbacks: PageCallbacks {
            metadata_metrics: None,
            resolve_entity_metadata: Some(resolve),
        },
    }
}

#[cfg_attr(test, mutants::skip)]
fn page_failure(error: PagesError) -> PageFailure {
    match error {
        PagesError::DateRange(range) => {
            PageFailure::Public(raise_public(PublicFailure::InvalidDateRange(range)))
        }
        failure @ (PagesError::Scope(_)
        | PagesError::Repository(_)
        | PagesError::Date { .. }
        | PagesError::Overflow
        | PagesError::Task { .. }
        | PagesError::TaskMissing) => PageFailure::Failed {
            message: failure.to_string(),
        },
    }
}

#[cfg_attr(test, mutants::skip)]
fn render(error: &UserActivityError) -> Response {
    let status =
        StatusCode::from_u16(error.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(ErrorBody {
            detail: ErrorText {
                error: error.to_string(),
            },
        }),
    )
        .into_response()
}

#[cfg_attr(test, mutants::skip)]
fn validation(issues: Vec<QueryIssue>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody { detail: issues }),
    )
        .into_response()
}

#[derive(Serialize)]
struct ErrorBody {
    detail: ErrorText,
}

#[derive(Serialize)]
struct ErrorText {
    error: String,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: Vec<QueryIssue>,
}
