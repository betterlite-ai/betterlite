use std::collections::{BTreeMap, BTreeSet};
use std::slice::from_ref;

use crate::proxy_config_state::state::ProxyConfigState;
use betterlite_auth::auth_pubsub::publish::evict_and_broadcast;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::scim_role_settings::{Settings, load_scim_role_settings};
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::user_repository::projection::decode_user_record;
use betterlite_server_management::scim_access_reconciliation::active::scim_active_value;
use betterlite_server_management::scim_access_reconciliation::key_blocks::ports::AuthStoreKeyEviction;
use betterlite_server_management::scim_access_reconciliation::key_blocks::postgres::PostgresScimKeyRows;
use betterlite_server_management::scim_access_reconciliation::key_blocks::set_user_keys_blocked;
use betterlite_server_management::scim_access_reconciliation::membership::RosterWrites;
use betterlite_server_management::scim_access_reconciliation::roster::handle_team_roster_changes;
use betterlite_server_management::scim_projections::directory::Metadata;
use betterlite_server_management::scim_projections::error::ProjectionError;
use betterlite_server_management::scim_projections::lookups::ScimLookups;
use betterlite_server_management::scim_projections::user::ScimUserSource;
use betterlite_server_management::scim_records::user::{Active, User};
use betterlite_server_management::scim_role_settings::data::{
    ScimUserData, extract_scim_user_data,
};
use betterlite_server_management::scim_role_settings::metadata::build_scim_metadata;
use betterlite_server_management::scim_role_settings::roles::{
    default_scim_user_role, resolve_scim_user_role,
};
use tokio_postgres::types::Json;
use tokio_util::task::TaskTracker;

use super::Session;
use super::create::{NewUser, create_user};
use super::error::LifecycleError;

// The general user repository deliberately folds email case. SCIM matches the exact stored address.
const BY_EMAIL: &str =
    r#"SELECT row_to_json(u)::text FROM "LiteLLM_UserTable" u WHERE user_email=$1 LIMIT 1"#;
const UPDATE: &str = r#"UPDATE "LiteLLM_UserTable" AS u SET user_email=$2, user_alias=$3,
teams=$4, metadata=$5, updated_at=(NOW() AT TIME ZONE 'UTC'),
user_role=COALESCE($6,user_role), sso_user_id=CASE WHEN $7 THEN $8 ELSE sso_user_id END
WHERE user_id=$1 RETURNING row_to_json(u)::text"#;

struct Changes<'input> {
    data: &'input ScimUserData,
    metadata: Metadata,
    role: Option<UserRole>,
    replace_sso: bool,
}

impl Session<'_> {
    pub(super) async fn provision(
        &self,
        user: &User,
        tasks: &TaskTracker,
    ) -> Result<User, LifecycleError> {
        let data = extract_scim_user_data(user);
        let id = self.requested_id(user.user_name.as_deref()).await?;
        let metadata = build_scim_metadata(&data, None)?;
        let settings = self.roles()?;
        let fallback = default_scim_user_role(&settings);
        let role = resolve_scim_user_role(
            user.groups.as_deref().unwrap_or_default(),
            settings.scim_admin_group.as_deref(),
            fallback,
        );
        if let Some(existing) = self.by_email(data.user_email.as_deref()).await? {
            tracing::info!(user_id = %existing.user_id, "SCIM email already provisioned, retaining existing id");
            let mut seen = BTreeSet::new();
            let teams = data
                .teams
                .iter()
                .filter(|team| seen.insert(team.as_str()))
                .cloned()
                .collect::<Vec<_>>();
            let changes = Changes {
                data: &data,
                metadata,
                role,
                replace_sso: false,
            };
            let updated = self.update(&existing, &teams, changes).await?;
            return self.project(&updated).await;
        }
        create_user(
            self,
            NewUser { id, data, metadata },
            role.unwrap_or(fallback),
            tasks,
        )
        .await
    }

    async fn requested_id(&self, name: Option<&str>) -> Result<String, LifecycleError> {
        let Some(id) = name.filter(|value| !value.is_empty()) else {
            return Ok((self.service.new_id)().to_string());
        };
        let lookups = ScimLookups {
            stores: self.stores,
        };
        match lookups.check_user_exists(id).await {
            Err(ProjectionError::UserNotFound { .. }) => Ok(id.to_owned()),
            Ok(_) => Err(LifecycleError::Conflict(id.to_owned())),
            Err(error) => Err(LifecycleError::Projection(error)),
        }
    }

    async fn by_email(
        &self,
        email: Option<&str>,
    ) -> Result<Option<LiteLLMUserTable>, LifecycleError> {
        let Some(address) = email else {
            return Ok(None);
        };
        let client = self.stores.writer.session().await?;
        let Some(row) = client.query_opt(BY_EMAIL, &[&address]).await? else {
            return Ok(None);
        };
        let text: String = row.try_get(0)?;
        Ok(decode_user_record(text.as_bytes())?)
    }

    pub(super) async fn replace(&self, id: &str, user: &User) -> Result<User, LifecycleError> {
        let lookups = ScimLookups {
            stores: self.stores,
        };
        let existing = lookups.check_user_exists(id).await?;
        let previous = scim_active_value(existing.metadata.as_ref());
        let data = extract_scim_user_data(user);
        let sent = match user.active {
            Active::Sent(flag) => Some(flag.0),
            Active::Defaulted(_) => None,
        };
        let metadata = build_scim_metadata(&data, sent.or(previous))?;
        let role = if data.teams.is_empty() {
            None
        } else {
            let settings = self.roles()?;
            resolve_scim_user_role(
                user.groups.as_deref().unwrap_or_default(),
                settings.scim_admin_group.as_deref(),
                default_scim_user_role(&settings),
            )
        };
        let changes = Changes {
            data: &data,
            metadata,
            role,
            replace_sso: true,
        };
        let updated = self.update(&existing, &data.teams, changes).await?;
        self.refresh_access(existing.user_id, previous, sent)
            .await?;
        self.project(&updated).await
    }

    async fn refresh_access(
        &self,
        user_id: String,
        previous: Option<bool>,
        sent: Option<bool>,
    ) -> Result<(), LifecycleError> {
        evict_and_broadcast(
            from_ref(&user_id),
            self.invalidation,
            &self.service.publish,
            self.endpoint.as_ref(),
        )
        .await;
        if let Some(active) = sent.filter(|flag| *flag != previous.unwrap_or(true)) {
            set_user_keys_blocked(
                &PostgresScimKeyRows {
                    store: &self.stores.writer,
                },
                &AuthStoreKeyEviction {
                    invalidation: self.invalidation,
                },
                &user_id,
                !active,
            )
            .await?;
        }
        Ok(())
    }

    async fn update(
        &self,
        existing: &LiteLLMUserTable,
        requested: &[String],
        changes: Changes<'_>,
    ) -> Result<LiteLLMUserTable, LifecycleError> {
        let teams = if requested.is_empty() {
            existing.teams.as_slice()
        } else {
            requested
        };
        let writes = RosterWrites {
            writes: &self.service.members,
        };
        handle_team_roster_changes(&writes, &existing.user_id, &existing.teams, teams)
            .await
            .map_err(LifecycleError::Roster)?;
        let role = changes.role.map(|role| role.to_string());
        let client = self.stores.writer.session().await?;
        let row = client
            .query_one(
                UPDATE,
                &[
                    &existing.user_id,
                    &changes.data.user_email,
                    &changes.data.user_alias,
                    &teams,
                    &Json(&changes.metadata),
                    &role,
                    &changes.replace_sso,
                    &changes.data.sso_user_id,
                ],
            )
            .await?;
        let text: String = row.try_get(0)?;
        decode_user_record(text.as_bytes())?.ok_or(LifecycleError::MissingRow)
    }

    async fn project(&self, row: &LiteLLMUserTable) -> Result<User, LifecycleError> {
        let mut source = ScimUserSource::from(row);
        for time in [&mut source.created_at, &mut source.updated_at]
            .into_iter()
            .flatten()
        {
            *time = Timestamp::Aware(time.utc().fixed_offset());
        }
        let lookups = ScimLookups {
            stores: self.stores,
        };
        Ok(lookups.project_stored_user(&source).await?.user)
    }

    fn roles(&self) -> Result<Settings, LifecycleError> {
        let state = &self.service.state;
        let configured = state
            .config
            .sections
            .auth_user_lookup
            .default_internal_user_params
            .as_ref()
            .and_then(|params| params.values.get("user_role"));
        role_settings(&state.shared.proxy_config, configured)
    }
}

// Forward only the three settings B1635 owns. The account defaults take precedence over the live fallback.
pub(super) fn role_settings(
    proxy: &ProxyConfigState,
    configured: Option<&JsonData>,
) -> Result<Settings, LifecycleError> {
    let defaults = configured
        .map(|role| serde_json::to_value(BTreeMap::from([("user_role", role)])))
        .transpose()?;
    let params = defaults
        .as_ref()
        .or_else(|| proxy.general_settings.get("default_internal_user_params"));
    let litellm = &proxy.litellm_settings;
    let source = BTreeMap::from([
        (
            "litellm_settings",
            BTreeMap::from([
                ("scim_admin_group", litellm.get("scim_admin_group")),
                ("scim_upsert_user", litellm.get("scim_upsert_user")),
            ]),
        ),
        (
            "general_settings",
            BTreeMap::from([("default_internal_user_params", params)]),
        ),
    ]);
    let encoded = serde_json::to_string(&source)?;
    load_scim_role_settings(&encoded, &BTreeMap::<String, String>::new())
        .map_err(|error| LifecycleError::Settings(Box::new(error)))
}
