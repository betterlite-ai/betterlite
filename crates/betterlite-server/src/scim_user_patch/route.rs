use super::projection::{Changes, PatchError, apply_patch};
use super::validation::decode;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::{json_error, unauthenticated};
use crate::routes::{team_member_delete, team_member_writes};
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;
use async_trait::async_trait;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::scim_role_settings::Settings;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::user_repository::projection::{UserRecordError, decode_user_record};
use betterlite_server_management::scim_access_reconciliation::active::scim_active_value;
use betterlite_server_management::scim_access_reconciliation::key_blocks::error::ScimKeyBlockError;
use betterlite_server_management::scim_access_reconciliation::key_blocks::ports::AuthStoreKeyEviction;
use betterlite_server_management::scim_access_reconciliation::key_blocks::postgres::PostgresScimKeyRows;
use betterlite_server_management::scim_access_reconciliation::key_blocks::set_user_keys_blocked;
use betterlite_server_management::scim_access_reconciliation::membership::error::{
    RosterWriteError, ScimRosterSyncError,
};
use betterlite_server_management::scim_access_reconciliation::membership::ports::{
    MemberRequest, TeamMembershipWrite,
};
use betterlite_server_management::scim_access_reconciliation::membership::{
    RosterWrite, RosterWrites,
};
use betterlite_server_management::scim_access_reconciliation::roster::handle_team_roster_changes;
use betterlite_server_management::scim_projections::content_type::set_scim_content_type;
use betterlite_server_management::scim_projections::error::ProjectionError;
use betterlite_server_management::scim_projections::lookups::ScimLookups;
use betterlite_server_management::scim_projections::user::ScimUserSource;
use betterlite_server_management::scim_records::patch::Patch;
use betterlite_server_management::scim_role_settings::recompute::{
    ScimRoleError, scim_groups_from_team_ids,
};
use betterlite_server_management::scim_role_settings::roles::{
    default_scim_user_role, resolve_scim_user_role,
};
use betterlite_server_management::user_fields::membership::TeamAddCall;
use std::convert::Infallible;
use std::slice;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub(super) enum RouteError {
    #[error(transparent)]
    Lookup(#[from] ProjectionError),
    #[error(transparent)]
    Attribute(#[from] PatchError),
    #[error("SCIM roster reconciliation failed: {}", .0.message())]
    Roster(ScimRosterSyncError),
    #[error("SCIM role lookup failed")]
    Role(#[from] ScimRoleError),
    #[error("SCIM user write failed")]
    Database(#[from] DbError),
    #[error("unreadable SCIM user row")]
    Row(#[from] UserRecordError),
    #[error("could not update SCIM key access")]
    Keys(#[from] ScimKeyBlockError),
    #[error("could not encode SCIM user data")]
    Data(#[from] serde_json::Error),
    #[error("user cache unavailable")]
    Cache,
}

impl IntoResponse for RouteError {
    fn into_response(self) -> Response {
        let status = match &self {
            Self::Lookup(error) => error.status_code(),
            Self::Attribute(_) => StatusCode::BAD_REQUEST,
            Self::Roster(error) => StatusCode::from_u16(error.status_code())
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Self::Role(_)
            | Self::Database(_)
            | Self::Row(_)
            | Self::Keys(_)
            | Self::Data(_)
            | Self::Cache => StatusCode::INTERNAL_SERVER_ERROR,
        };
        json_error(
            status,
            &self.to_string(),
            "internal_server_error",
            status.as_str(),
        )
    }
}

pub(super) async fn patch_user(
    State(services): State<Arc<Services>>,
    Path(user_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
    key: Option<Extension<UserAPIKeyAuth>>,
    body: Bytes,
) -> Result<Response, RouteError> {
    if caller.is_none() && key.is_none() {
        return Ok(unauthenticated());
    }
    let patch = match decode(&body) {
        Ok(value) => value,
        Err(response) => return Ok(*response),
    };
    apply(&services, &user_id, &patch).await
}

async fn apply(services: &Services, user_id: &str, patch: &Patch) -> Result<Response, RouteError> {
    let state = &services.server;
    let store = state
        .shared
        .db
        .as_deref()
        .ok_or(ProjectionError::NoDatabase)?;
    let lookup = ScimLookups { store };
    let existing = lookup.check_user_exists(user_id).await?;
    let previous = scim_active_value(existing.metadata.as_ref()).unwrap_or(true);
    let changes = apply_patch(
        existing.metadata.unwrap_or_default(),
        &existing.teams,
        patch,
    )?;
    let active = scim_active_value(Some(&changes.metadata));
    let ports = Slot::composed(&state.auth_key_lookup).ok_or(RouteError::Cache)?;
    let roster = RosterWrites { writes: services };
    handle_team_roster_changes(&roster, user_id, &existing.teams, &changes.teams)
        .await
        .map_err(RouteError::Roster)?;
    let role = role_for(state, store, &changes.teams).await?;
    let updated = persist(store, user_id, &changes, role.as_deref()).await?;
    reconcile_access(store, &ports.invalidation, &updated, previous, active).await?;
    let result = lookup
        .project_stored_user(&ScimUserSource::from(&updated))
        .await?;
    let mut response = Json(result.user).into_response();
    set_scim_content_type(&mut response);
    Ok(response)
}

async fn reconcile_access(
    store: &PostgresStore,
    invalidation: &AuthInvalidation,
    updated: &LiteLLMUserTable,
    previous: bool,
    active: Option<bool>,
) -> Result<(), RouteError> {
    invalidation
        .transport
        .evict_and_broadcast(slice::from_ref(&updated.user_id), invalidation)
        .await;
    if let Some(next) = active
        && next != previous
    {
        let rows = PostgresScimKeyRows { store };
        let eviction = AuthStoreKeyEviction { invalidation };
        set_user_keys_blocked(&rows, &eviction, &updated.user_id, !next).await?;
    }
    Ok(())
}

pub(super) struct Services {
    pub(super) server: Arc<ServerState>,
    pub(super) add: Arc<team_member_writes::NativeEnrollment>,
    pub(super) remove: team_member_delete::engine::Engine,
}

#[async_trait]
impl TeamMembershipWrite for Services {
    async fn write_member(
        &self,
        write: &RosterWrite,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), RosterWriteError> {
        match MemberRequest::from(write) {
            MemberRequest::Add(request) => {
                self.add
                    .add_native(&TeamAddCall {
                        request: &request,
                        caller: auth,
                    })
                    .await?;
            }
            MemberRequest::Remove(request) => self.remove.remove_member(&request, auth).await?,
        }
        Ok(())
    }
}

async fn role_for(
    state: &ServerState,
    store: &PostgresStore,
    teams: &[String],
) -> Result<Option<String>, RouteError> {
    let settings = &state.shared.proxy_config.litellm_settings;
    let Some(admin) = settings
        .get("scim_admin_group")
        .and_then(|value| value.as_str())
        .filter(|group| !group.is_empty())
    else {
        return Ok(None);
    };
    let configured = state
        .config
        .sections
        .auth_user_lookup
        .default_internal_user_params
        .as_ref()
        .and_then(|params| params.values.get("user_role"));
    let defaults = Settings {
        scim_admin_group: Some(admin.to_owned()),
        scim_upsert_user: true,
        default_user_role: serde_json::from_str(&serde_json::to_string(&configured)?)?,
    };
    let groups = scim_groups_from_team_ids(store, teams).await?;
    let fallback = default_scim_user_role(&defaults);
    Ok(resolve_scim_user_role(&groups, Some(admin), fallback).map(|role| role.to_string()))
}

const UPDATE: &str = r#"UPDATE "LiteLLM_UserTable" AS u SET
    metadata = $2::text::jsonb, teams = $3,
    user_role = COALESCE($4, user_role),
    user_alias = CASE WHEN $5 THEN $6 ELSE user_alias END,
    sso_user_id = CASE WHEN $7 THEN $8 ELSE sso_user_id END,
    updated_at = NOW() AT TIME ZONE 'UTC'
    WHERE user_id = $1 RETURNING row_to_json(u)::text"#;

async fn persist(
    store: &PostgresStore,
    user_id: &str,
    changes: &Changes,
    role: Option<&str>,
) -> Result<LiteLLMUserTable, RouteError> {
    let metadata = serde_json::to_string(&changes.metadata)?;
    let alias = changes.user_alias.as_ref();
    let external = changes.sso_user_id.as_ref();
    let client = store.session().await?;
    let row = client
        .query_one(
            UPDATE,
            &[
                &user_id,
                &metadata,
                &changes.teams,
                &role,
                &alias.is_some(),
                &alias.and_then(|field| field.0.as_deref()),
                &external.is_some(),
                &external.and_then(|field| field.0.as_deref()),
            ],
        )
        .await
        .map_err(backend::<Infallible>)?;
    let text: String = row.try_get(0).map_err(backend::<Infallible>)?;
    let mut user = decode_user_record(text.as_bytes())?.ok_or(DbError::CreateNull)?;
    for timestamp in [&mut user.created_at, &mut user.updated_at]
        .into_iter()
        .flatten()
    {
        *timestamp = Timestamp::Aware(timestamp.utc().fixed_offset());
    }
    Ok(user)
}
