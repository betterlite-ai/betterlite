use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use crate::routes::team_activity::routed::activity_repository;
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
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::envelope::DetailBody;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::user_activity::error::UserActivityError;
use betterlite_server_management::user_activity::get_user_daily_activity;
use betterlite_server_management::user_activity::metadata::{
    PostgresUserRows, UserMetadataResolver, UserRows, UserRowsFuture,
};
use betterlite_server_management::user_activity::pages::{
    PageFailure, UserActivityPageRequest, UserActivityPages,
};
use betterlite_server_management::user_activity::query::{self, QueryIssue, UserActivityQuery};
use betterlite_server_spend::daily_activity::pages::error::PagesError;
use betterlite_server_spend::daily_activity::pages::read::{
    DailyActivityPageRequest, EntityMetadataFuture, EntityMetadataResolver, PageCallbacks,
    get_daily_activity,
};
use betterlite_server_spend::daily_activity::pages::record::DailySpendRecord;
use betterlite_server_spend::daily_activity::recovery::scope::ScopeIds;
use serde::Serialize;

use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::lens_access::scope::caller_key;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, management_endpoint_wrapper, no_effect_deps,
};
use crate::state::ServerState;
use crate::state::shared::routed_stores;
use betterlite_logging::logging_metadata::exception::failure_facts;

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
        stores: routed_stores(&state),
    };
    Box::pin(wrapped(&auth, &query, &pages)).await
}

#[cfg_attr(test, mutants::skip)]
async fn wrapped(auth: &UserAPIKeyAuth, query: &UserActivityQuery, pages: &SpendPages) -> Response {
    let limits = ApiLimits::default();
    let body_settings = RequestBodySettings::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &effects, auth);
    let call = ManagementCall {
        function_name: FUNCTION,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(auth),
        parent_otel_span: None,
        http_request: None,
    };
    // an async block, not an async fn: ManagementFailure is past result_large_err's cap
    let handler = async move {
        let writer = pages.stores.as_ref().map(|stores| stores.writer.as_ref());
        get_user_daily_activity(writer, query, auth, pages)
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
    stores: Option<RoutedStores>,
}

impl UserActivityPages for SpendPages {
    type Page = DailySpendPage;

    fn page(
        &self,
        database: &PostgresStore,
        request: &UserActivityPageRequest,
        _users: UserMetadataResolver,
    ) -> impl Future<Output = Result<Self::Page, PageFailure>> + Send {
        let stores = self
            .stores
            .clone()
            .unwrap_or_else(|| RoutedStores::writer_only(Arc::new(database.clone())));
        async move {
            let repository = activity_repository(&stores);
            let users = Arc::new(PageUsers {
                stores,
                failure: Mutex::new(None),
            });
            let resolve = Arc::clone(&users).resolver();
            let daily_args = page_request(request, &resolve);
            let page = get_daily_activity(&repository, &daily_args)
                .await
                .map_err(page_failure)?;
            let failure = users
                .failure
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            failure.map_or(Ok(page), Err)
        }
    }
}

// The management service supplies a fixed-store resolver, but the page callback runs after both row queries.
struct PageUsers {
    stores: RoutedStores,
    failure: Mutex<Option<PageFailure>>,
}

impl PageUsers {
    fn resolver(self: Arc<Self>) -> impl Fn(&[DailySpendRecord]) -> EntityMetadataFuture {
        let users = UserMetadataResolver::new(self);
        move |records| {
            users.clone().resolve(
                records
                    .iter()
                    .map(|record| record.entity_id.clone())
                    .collect(),
            )
        }
    }
}

impl UserRows for PageUsers {
    fn users_by_id(&self, ids: &[String]) -> UserRowsFuture<'_> {
        let user_ids = ids.to_vec();
        Box::pin(async move {
            let rows = PostgresUserRows {
                store: self.stores.read_target().clone(),
            };
            // The callback can return only metadata, so forward lookup errors through the page result.
            rows.users_by_id(&user_ids).await.inspect_err(|error| {
                *self.failure.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(PageFailure::Failed {
                        message: error.to_string(),
                    });
            })
        })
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
        Json(DetailBody {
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
        Json(DetailBody { detail: issues }),
    )
        .into_response()
}

#[derive(Serialize)]
struct ErrorText {
    error: String,
}

mod tests;
