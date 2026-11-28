use std::collections::BTreeSet;

use async_trait::async_trait;
use betterlite_auth::auth_key_lookup::jwt::JwtMappingRow;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::member::Member;
use secrecy::ExposeSecret as _;
use serde::Deserialize;

use super::log::EffectLog;
use crate::audit_events::identity::CallerIdentity;
use crate::user_bulk_delete::batch::delete_users_tx;
use crate::user_bulk_delete::error::{BatchFailure, UserBatchError};
use crate::user_bulk_delete::rows::{OrganizationGrant, TeamMembershipRow};
use crate::user_bulk_delete::session::{BatchRequest, OrgAdminFilter, UserBatchSession};
use crate::user_bulk_delete::tables::{UserBatchDeletion, UserBatchTables};

mod removal;

// the one step a case makes raise, so its rollback and its post-commit failure are read back
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailurePoint {
    Archive,
    UserDelete,
    CacheDelete,
    Broadcast,
    KeyAudit,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryTeam {
    pub team_id: String,
    pub members: Vec<Member>,
}

// the rows every fake read serves, as a case states them
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemorySeed {
    #[serde(default)]
    pub org_memberships: Vec<OrganizationGrant>,
    #[serde(default)]
    pub users: Vec<LiteLLMUserTable>,
    #[serde(default)]
    pub team_memberships: Vec<TeamMembershipRow>,
    #[serde(default)]
    pub teams: Vec<MemoryTeam>,
    #[serde(default)]
    pub team_tokens: Vec<LiteLLMVerificationToken>,
    #[serde(default)]
    pub user_tokens: Vec<LiteLLMVerificationToken>,
    #[serde(default)]
    pub jwt_mappings: Vec<JwtMappingRow>,
    // teams the transaction still sees with no roster, as a delete committed in between
    #[serde(default)]
    pub gone_rosters: BTreeSet<String>,
}

pub struct MemoryDatabase {
    pub seed: MemorySeed,
    pub failures: BTreeSet<FailurePoint>,
    pub effects: EffectLog,
}

#[must_use]
pub fn token_text(key: &LiteLLMVerificationToken) -> String {
    key.token
        .as_ref()
        .map(|token| token.expose_secret().to_owned())
        .unwrap_or_default()
}

#[must_use]
pub fn token_texts(keys: &[LiteLLMVerificationToken]) -> String {
    keys.iter()
        .map(token_text)
        .collect::<Vec<String>>()
        .join(",")
}

#[async_trait]
impl UserBatchSession for MemoryDatabase {
    async fn org_admin_org_ids(
        &self,
        filter: &OrgAdminFilter<'_>,
    ) -> Result<Vec<String>, UserBatchError> {
        self.effects
            .push(format!("org-admin-read:{}", filter.user_id));
        Ok(self
            .seed
            .org_memberships
            .iter()
            .filter(|grant| {
                grant.user_id.as_deref() == Some(filter.user_id)
                    && grant.user_role.as_deref() == Some(filter.user_role)
            })
            .filter_map(|grant| grant.organization_id.clone())
            .filter(|value| !value.is_empty())
            .collect())
    }

    async fn users_by_ids(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMUserTable>, UserBatchError> {
        Ok(self
            .seed
            .users
            .iter()
            .filter(|user| user_ids.contains(&user.user_id))
            .cloned()
            .collect())
    }

    async fn target_org_memberships(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<OrganizationGrant>, UserBatchError> {
        self.effects
            .push(format!("target-orgs-read:{}", user_ids.join(",")));
        Ok(self
            .seed
            .org_memberships
            .iter()
            .filter(|grant| {
                grant
                    .user_id
                    .as_deref()
                    .is_some_and(|user_id| user_ids.iter().any(|id| id == user_id))
            })
            .cloned()
            .collect())
    }

    async fn team_memberships(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<TeamMembershipRow>, UserBatchError> {
        self.effects
            .push(format!("team-memberships-read:{}", user_ids.join(",")));
        Ok(self
            .seed
            .team_memberships
            .iter()
            .filter(|membership| {
                membership
                    .user_id
                    .as_deref()
                    .is_some_and(|user_id| user_ids.iter().any(|id| id == user_id))
            })
            .cloned()
            .collect())
    }

    async fn delete_batch(
        &self,
        request: &BatchRequest<'_>,
    ) -> Result<UserBatchDeletion, BatchFailure> {
        self.effects.push("begin".to_owned());
        match delete_users_tx(self, self, request).await {
            Ok(deletion) => {
                self.effects.push("commit".to_owned());
                Ok(deletion)
            }
            Err(error) => {
                self.effects.push("rollback".to_owned());
                Err(error.failure())
            }
        }
    }
}
#[async_trait]
impl UserBatchTables for MemoryDatabase {
    async fn existing_teams(&self, team_ids: &[String]) -> Result<Vec<String>, UserBatchError> {
        self.effects
            .push(format!("teams-read:{}", team_ids.join(",")));
        Ok(self
            .seed
            .teams
            .iter()
            .filter(|team| team_ids.contains(&team.team_id))
            .map(|team| team.team_id.clone())
            .collect())
    }

    async fn user_keys(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, UserBatchError> {
        Ok(self
            .seed
            .user_tokens
            .iter()
            .filter(|key| {
                key.user_id
                    .as_deref()
                    .is_some_and(|user_id| user_ids.iter().any(|id| id == user_id))
            })
            .cloned()
            .collect())
    }

    async fn archive_user_tokens(
        &self,
        keys: &[LiteLLMVerificationToken],
        _caller: &CallerIdentity,
        changed_by: Option<&str>,
    ) -> Result<(), UserBatchError> {
        if self.failures.contains(&FailurePoint::Archive) {
            return Err(UserBatchError::MissingRow);
        }
        self.effects.push(format!(
            "archive:{}:{}",
            token_texts(keys),
            changed_by.unwrap_or_default()
        ));
        Ok(())
    }

    async fn delete_user_keys(&self, user_ids: &[String]) -> Result<(), UserBatchError> {
        self.effects
            .push(format!("tokens-delete:{}", user_ids.join(",")));
        Ok(())
    }

    async fn delete_invitations(&self, user_ids: &[String]) -> Result<(), UserBatchError> {
        self.effects
            .push(format!("invitations-delete:{}", user_ids.join(",")));
        Ok(())
    }

    async fn delete_org_memberships(&self, user_ids: &[String]) -> Result<(), UserBatchError> {
        self.effects
            .push(format!("org-memberships-delete:{}", user_ids.join(",")));
        Ok(())
    }

    async fn delete_team_memberships(&self, user_ids: &[String]) -> Result<(), UserBatchError> {
        self.effects
            .push(format!("team-memberships-delete:{}", user_ids.join(",")));
        Ok(())
    }

    async fn delete_users(&self, user_ids: &[String]) -> Result<(), UserBatchError> {
        if self.failures.contains(&FailurePoint::UserDelete) {
            return Err(UserBatchError::MissingRow);
        }
        self.effects
            .push(format!("users-delete:{}", user_ids.join(",")));
        Ok(())
    }
}
