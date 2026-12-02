use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use secrecy::ExposeSecret as _;

use super::error::UserBatchError;
use crate::bulk_team_removal::removal::TeamRemoval;
use betterlite_server_base::audit_events::identity::CallerIdentity;

// every statement the batch transaction runs once the teams are rewritten
#[async_trait]
pub trait UserBatchTables: Send + Sync {
    async fn existing_teams(&self, team_ids: &[String]) -> Result<Vec<String>, UserBatchError>;

    async fn user_keys(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, UserBatchError>;

    async fn archive_user_tokens(
        &self,
        keys: &[LiteLLMVerificationToken],
        caller: &CallerIdentity,
        changed_by: Option<&str>,
    ) -> Result<(), UserBatchError>;

    async fn delete_user_keys(&self, user_ids: &[String]) -> Result<(), UserBatchError>;

    async fn delete_invitations(&self, user_ids: &[String]) -> Result<(), UserBatchError>;

    async fn delete_org_memberships(&self, user_ids: &[String]) -> Result<(), UserBatchError>;

    async fn delete_team_memberships(&self, user_ids: &[String]) -> Result<(), UserBatchError>;

    async fn delete_users(&self, user_ids: &[String]) -> Result<(), UserBatchError>;
}

// _DeletedKeys: the user rows' keys and the JWT mappings they resolve
pub struct DeletedKeys {
    pub keys: Vec<LiteLLMVerificationToken>,
    pub jwt_mapping_cache_keys: Vec<String>,
}

// _UserBatchDeletion: the committed rewrites and every key the transaction deleted
#[derive(Debug, Clone, Default)]
pub struct UserBatchDeletion {
    pub removals: BTreeMap<String, TeamRemoval>,
    pub deleted_keys: Vec<LiteLLMVerificationToken>,
    pub jwt_mapping_cache_keys: Vec<String>,
}

impl UserBatchDeletion {
    // the user rows' keys first, then each sorted team's, in that order and with duplicates kept
    #[must_use]
    pub fn deleted_key_tokens(&self) -> Vec<String> {
        self.deleted_keys
            .iter()
            .filter_map(|key| key.token.as_ref())
            .map(|token| token.expose_secret().to_owned())
            .collect()
    }
}
