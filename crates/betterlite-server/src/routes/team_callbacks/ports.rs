use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::extract::RawPathParams;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_config::sections::audit_events::Settings as AuditPolicy;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::table::TokenValue;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::table_ops::columns::TeamColumn;
use betterlite_db::team_repository::decoder::decode_team_record;
use betterlite_db::team_repository::repository::TeamTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_server_base::audit_events::callbacks::TrackerSpawner;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::ConfiguredAuditSettings;
use betterlite_server_base::audit_events::sink::{
    AuditLogRepository as _, AuditRepositoryError, SystemAuditClock,
};
use betterlite_server_base::team_access::access::OrgRoles;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::audit::repository::PostgresAuditLogRepository;
use betterlite_server_management::member_request_contracts::MemberContractError;
use betterlite_server_management::team_callback_policy::audit::{
    TeamAuditWriter, TeamCallbackAudit,
};
use betterlite_server_management::team_callback_policy::error::{ErrorDetail, HttpFailure};
use betterlite_server_management::team_callbacks::error::{CallbackFailure, CallbackRoute};
use betterlite_server_management::team_callbacks::store::{StoreError, TeamCallbackStore};
use betterlite_server_management::team_fields::rows::TeamObjectCache;
use betterlite_server_management::team_limits::write::write_team_update;
use chrono::Utc;
use serde::Serialize;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::error_handlers::request::failure_facts;

// get_data(table_name="team", query_type="find_unique") and the update that includes object_permission
pub(crate) struct PostgresTeamCallbackStore {
    pub(crate) store: Arc<PostgresStore>,
}

#[async_trait]
impl TeamCallbackStore for PostgresTeamCallbackStore {
    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, StoreError> {
        let table = TeamTable {
            store: self.store.as_ref(),
        };
        let record = table
            .find_unique(team_id)
            .await
            .map_err(|error| StoreError::Query(error.to_string()))?;
        decode_team_record(record.as_ref()).map_err(StoreError::Record)
    }

    async fn write_metadata(
        &self,
        team_id: &str,
        metadata_json: &str,
    ) -> Result<Option<LiteLLMTeamTable>, StoreError> {
        let metadata: JsonData = serde_json::from_str(metadata_json).map_err(StoreError::Encode)?;
        let data = BTreeMap::from([(TeamColumn::Metadata, TokenValue::Json(metadata))]);
        write_team_update(self.store.as_ref(), team_id, &data, None, Utc::now())
            .await
            .map_err(|error| StoreError::Query(error.to_string()))
    }
}

// The state's concrete store as the optional trait object the domain deps carry.
pub(super) fn store_of(
    store: Option<&PostgresTeamCallbackStore>,
) -> Option<&dyn TeamCallbackStore> {
    let store: &dyn TeamCallbackStore = store?;
    Some(store)
}

// The captured path parameters, and the route shape the callback name decides.
pub(super) fn path_capture(params: &RawPathParams) -> (String, Option<String>, CallbackRoute) {
    let mut team_id = String::new();
    let mut callback_name = None;
    for (name, value) in params {
        match name {
            "team_id" => team_id = value.to_owned(),
            "callback_name" => callback_name = Some(value.to_owned()),
            _ => {}
        }
    }
    let route = if callback_name.is_some() {
        CallbackRoute::Delete
    } else {
        CallbackRoute::Add
    };
    (team_id, callback_name, route)
}

// The B801 cache start is wired with its own task; until then a registered callback waits for the next cache fill.
pub(crate) struct UnwiredTeamCache;

#[async_trait]
impl TeamObjectCache for UnwiredTeamCache {
    async fn store_team(
        &self,
        _team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), InvalidationError> {
        Ok(())
    }
}

// A proxy without a user lookup cannot prove org admin, and its team admins still pass on the roster.
pub(crate) struct DenyAllOrgRoles;

#[async_trait]
impl OrgRoles for DenyAllOrgRoles {
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(false)
    }
}

pub(crate) struct RepositoryAuditWriter {
    pub(crate) repository: PostgresAuditLogRepository,
}

#[async_trait]
impl TeamAuditWriter for RepositoryAuditWriter {
    async fn write(&self, record: AuditLogRecord) -> Result<(), AuditRepositoryError> {
        if !self.repository.available() {
            return Err(AuditRepositoryError::Unavailable);
        }
        self.repository.insert_audit_log(&record).await
    }
}

pub(crate) fn team_callback_audit(
    settings: AuditPolicy,
    store: PostgresStore,
) -> TeamCallbackAudit {
    TeamCallbackAudit {
        settings: Arc::new(ConfiguredAuditSettings {
            config: settings,
            callbacks: Vec::new(),
        }),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| Uuid::new_v4().to_string()),
        writer: Arc::new(RepositoryAuditWriter {
            repository: PostgresAuditLogRepository { store },
        }),
        spawner: Arc::new(TrackerSpawner {
            tasks: TaskTracker::new(),
        }),
        litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME.to_owned()),
    }
}

// FastAPI's 422 for a body the AddTeamCallback validator rejects
#[derive(Serialize)]
struct ValidationBody {
    detail: [ValidationIssue; 1],
}

#[derive(Serialize)]
struct ValidationIssue {
    #[serde(rename = "type")]
    issue_type: &'static str,
    loc: [&'static str; 1],
    msg: String,
}

pub(crate) fn validation_response(error: &MemberContractError) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody {
            detail: [ValidationIssue {
                issue_type: "value_error",
                loc: ["body"],
                msg: error.to_string(),
            }],
        }),
    )
        .into_response()
}

#[derive(Serialize)]
struct DetailBody {
    detail: ErrorDetail,
}

fn proxy_response(
    status: StatusCode,
    message: &str,
    error_type: &str,
    param: &str,
    code: &str,
) -> Response {
    let body = ErrorResponse {
        error: ErrorObject {
            message: message.to_owned(),
            error_type: WireField::Text(error_type.to_owned()),
            param: WireField::Text(param.to_owned()),
            code: WireField::Text(code.to_owned()),
        },
    };
    (status, Json(body)).into_response()
}

// Each failure keeps the body its Python exception carries
pub(crate) fn failure_response(failure: &CallbackFailure) -> Response {
    match failure {
        CallbackFailure::Http(HttpFailure { status, detail }) => {
            let body = Json(DetailBody {
                detail: detail.clone(),
            });
            (*status, body).into_response()
        }
        CallbackFailure::Proxy { message } => {
            let (error_type, param) = failure
                .proxy_fields()
                .unwrap_or(("bad_request_error", "callback_name"));
            proxy_response(StatusCode::BAD_REQUEST, message, error_type, param, "400")
        }
        CallbackFailure::Internal { message, param } => proxy_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            message,
            "internal_server_error",
            param,
            "500",
        ),
    }
}

// The facts B865 logs for a failure span
pub(crate) fn exception_facts(failure: &CallbackFailure) -> ExceptionFacts {
    let (exception, message, status) = match failure {
        CallbackFailure::Http(HttpFailure { status, detail }) => {
            ("HTTPException", detail_text(detail), Some(status.as_u16()))
        }
        CallbackFailure::Proxy { message } => ("ProxyException", message.clone(), Some(400)),
        CallbackFailure::Internal { message, .. } => ("Exception", message.clone(), None),
    };
    failure_facts(exception, message, status)
}

fn detail_text(detail: &ErrorDetail) -> String {
    match detail {
        ErrorDetail::Error { error } => error.clone(),
        ErrorDetail::Text(text) => text.clone(),
    }
}
