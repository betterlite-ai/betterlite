mod error;
mod members;
mod operations;
mod tests;

use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::routes::{team_member_delete, team_member_writes, user_management};
use crate::scim_user_patch::validation::decode;
use crate::state::ServerState;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::patch;
use axum::{Json, Router};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_repository::decoder::{TeamRecord, decode_team_record};
use betterlite_db::team_repository::repository::TeamTable;
use betterlite_logging::private_json::safe_json::{DEFAULT_MAX_RECURSE_DEPTH, safe_dumps};
use betterlite_server_management::scim_access_reconciliation::membership::RosterWrites;
use betterlite_server_management::scim_access_reconciliation::roster::handle_group_roster_changes;
use betterlite_server_management::scim_projections::content_type::set_scim_content_type;
use betterlite_server_management::scim_projections::error::ProjectionError;
use betterlite_server_management::scim_projections::lookups::{ScimLookups, as_utc};
use betterlite_server_management::scim_projections::member::team_member_user_ids;
use betterlite_server_management::scim_records::group::Group;
use betterlite_server_management::scim_records::patch::Patch;
use betterlite_server_management::scim_role_settings::recompute::recompute_scim_member_roles;
use jiff::tz::TimeZoneDatabase;
use std::sync::Arc;

use self::error::PatchError;
use self::operations::Changes;

struct Services {
    users: Arc<user_management::Engine>,
    delete: team_member_delete::engine::Engine,
    zones: TimeZoneDatabase,
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let (teams, audit) = team_member_writes::enrollment(state);
    let services = Services {
        users: Arc::new(user_management::Engine {
            teams,
            audit,
            store: state.shared.db.clone(),
            server: Arc::clone(state),
        }),
        delete: team_member_delete::engine::build(state),
        zones: TimeZoneDatabase::from_env(),
    };
    Router::new()
        .route("/scim/v2/Groups/{group_id}", patch(patch_group))
        .with_state(Arc::new(services))
}

async fn patch_group(
    State(services): State<Arc<Services>>,
    Path(id): Path<String>,
    context: Option<Extension<AuthContext>>,
    key: Option<Extension<UserAPIKeyAuth>>,
    body: Bytes,
) -> Result<Response, PatchError> {
    if context.is_none() && key.is_none() {
        return Ok(unauthenticated());
    }
    let request = match decode(&body) {
        Ok(decoded) => decoded,
        Err(response) => return Ok(*response),
    };
    tracing::debug!(operations = request.operations.len(), "SCIM group PATCH");
    let store = services
        .users
        .store
        .as_deref()
        .ok_or(ProjectionError::NoDatabase)?;
    let group = Box::pin(services.apply(store, &id, &request)).await?;
    let mut response = Json(group).into_response();
    set_scim_content_type(&mut response);
    Ok(response)
}

impl Services {
    async fn apply(
        &self,
        store: &PostgresStore,
        id: &str,
        request: &Patch,
    ) -> Result<Group, PatchError> {
        let lookups = ScimLookups { store };
        let existing = lookups.check_team_exists(id).await?;
        let snapshot = team_member_user_ids(&existing).into_iter().collect();
        let base = existing.fields.base;
        let changes = self
            .evaluate(store, request, &snapshot, base.metadata.unwrap_or_default())
            .await?;
        let renamed = changes
            .alias
            .as_ref()
            .is_some_and(|alias| Some(alias) != base.team_alias.as_ref());
        let updated = persist(store, id, &changes).await?;
        let teams = TeamTable { store };
        let fresh = teams.find_unique(id).await.map_err(ProjectionError::from)?;
        let current = match decode_team_record(fresh.as_ref())? {
            Some(team) => team_member_user_ids(&team).into_iter().collect(),
            None => snapshot,
        };
        let target = changes.roster.target(&current);
        let roster = RosterWrites { writes: self };
        handle_group_roster_changes(&roster, id, &current, &target)
            .await
            .map_err(PatchError::Roster)?;
        let affected: Vec<_> = if renamed {
            current.union(&target).cloned().collect()
        } else {
            current.symmetric_difference(&target).cloned().collect()
        };
        let roles = &self.users.server.config.sections.scim_role_settings.roles;
        recompute_scim_member_roles(store, &affected, roles).await?;
        let latest = teams.find_unique(id).await.map_err(ProjectionError::from)?;
        let mut team = decode_team_record(latest.or(updated).as_ref())?.ok_or_else(|| {
            ProjectionError::GroupNotFound {
                team_id: id.to_owned(),
            }
        })?;
        as_utc([&mut team.fields.created_at, &mut team.fields.updated_at]);
        Ok(lookups.project_stored_group(&team)?)
    }
}

const UPDATE: &str = r#"UPDATE "LiteLLM_TeamTable" AS team
    SET metadata=$2::text::jsonb, team_alias=COALESCE($3,team_alias),
        updated_at=NOW() AT TIME ZONE 'UTC'
    WHERE team_id=$1 RETURNING row_to_json(team)::text"#;

async fn persist(
    store: &PostgresStore,
    id: &str,
    changes: &Changes,
) -> Result<Option<TeamRecord>, PatchError> {
    let data = safe_dumps(&changes.metadata, DEFAULT_MAX_RECURSE_DEPTH, None)?;
    let client = store.session().await?;
    let Some(row) = client
        .query_opt(UPDATE, &[&id, &data, &changes.alias])
        .await?
    else {
        return Ok(None);
    };
    let text: String = row.try_get(0)?;
    Ok(TeamRecord::parse(text.as_bytes())?)
}
