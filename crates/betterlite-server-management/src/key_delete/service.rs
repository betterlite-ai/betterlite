use betterlite_auth::auth_key_lookup::jwt::JwtMappingSource;
// ast-grep-ignore: no-long-names
use betterlite_auth::auth_key_lookup::jwt::get_jwt_key_mapping_cache_keys_for_tokens;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::hash::{hash_token, hash_token_if_needed};
use betterlite_server_base::management_admins::scope::{AdminCaller, is_team_admin};
use secrecy::ExposeSecret as _;

use super::caller::DeleteCaller;
use super::error::KeyDeleteError;
use super::ports::{KeyDeleteTables, KeyGroupSync, KeyInvalidation};
use super::response::{DeleteOutcome, DeleteResponse, DeletedKeys};
use crate::proxy_request_contracts::key::KeyRequest;

pub struct KeyDeleteService<'deps> {
    pub tables: &'deps dyn KeyDeleteTables,
    pub jwt: &'deps dyn JwtMappingSource,
    pub invalidation: &'deps dyn KeyInvalidation,
    pub groups: &'deps dyn KeyGroupSync,
}

impl KeyDeleteService<'_> {
    pub async fn delete(
        &self,
        request: &KeyRequest,
        caller: &DeleteCaller,
        litellm_changed_by: Option<&str>,
    ) -> Result<DeleteOutcome, KeyDeleteError> {
        let (echo, requested) = self.requested(request).await?;
        let rows = self.tables.find_by_tokens(&requested).await?;
        if rows.is_empty() {
            return Err(KeyDeleteError::NoKeysFound);
        }
        let authorized = self.authorized_rows(&rows, caller).await?;
        self.tables
            .archive(&authorized, caller, litellm_changed_by)
            .await?;
        let jwt_keys = self.jwt_keys(&authorized).await?;
        let (deleted_keys, failed_tokens) =
            self.delete_rows(&requested, &authorized, caller).await?;
        self.evict(&requested, &jwt_keys).await?;
        self.detach_groups(&authorized).await?;
        Ok(DeleteOutcome {
            echo,
            rows: authorized,
            response: DeleteResponse {
                deleted_keys,
                failed_tokens,
            },
        })
    }

    async fn requested(
        &self,
        request: &KeyRequest,
    ) -> Result<(Vec<String>, Vec<String>), KeyDeleteError> {
        if let Some(keys) = request.keys.as_deref().filter(|keys| !keys.is_empty()) {
            return Ok((keys.to_vec(), normalized(keys)));
        }
        if let Some(aliases) = request
            .key_aliases
            .as_deref()
            .filter(|aliases| !aliases.is_empty())
        {
            let rows = self.tables.find_by_aliases(aliases).await?;
            let stored = row_tokens(&rows);
            return Ok((aliases.to_vec(), normalized(&stored)));
        }
        Err(KeyDeleteError::InvalidRequest)
    }

    async fn authorized_rows(
        &self,
        rows: &[LiteLLMVerificationToken],
        caller: &DeleteCaller,
    ) -> Result<Vec<LiteLLMVerificationToken>, KeyDeleteError> {
        if caller.user_role == Some(UserRole::ProxyAdmin) {
            return Ok(rows.to_vec());
        }
        let mut authorized = Vec::with_capacity(rows.len());
        for row in rows {
            if self.can_modify(row, caller).await? {
                authorized.push(row.clone());
            } else {
                return Err(KeyDeleteError::NotAuthorized);
            }
        }
        Ok(authorized)
    }

    async fn can_modify(
        &self,
        row: &LiteLLMVerificationToken,
        caller: &DeleteCaller,
    ) -> Result<bool, KeyDeleteError> {
        if caller.user_role == Some(UserRole::ProxyAdmin) || caller.is_internal_job() {
            return Ok(true);
        }
        if let Some(team_id) = row.team_id.as_deref() {
            let Some(team) = self.tables.find_team(team_id).await? else {
                return Ok(false);
            };
            let admin = AdminCaller {
                user_id: caller.user_id.as_deref(),
                proxy_admin: caller.user_role == Some(UserRole::ProxyAdmin),
            };
            if is_team_admin(&admin, &team) {
                return Ok(true);
            }
            return Ok(owner_matches(row, caller));
        }
        Ok(owner_matches(row, caller))
    }

    async fn jwt_keys(
        &self,
        rows: &[LiteLLMVerificationToken],
    ) -> Result<Vec<String>, KeyDeleteError> {
        let tokens = row_tokens(rows);
        // ast-grep-ignore: no-long-names
        get_jwt_key_mapping_cache_keys_for_tokens(&tokens, self.jwt)
            .await
            .map_err(KeyDeleteError::Jwt)
    }

    async fn delete_rows(
        &self,
        requested: &[String],
        authorized: &[LiteLLMVerificationToken],
        caller: &DeleteCaller,
    ) -> Result<(DeletedKeys, Vec<String>), KeyDeleteError> {
        if caller.user_role == Some(UserRole::ProxyAdmin) {
            return self.delete_all(requested).await;
        }
        self.delete_each(requested, authorized).await
    }

    async fn delete_all(
        &self,
        requested: &[String],
    ) -> Result<(DeletedKeys, Vec<String>), KeyDeleteError> {
        let Some(count) = self.tables.delete_tokens(requested).await? else {
            return Err(KeyDeleteError::NullDeleteResult);
        };
        // delete_data answers a one-key dict, so two or more tokens all stay in failed_tokens
        let failed = if requested.len() == 1 {
            Vec::new()
        } else {
            requested.to_vec()
        };
        Ok((
            DeletedKeys::Count {
                deleted_keys: count,
            },
            failed,
        ))
    }

    async fn delete_each(
        &self,
        requested: &[String],
        authorized: &[LiteLLMVerificationToken],
    ) -> Result<(DeletedKeys, Vec<String>), KeyDeleteError> {
        let mut deleted = Vec::with_capacity(authorized.len());
        let mut first_error = None;
        // every row's task is scheduled before the gather, so one failure leaves no row untouched
        for row in authorized {
            let token = row
                .token
                .as_ref()
                .map(|token| token.expose_secret().to_owned());
            if let Err(error) = self.tables.delete_token(token.as_deref()).await {
                first_error.get_or_insert(error);
            }
            deleted.push(token);
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        let failed = if deleted.len() == requested.len() {
            Vec::new()
        } else {
            requested
                .iter()
                .filter(|token| {
                    !deleted
                        .iter()
                        .any(|stored| stored.as_deref() == Some(token.as_str()))
                })
                .cloned()
                .collect()
        };
        Ok((DeletedKeys::Tokens(deleted), failed))
    }

    async fn evict(&self, requested: &[String], jwt_keys: &[String]) -> Result<(), KeyDeleteError> {
        self.invalidation.evict_jwt_mappings(jwt_keys).await?;
        for token in requested {
            self.invalidation.delete_key_object(token).await?;
            // LiteLLM hashes the already normalized token once more for its second eviction
            self.invalidation
                .delete_key_object(&hash_token(token))
                .await?;
        }
        Ok(())
    }

    async fn detach_groups(
        &self,
        authorized: &[LiteLLMVerificationToken],
    ) -> Result<(), KeyDeleteError> {
        for row in authorized {
            let Some(token) = row.token.as_ref() else {
                continue;
            };
            let previous = row.access_group_ids.as_deref().unwrap_or(&[]);
            if previous.is_empty() {
                continue;
            }
            self.groups.detach(token.expose_secret(), previous).await?;
        }
        Ok(())
    }
}

fn normalized(tokens: &[String]) -> Vec<String> {
    tokens
        .iter()
        .map(|token| hash_token_if_needed(token))
        .collect()
}

fn row_tokens(rows: &[LiteLLMVerificationToken]) -> Vec<String> {
    rows.iter()
        .filter_map(|row| {
            row.token
                .as_ref()
                .map(|token| token.expose_secret().to_owned())
        })
        .collect()
}

fn owner_matches(row: &LiteLLMVerificationToken, caller: &DeleteCaller) -> bool {
    // an absent owner never matches, not even against a caller without a user id
    row.user_id.is_some() && row.user_id == caller.user_id
}
