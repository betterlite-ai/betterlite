use betterlite_auth::auth_identity::records::Principal;
// ast-grep-ignore: no-long-names
use betterlite_auth::auth_key_lookup::jwt::get_jwt_key_mapping_cache_keys_for_tokens as jwt_cache_keys;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_base::caller_identity::PROXY_ADMIN_ROLE;
use betterlite_server_base::json_body::decode_body;
use serde::Deserialize;

use crate::member_request_contracts::organization::OrganizationTableWithMembers;

use super::error::LegacyError;
use super::state::OrganizationUpdateState;

#[derive(Debug, Deserialize)]
pub struct DeleteOrganizationRequest {
    pub organization_ids: Vec<String>,
}

// LiteLLM's delete_organization: per id, teams then memberships then keys then the organization row
pub async fn delete_organizations(
    state: &OrganizationUpdateState,
    principal: &Principal,
    body: &[u8],
) -> Result<Vec<OrganizationTableWithMembers>, LegacyError> {
    let request: DeleteOrganizationRequest = decode_body(body)?;
    let store = state
        .database
        .as_deref()
        .ok_or(LegacyError::DatabaseNotConnected)?;
    let caller = state.access.caller(principal)?;
    if caller.user_role.as_deref() != Some(PROXY_ADMIN_ROLE) {
        return Err(LegacyError::DeleteNotAdmin);
    }
    let mut deleted = Vec::with_capacity(request.organization_ids.len());
    for organization_id in &request.organization_ids {
        state.tables.delete_teams(store, organization_id).await?;
        state
            .tables
            .delete_memberships(store, organization_id)
            .await?;
        delete_organization_keys(state, store, organization_id).await?;
        let Some(row) = state
            .tables
            .delete_organization(store, organization_id)
            .await?
        else {
            return Err(LegacyError::DeleteNotFound {
                organization_id: organization_id.clone(),
            });
        };
        deleted.push(row);
    }
    Ok(deleted)
}

// _delete_organization_keys: the JWT mapping keys are read before the token rows disappear
async fn delete_organization_keys(
    state: &OrganizationUpdateState,
    store: &PostgresStore,
    organization_id: &str,
) -> Result<(), LegacyError> {
    let hashed_tokens = state
        .tables
        .read_token_hashes(store, organization_id)
        .await?;
    let mapping_keys = match &state.jwt {
        Some(source) => jwt_cache_keys(&hashed_tokens, source.as_ref())
            .await
            .map_err(|error| LegacyError::Internal(Box::new(error)))?,
        None => Vec::new(),
    };
    state.tables.delete_tokens(store, organization_id).await?;
    state.key_cache.delete_key_objects(&hashed_tokens).await;
    state.key_cache.evict_mapping_keys(&mapping_keys).await;
    Ok(())
}
