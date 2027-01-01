mod error;
mod membership;
mod tests;

use std::collections::BTreeMap;
use std::slice;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use betterlite_config::scim_role_settings::load_scim_role_settings;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::identity_rows::user::{LiteLLMUserTable, ScimPlaceholder};
use betterlite_db::key_repository::VerificationTokenRepository;
use betterlite_db::key_repository::table::columns::TokenColumn;
use betterlite_db::key_repository::table::{TOKEN_TABLE_ATTRIBUTE, TokenFilter, TokenValue};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::postgres_store::table_client::StoreTableClient;
use betterlite_db::user_repository::UserRepository;
use betterlite_server_management::scim_access_reconciliation::membership::RosterWrites;
use betterlite_server_management::scim_member_identity::lookups::users_named_by_member_value;
use betterlite_server_management::scim_projections::lookups::ScimLookups;
use betterlite_server_management::scim_records::placeholder_merge_result::PlaceholderMergeResult;
use betterlite_server_management::scim_role_settings::recompute::recompute_scim_member_roles;

use self::error::RepairError;
use self::membership::Members;
use crate::routes::{team_member_delete, team_member_writes};
use crate::state::ServerState;
use crate::state::shared::shared_stores;

pub(crate) const SCIM_PLACEHOLDERS_PATH: &str = "/scim/v2/placeholders";
pub(crate) const SCIM_PLACEHOLDER_MERGE_PATH: &str = "/scim/v2/placeholders/{user_id}/merge";

struct Repair {
    server: Arc<ServerState>,
    members: Members,
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let (add, _) = team_member_writes::enrollment(state);
    let members = Members {
        add,
        delete: team_member_delete::engine::build(state),
    };
    Router::new()
        .route(SCIM_PLACEHOLDERS_PATH, get(inspect))
        .route(SCIM_PLACEHOLDER_MERGE_PATH, post(merge))
        .with_state(Arc::new(Repair {
            server: Arc::clone(state),
            members,
        }))
}

async fn inspect(State(repair): State<Arc<Repair>>) -> Response {
    match repair.list().await {
        Ok(rows) => Json(rows).into_response(),
        Err(error) => error.response(&repair.server),
    }
}

async fn merge(State(repair): State<Arc<Repair>>, Path(user_id): Path<String>) -> Response {
    match Box::pin(repair.merge_account(user_id)).await {
        Ok(result) => Json(result).into_response(),
        Err(error) => error.response(&repair.server),
    }
}

impl Repair {
    async fn list(&self) -> Result<Vec<ScimPlaceholder>, RepairError> {
        let store = self
            .server
            .shared
            .db
            .as_deref()
            .ok_or(RepairError::NoDatabase)?;
        let mut client = store.session().await?;
        let transaction = client.transaction().await?;
        let users = UserRepository {
            db: Some(&transaction),
            writer_db: None,
            use_writer: false,
        };
        let rows = users.find_shadowing_placeholders(&transaction).await?;
        transaction.commit().await?;
        Ok(rows)
    }

    async fn merge_account(&self, user_id: String) -> Result<PlaceholderMergeResult, RepairError> {
        let stores = shared_stores(&self.server.shared).ok_or(RepairError::NoDatabase)?;
        let store = stores.writer.as_ref();
        let lookups = ScimLookups { stores: &stores };
        let placeholder = lookups.check_user_exists(&user_id).await?;
        let mut matches = users_named_by_member_value(store, &user_id, None).await?;
        matches.retain(|candidate| candidate != &user_id);
        let count = owned_keys(store, &user_id).await?;
        let target = select_target(&placeholder, &matches, count)?;
        let team_ids = placeholder.teams;
        let roster = RosterWrites {
            writes: &self.members,
        };
        // One call per team stops on the first failure without undoing earlier additions.
        for team in &team_ids {
            roster
                .patch_team_membership(target, slice::from_ref(team), &[], true)
                .await
                .map_err(RepairError::Roster)?;
        }
        self.members.delete_placeholder(lookups, &user_id).await?;
        self.refresh_role(&stores, slice::from_ref(target)).await?;
        tracing::info!(%user_id, %target, ?team_ids, "SCIM: merged placeholder user");
        Ok(PlaceholderMergeResult {
            placeholder_user_id: user_id,
            merged_into_user_id: target.clone(),
            team_ids,
        })
    }

    async fn refresh_role(
        &self,
        stores: &RoutedStores,
        users: &[String],
    ) -> Result<(), RepairError> {
        let config = &self.server.shared.proxy_config;
        let group = "scim_admin_group";
        let defaults = "default_internal_user_params";
        let values = BTreeMap::from([
            (
                "litellm_settings",
                BTreeMap::from([(group, config.litellm_settings.get(group))]),
            ),
            (
                "general_settings",
                BTreeMap::from([(defaults, config.general_settings.get(defaults))]),
            ),
        ]);
        let source = serde_json::to_string(&values)?;
        let settings = load_scim_role_settings(&source, &self.server.shared.environment)?;
        recompute_scim_member_roles(stores, users, &settings).await?;
        Ok(())
    }
}

async fn owned_keys(store: &PostgresStore, user_id: &str) -> Result<usize, RepairError> {
    let client = StoreTableClient {
        store,
        attributes: &[TOKEN_TABLE_ATTRIBUTE],
    };
    let repository = VerificationTokenRepository {
        database: Some(WriterPinnedClient::Writer(&client)),
    };
    let filter = TokenFilter(vec![(
        TokenColumn::UserId,
        TokenValue::Text(user_id.to_owned()),
    )]);
    let keys = repository.table()?.find_many(&filter, None).await?;
    Ok(keys.len())
}

fn select_target<'users>(
    placeholder: &LiteLLMUserTable,
    matches: &'users [String],
    keys: usize,
) -> Result<&'users String, RepairError> {
    let id = &placeholder.user_id;
    if placeholder.sso_user_id.is_some() {
        return Err(RepairError::Conflict(format!(
            "User '{id}' has its own SSO identity"
        )));
    }
    if keys != 0 {
        return Err(RepairError::Conflict(format!(
            "User '{id}' owns {keys} virtual keys. Move or delete them first."
        )));
    }
    match matches {
        [] => Err(RepairError::Conflict(format!(
            "User '{id}' matches no other account by subject or email"
        ))),
        [target] => Ok(target),
        many => Err(RepairError::Conflict(format!(
            "User '{id}' matches {} accounts ({})",
            many.len(),
            many.join(", ")
        ))),
    }
}
