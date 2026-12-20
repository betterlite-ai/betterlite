use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::extract::RawPathParams;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::table::TokenValue;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::table_ops::columns::TeamColumn;
use betterlite_db::team_repository::decoder::decode_team_record;
use betterlite_db::team_repository::repository::TeamTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::envelope::DetailBody;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::team_access::access::OrgRoles;
use betterlite_server_base::team_access::error::TeamAccessError;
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

use crate::state::ServerState;
use crate::state::audit_sink;

mod tests;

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
        let record = table.find_unique(team_id).await?;
        decode_team_record(record.as_ref()).map_err(StoreError::Record)
    }

    async fn write_metadata(
        &self,
        team_id: &str,
        metadata_json: &str,
    ) -> Result<Option<LiteLLMTeamTable>, StoreError> {
        let metadata: JsonData = serde_json::from_str(metadata_json).map_err(StoreError::Encode)?;
        let data = BTreeMap::from([(TeamColumn::Metadata, TokenValue::Json(metadata))]);
        let written =
            write_team_update(self.store.as_ref(), team_id, &data, None, Utc::now()).await?;
        Ok(written)
    }
}

// The captured path parameters, and the route shape the callback name decides.
pub(super) fn path_capture(params: &RawPathParams) -> (String, Option<String>, CallbackRoute) {
    let mut team_id = String::new();
    let mut callback_name = None;
    for (name, value) in params {
        match name {
            "team_id" => value.clone_into(&mut team_id),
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

pub(crate) fn team_callback_audit(state: &Arc<ServerState>) -> TeamCallbackAudit {
    let parts = audit_sink::Slot::parts(state);
    let sink = Arc::clone(&parts.sink);
    let writer: Arc<dyn TeamAuditWriter> = sink;
    TeamCallbackAudit {
        settings: Arc::clone(&parts.settings),
        clock: Arc::clone(&parts.clock),
        new_id: Arc::clone(&parts.new_id),
        writer,
        spawner: Arc::clone(&parts.spawner),
        litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME.to_owned()),
    }
}

// FastAPI's 422 for a body the AddTeamCallback validator rejects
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
        Json(DetailBody {
            detail: [ValidationIssue {
                issue_type: "value_error",
                loc: ["body"],
                msg: error.to_string(),
            }],
        }),
    )
        .into_response()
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

#[cfg(test)]
mod validation_tests {
    use axum::body::to_bytes;
    use axum::http::StatusCode;
    use betterlite_server_management::member_request_contracts::MemberContractError;

    use super::validation_response;

    #[tokio::test]
    async fn validation_response_answers_the_value_error_422() {
        let error = MemberContractError::Validation {
            message: "callback body is invalid".to_owned(),
        };
        let response = validation_response(&error);
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            body.as_ref(),
            br#"{"detail":[{"type":"value_error","loc":["body"],"msg":"callback body is invalid"}]}"#
        );
    }
}
