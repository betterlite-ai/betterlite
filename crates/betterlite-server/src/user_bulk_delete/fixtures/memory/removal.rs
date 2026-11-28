use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::member::Member;

use super::{FailurePoint, MemoryDatabase, token_texts};
use crate::audit_events::identity::CallerIdentity;
use crate::bulk_team_removal::error::BulkRemovalError;
use crate::bulk_team_removal::removal::RemovalTables;

#[async_trait]
impl RemovalTables for MemoryDatabase {
    async fn lock_team(&self, team_id: &str) -> Result<(), BulkRemovalError> {
        self.effects.push(format!("lock:{team_id}"));
        Ok(())
    }

    async fn roster(&self, team_id: &str) -> Result<Option<Vec<Member>>, BulkRemovalError> {
        self.effects.push(format!("roster:{team_id}"));
        if self.seed.gone_rosters.contains(team_id) {
            return Ok(None);
        }
        let members = self
            .seed
            .teams
            .iter()
            .find(|team| team.team_id == team_id)
            .map(|team| team.members.clone())
            .unwrap_or_default();
        Ok(Some(members))
    }

    async fn users(
        &self,
        user_ids: &[String],
        user_emails: &[String],
    ) -> Result<Vec<LiteLLMUserTable>, BulkRemovalError> {
        Ok(self
            .seed
            .users
            .iter()
            .filter(|user| {
                user_ids.contains(&user.user_id)
                    || user
                        .user_email
                        .as_ref()
                        .is_some_and(|email| user_emails.contains(email))
            })
            .cloned()
            .collect())
    }

    async fn tokens(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, BulkRemovalError> {
        Ok(self
            .seed
            .team_tokens
            .iter()
            .filter(|key| {
                key.team_id.as_deref() == Some(team_id)
                    && key
                        .user_id
                        .as_deref()
                        .is_some_and(|user_id| user_ids.iter().any(|id| id == user_id))
            })
            .cloned()
            .collect())
    }

    async fn write_roster(&self, team_id: &str, _kept: &[Member]) -> Result<(), BulkRemovalError> {
        self.effects.push(format!("roster-write:{team_id}"));
        Ok(())
    }

    async fn write_user_teams(
        &self,
        user_id: &str,
        teams: &[String],
    ) -> Result<(), BulkRemovalError> {
        self.effects
            .push(format!("teams-write:{user_id}:{}", teams.join(",")));
        Ok(())
    }

    async fn delete_memberships(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<(), BulkRemovalError> {
        self.effects.push(format!(
            "membership-delete:{team_id}:{}",
            user_ids.join(",")
        ));
        Ok(())
    }

    async fn archive_tokens(
        &self,
        keys: &[LiteLLMVerificationToken],
        _caller: &CallerIdentity,
    ) -> Result<(), BulkRemovalError> {
        if self.failures.contains(&FailurePoint::Archive) {
            return Err(BulkRemovalError::MissingRow);
        }
        self.effects.push(format!("archive:{}:", token_texts(keys)));
        Ok(())
    }

    async fn delete_tokens(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<(), BulkRemovalError> {
        self.effects
            .push(format!("token-delete:{team_id}:{}", user_ids.join(",")));
        Ok(())
    }
}
