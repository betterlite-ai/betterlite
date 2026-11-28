use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::member::Member;

use super::{FailurePoint, MemoryDatabase, by_user, selected, token_texts};
use crate::audit_events::identity::CallerIdentity;
use crate::bulk_team_removal::error::BulkRemovalError;
use crate::bulk_team_removal::removal::RemovalTables;

type RemovalResult<T> = Result<T, BulkRemovalError>;

impl MemoryDatabase {
    fn note(&self, label: &str, team_id: &str, user_ids: &[String]) {
        self.effects
            .push(format!("{label}:{team_id}:{}", user_ids.join(",")));
    }
}

#[async_trait]
impl RemovalTables for MemoryDatabase {
    async fn lock_team(&self, team_id: &str) -> RemovalResult<()> {
        self.effects.push(format!("lock:{team_id}"));
        Ok(())
    }

    async fn roster(&self, team_id: &str) -> RemovalResult<Option<Vec<Member>>> {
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
    ) -> RemovalResult<Vec<LiteLLMUserTable>> {
        Ok(selected(&self.seed.users, |user| {
            user_ids.contains(&user.user_id)
                || user
                    .user_email
                    .as_ref()
                    .is_some_and(|email| user_emails.contains(email))
        }))
    }

    async fn tokens(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> RemovalResult<Vec<LiteLLMVerificationToken>> {
        let team_keys = selected(&self.seed.team_tokens, |key| {
            key.team_id.as_deref() == Some(team_id)
        });
        Ok(by_user(&team_keys, user_ids, |key| key.user_id.as_deref()))
    }

    async fn write_roster(&self, team_id: &str, _kept: &[Member]) -> RemovalResult<()> {
        self.effects.push(format!("roster-write:{team_id}"));
        Ok(())
    }

    async fn write_user_teams(&self, user_id: &str, teams: &[String]) -> RemovalResult<()> {
        self.effects
            .push(format!("teams-write:{user_id}:{}", teams.join(",")));
        Ok(())
    }

    async fn delete_memberships(&self, team_id: &str, user_ids: &[String]) -> RemovalResult<()> {
        self.note("membership-delete", team_id, user_ids);
        Ok(())
    }

    async fn archive_tokens(
        &self,
        keys: &[LiteLLMVerificationToken],
        _caller: &CallerIdentity,
    ) -> RemovalResult<()> {
        if self.failures.contains(&FailurePoint::Archive) {
            return Err(BulkRemovalError::MissingRow);
        }
        self.effects.push(format!("archive:{}:", token_texts(keys)));
        Ok(())
    }

    async fn delete_tokens(&self, team_id: &str, user_ids: &[String]) -> RemovalResult<()> {
        self.note("token-delete", team_id, user_ids);
        Ok(())
    }
}
