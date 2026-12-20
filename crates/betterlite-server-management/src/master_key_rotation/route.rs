use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Extension, RawQuery, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use betterlite_db::encryption_scan::report::{MigrationReport, MigrationReportProjection};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::management_admins::scope::AdminCaller;
use betterlite_server_base::model_query::read_query;
use serde::Serialize;
use tokio_util::task::TaskTracker;

use super::service::MigrationService;
use crate::saml_entrypoints::error::internal_error;

pub(crate) const MIGRATE_PATH: &str = "/credentials/migrate-encryption";
pub(crate) const CHECK_PATH: &str = "/credentials/migrate-encryption/check";
const DRY_RUN_PARAM: &str = "dry_run";
const NO_API_KEY_MESSAGE: &str = "Authentication Error, No api key passed in.";
const BOOL_ISSUE_TYPE: &str = "bool_parsing";
const BOOL_ISSUE_MESSAGE: &str = "Input should be a valid boolean, unable to interpret input";
const SUCCESS: &str = "success";

struct RotationState<S> {
    service: Option<Arc<S>>,
}

impl<S> Clone for RotationState<S> {
    fn clone(&self) -> Self {
        Self {
            service: self.service.clone(),
        }
    }
}

// B1100 mounts the server's adapter through this router; None is LiteLLM's prisma_client is None.
pub fn routes<S>(service: Option<Arc<S>>) -> Router
where
    S: MigrationService + Send + Sync + 'static,
{
    Router::new()
        .route(MIGRATE_PATH, post(rotation_route::<S>))
        .route(CHECK_PATH, get(rotation_route::<S>))
        .with_state(RotationState { service })
}

#[derive(Serialize)]
struct TextDetail<'text> {
    error: &'text str,
}

#[derive(Serialize)]
struct DetailBody<'text> {
    detail: TextDetail<'text>,
}

#[derive(Serialize)]
struct AuthenticationDetail<'text> {
    message: &'text str,
    #[serde(rename = "type")]
    kind: &'text str,
    param: &'text str,
    code: &'text str,
}

#[derive(Serialize)]
struct AuthenticationBody<'text> {
    error: AuthenticationDetail<'text>,
}

#[derive(Serialize)]
struct QueryIssue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: [&'static str; 2],
    msg: &'static str,
}

#[derive(Serialize)]
struct QueryBody {
    detail: [QueryIssue; 1],
}

#[derive(Serialize)]
struct MigrateBody<'report> {
    status: &'static str,
    dry_run: bool,
    report: &'report MigrationReportProjection,
}

#[derive(Serialize)]
struct CheckBody<'report> {
    status: &'static str,
    report: &'report MigrationReportProjection,
}

enum Rotation {
    Migrate { dry_run: bool },
    Check,
}

// FastAPI authenticates, then validates the query, and only then runs the handler's admin check.
async fn rotation_route<S>(
    method: Method,
    State(state): State<RotationState<S>>,
    caller: Option<Extension<AuthContext>>,
    Extension(tasks): Extension<TaskTracker>,
    RawQuery(raw_query): RawQuery,
) -> Response
where
    S: MigrationService + Send + Sync,
{
    let Some(context) = caller else {
        return unauthenticated();
    };
    let rotation = if method == Method::POST {
        match decode_dry_run(raw_query.as_deref()) {
            Some(dry_run) => Rotation::Migrate { dry_run },
            None => return invalid_dry_run(),
        }
    } else {
        Rotation::Check
    };
    let admin = AdminCaller::from_principal(&context.0.principal);
    if !admin.proxy_admin {
        return forbidden();
    }
    let Some(service) = state.service.as_deref() else {
        return database_not_connected();
    };
    match rotation {
        Rotation::Migrate { dry_run } => service
            .migrate(dry_run, admin.user_id, &tasks)
            .await
            .map_or_else(
                |_| internal_error(),
                |report| respond_with_report(&report, Some(dry_run)),
            ),
        Rotation::Check => service.check(&tasks).await.map_or_else(
            |_| internal_error(),
            |report| respond_with_report(&report, None),
        ),
    }
}

// pydantic's accepted boolean words through the shared reader, with its own message for a refused one.
fn decode_dry_run(raw_query: Option<&str>) -> Option<bool> {
    read_query(raw_query, [DRY_RUN_PARAM])
        .ok()
        .map(|(_values, [dry_run])| dry_run)
}

fn respond_with_report(report: &MigrationReport, dry_run: Option<bool>) -> Response {
    let Ok(projection) = report.as_dict() else {
        return internal_error();
    };
    dry_run.map_or_else(
        || {
            (
                StatusCode::OK,
                Json(CheckBody {
                    status: SUCCESS,
                    report: &projection,
                }),
            )
                .into_response()
        },
        |flag| {
            (
                StatusCode::OK,
                Json(MigrateBody {
                    status: SUCCESS,
                    dry_run: flag,
                    report: &projection,
                }),
            )
                .into_response()
        },
    )
}

fn unauthenticated() -> Response {
    let body = AuthenticationBody {
        error: AuthenticationDetail {
            message: NO_API_KEY_MESSAGE,
            kind: "auth_error",
            param: "None",
            code: "401",
        },
    };
    (StatusCode::UNAUTHORIZED, Json(body)).into_response()
}

fn forbidden() -> Response {
    detail_error(
        StatusCode::FORBIDDEN,
        CommonProxyErrors::NotAllowedAccess.as_str(),
    )
}

fn database_not_connected() -> Response {
    detail_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        CommonProxyErrors::DbNotConnectedError.as_str(),
    )
}

fn detail_error(status: StatusCode, text: &str) -> Response {
    (
        status,
        Json(DetailBody {
            detail: TextDetail { error: text },
        }),
    )
        .into_response()
}

fn invalid_dry_run() -> Response {
    let body = QueryBody {
        detail: [QueryIssue {
            kind: BOOL_ISSUE_TYPE,
            loc: ["query", DRY_RUN_PARAM],
            msg: BOOL_ISSUE_MESSAGE,
        }],
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}
