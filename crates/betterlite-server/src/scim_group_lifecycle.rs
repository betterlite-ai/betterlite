mod defaults;
mod error;
mod provision;
mod tests;

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{post, put};
use axum::{Json, Router};
use betterlite_auth::auth_identity::{records::Principal, roles::AuthMethod};
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_repository::decoder::{TeamRecord, TeamRecordError, decode_team_record};
use betterlite_db::team_repository::repository::TeamTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::key_fields::decode::to_json;
use betterlite_server_management::microsoft_group_sync::defaults::TeamDefaults;
use betterlite_server_management::scim_access_reconciliation::membership::{
    RosterWrite, RosterWrites,
    error::RosterWriteError,
    ports::{MemberRequest, TeamMembershipWrite},
};
use betterlite_server_management::scim_access_reconciliation::roster::handle_group_roster_changes;
use betterlite_server_management::scim_projections::{
    content_type::set_scim_content_type, error::ProjectionError, group::project_group,
    lookups::ScimLookups, member::team_member_user_ids,
};
use betterlite_server_management::scim_records::{
    MANAGED_TEAM_METADATA_KEY, TEAM_DATA_METADATA_KEY, group::Group,
};
use betterlite_server_management::scim_role_settings::recompute::recompute_scim_member_roles;
use betterlite_server_management::user_fields::membership::TeamAddCall;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use uuid::Uuid;

use self::error::GroupError;
use crate::routes::{team_create, team_member_delete, team_member_writes, user_management};
use crate::state::ServerState;

const GROUPS: &str = "/scim/v2/Groups";

struct Engine {
    server: Arc<ServerState>,
    create: Arc<team_create::engine::Engine>,
    add: Arc<team_member_writes::NativeEnrollment>,
    remove: team_member_delete::engine::Engine,
    users: Arc<user_management::Engine>,
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let (teams, audit) = team_member_writes::enrollment(state);
    let users = user_management::Engine {
        server: Arc::clone(state),
        stores: state.shared.db.clone().map(RoutedStores::writer_only),
        teams: Arc::clone(&teams),
        audit,
    };
    let engine = Engine {
        server: Arc::clone(state),
        create: Arc::new(team_create::engine::build(state)),
        add: teams,
        remove: team_member_delete::engine::build(state),
        users: Arc::new(users),
    };
    Router::new()
        .route(GROUPS, post(create))
        .route("/scim/v2/Groups/{group_id}", put(replace).delete(remove))
        .with_state(Arc::new(engine))
}

async fn create(
    State(engine): State<Arc<Engine>>,
    Json(group): Json<Group>,
) -> Result<Response, GroupError> {
    let stores = engine
        .users
        .stores
        .as_ref()
        .ok_or(ProjectionError::NoDatabase)?;
    let store = stores.writer.as_ref();
    let id = group
        .id
        .as_ref()
        .or(group.external_id.as_ref())
        .cloned()
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let teams = TeamTable { store };
    if teams
        .find_unique(&id)
        .await
        .map_err(ProjectionError::from)?
        .is_some()
    {
        return Err(GroupError::Duplicate(id));
    }
    let members = engine.admit(stores, &group).await?;
    let config = &engine.server.config.sections.scim_role_settings;
    let defaults = TeamDefaults::Dictionary(&config.default_team_params);
    let request = defaults::team_request(defaults, &id, &group.display_name, &members)?;
    let (caller, principal) = creation_identity()?;
    let team = Box::pin(team_create::call_service(
        &engine.create,
        &request,
        &caller,
        &principal,
        None,
    ))
    .await?;
    recompute_scim_member_roles(store, &members, &config.roles).await?;
    response(StatusCode::CREATED, team)
}

fn creation_identity() -> Result<(UserAPIKeyAuth, Principal), GroupError> {
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([
        (
            "user_role".to_owned(),
            JsonData::String(UserRole::ProxyAdmin.to_string()),
        ),
        (
            "request_route".to_owned(),
            JsonData::String(GROUPS.to_owned()),
        ),
    ])))?;
    let principal = principal_from_key(
        &caller,
        Projection {
            auth_method: AuthMethod::ApiKey,
            issuer: None,
            subject_fallback: None,
            scopes: &[],
            credential_ref: None,
            network: None,
        },
    );
    Ok((caller, principal))
}

async fn replace(
    State(engine): State<Arc<Engine>>,
    Path(id): Path<String>,
    Json(group): Json<Group>,
) -> Result<Response, GroupError> {
    let stores = engine
        .users
        .stores
        .as_ref()
        .ok_or(ProjectionError::NoDatabase)?;
    let store = stores.writer.as_ref();
    let mut existing = ScimLookups { store }.check_team_exists(&id).await?;
    let members = engine.admit(stores, &group).await?;
    let current: BTreeSet<_> = team_member_user_ids(&existing).into_iter().collect();
    let updated: BTreeSet<_> = members.into_iter().collect();
    let mut metadata = existing.fields.base.metadata.take().unwrap_or_default();
    metadata.insert(MANAGED_TEAM_METADATA_KEY.to_owned(), JsonData::Bool(true));
    metadata.insert(TEAM_DATA_METADATA_KEY.to_owned(), to_json(&group)?);
    let snapshot = update_team(store, &id, &group.display_name, &metadata).await?;
    let writes = RosterWrites {
        writes: engine.as_ref(),
    };
    handle_group_roster_changes(&writes, &id, &current, &updated)
        .await
        .map_err(GroupError::Roster)?;
    let affected = if existing.fields.base.team_alias.as_ref() == Some(&group.display_name) {
        &current ^ &updated
    } else {
        &current | &updated
    };
    let ids: Vec<_> = affected.into_iter().collect();
    let config = &engine.server.config.sections.scim_role_settings;
    recompute_scim_member_roles(store, &ids, &config.roles).await?;
    response(StatusCode::OK, snapshot)
}

async fn update_team(
    store: &PostgresStore,
    id: &str,
    alias: &str,
    metadata: &BTreeMap<String, JsonData>,
) -> Result<LiteLLMTeamTable, GroupError> {
    let data = serde_json::to_string(metadata)?;
    let row = store
        .session()
        .await?
        .query_one(
            r#"UPDATE "LiteLLM_TeamTable" AS t SET team_alias=$2, metadata=$3::text::jsonb,
        updated_at=CURRENT_TIMESTAMP WHERE team_id=$1 RETURNING row_to_json(t)::text"#,
            &[&id, &alias, &data],
        )
        .await?;
    let text: String = row.try_get(0)?;
    let record = TeamRecord::parse(text.as_bytes())?;
    Ok(decode_team_record(record.as_ref())?.ok_or(TeamRecordError::NotAnObject)?)
}

async fn remove(
    State(engine): State<Arc<Engine>>,
    Path(id): Path<String>,
) -> Result<StatusCode, GroupError> {
    let store = engine
        .server
        .shared
        .db
        .as_deref()
        .ok_or(ProjectionError::NoDatabase)?;
    let team = ScimLookups { store }.check_team_exists(&id).await?;
    let members = team_member_user_ids(&team);
    {
        let session = store.session().await?;
        for member in &members {
            session
                .execute(
                    r#"UPDATE "LiteLLM_UserTable" SET teams=array_remove(teams,$2),
            updated_at=CURRENT_TIMESTAMP WHERE user_id=$1 AND $2=ANY(teams)"#,
                    &[member, &id],
                )
                .await?;
        }
    }
    let config = &engine.server.config.sections.scim_role_settings;
    recompute_scim_member_roles(store, &members, &config.roles).await?;
    store
        .session()
        .await?
        .execute(
            r#"DELETE FROM "LiteLLM_TeamTable" WHERE team_id=$1"#,
            &[&id],
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn response(status: StatusCode, mut team: LiteLLMTeamTable) -> Result<Response, GroupError> {
    for stamp in [&mut team.fields.created_at, &mut team.fields.updated_at]
        .into_iter()
        .flatten()
    {
        *stamp = Timestamp::Aware(stamp.utc().fixed_offset());
    }
    let mut result = (status, Json(project_group(&team)?)).into_response();
    set_scim_content_type(&mut result);
    Ok(result)
}

#[async_trait]
impl TeamMembershipWrite for Engine {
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
            MemberRequest::Remove(input) => self.remove.remove_member(&input, auth).await?,
        }
        Ok(())
    }
}
