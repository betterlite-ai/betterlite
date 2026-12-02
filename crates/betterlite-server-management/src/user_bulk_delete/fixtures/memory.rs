use std::collections::BTreeSet;

use async_trait::async_trait;
use betterlite_auth::auth_read::jwt_rows::JwtMappingRow;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::member::Member;
use secrecy::ExposeSecret as _;
use serde::Deserialize;

use super::log::EffectLog;
use crate::user_bulk_delete::batch::delete_users_tx;
use crate::user_bulk_delete::error::{BatchFailure, UserBatchError};
use crate::user_bulk_delete::rows::{OrganizationGrant, TeamMembershipRow};
use crate::user_bulk_delete::session::{BatchRequest, OrgAdminFilter, UserBatchSession};
use crate::user_bulk_delete::tables::{UserBatchDeletion, UserBatchTables};
use betterlite_server_base::audit_events::identity::CallerIdentity;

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

fn selected<T, F>(rows: &[T], keep: F) -> Vec<T>
where
    T: Clone,
    F: Fn(&T) -> bool,
{
    let mut kept = Vec::with_capacity(rows.len());
    for row in rows {
        if keep(row) {
            kept.push(row.clone());
        }
    }
    kept
}

fn by_user<T, F>(rows: &[T], user_ids: &[String], user: F) -> Vec<T>
where
    T: Clone,
    F: Fn(&T) -> &str,
{
    selected(rows, |row| {
        user_ids.iter().any(|want| want.as_str() == user(row))
    })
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
        Ok(self.read_admin_orgs(filter))
    }

    async fn users_by_ids(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMUserTable>, UserBatchError> {
        Ok(selected(&self.seed.users, |user| {
            user_ids.contains(&user.user_id)
        }))
    }

    async fn target_org_memberships(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<OrganizationGrant>, UserBatchError> {
        Ok(self.read_grants(user_ids))
    }

    async fn team_memberships(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<TeamMembershipRow>, UserBatchError> {
        Ok(self.read_memberships(user_ids))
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
impl MemoryDatabase {
    fn note(&self, label: &str, team_id: &str, user_ids: &[String]) {
        self.effects
            .push(format!("{label}:{team_id}:{}", user_ids.join(",")));
    }

    fn guard(&self, point: FailurePoint) -> Result<(), UserBatchError> {
        if self.failures.contains(&point) {
            return Err(UserBatchError::MissingRow);
        }
        Ok(())
    }

    fn read_admin_orgs(&self, filter: &OrgAdminFilter<'_>) -> Vec<String> {
        self.effects
            .push(format!("org-admin-read:{}", filter.user_id));
        let grants = selected(&self.seed.org_memberships, |grant| {
            grant.user_id.as_str() == filter.user_id
                && grant.user_role.as_deref() == Some(filter.user_role)
        });
        grants
            .into_iter()
            .map(|grant| grant.organization_id)
            .collect()
    }

    fn read_grants(&self, user_ids: &[String]) -> Vec<OrganizationGrant> {
        self.effects
            .push(format!("target-orgs-read:{}", user_ids.join(",")));
        by_user(&self.seed.org_memberships, user_ids, |grant| {
            grant.user_id.as_str()
        })
    }

    fn read_memberships(&self, user_ids: &[String]) -> Vec<TeamMembershipRow> {
        self.effects
            .push(format!("team-memberships-read:{}", user_ids.join(",")));
        by_user(&self.seed.team_memberships, user_ids, |row| {
            row.user_id.as_str()
        })
    }

    fn read_teams(&self, team_ids: &[String]) -> Vec<String> {
        self.effects
            .push(format!("teams-read:{}", team_ids.join(",")));
        let teams = selected(&self.seed.teams, |team| team_ids.contains(&team.team_id));
        teams.into_iter().map(|team| team.team_id).collect()
    }

    fn read_keys(&self, user_ids: &[String]) -> Vec<LiteLLMVerificationToken> {
        selected(&self.seed.user_tokens, |key| {
            key.user_id.as_ref().is_some_and(|id| user_ids.contains(id))
        })
    }
}

#[async_trait]
impl UserBatchTables for MemoryDatabase {
    async fn existing_teams(&self, team_ids: &[String]) -> Result<Vec<String>, UserBatchError> {
        Ok(self.read_teams(team_ids))
    }

    async fn user_keys(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, UserBatchError> {
        Ok(self.read_keys(user_ids))
    }

    async fn archive_user_tokens(
        &self,
        keys: &[LiteLLMVerificationToken],
        _caller: &CallerIdentity,
        changed_by: Option<&str>,
    ) -> Result<(), UserBatchError> {
        self.guard(FailurePoint::Archive)?;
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
        self.guard(FailurePoint::UserDelete)?;
        self.effects
            .push(format!("users-delete:{}", user_ids.join(",")));
        Ok(())
    }
}
