use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_management::user_info::source::{
    AdminRows, UserInfoStore, UserInfoStoreError,
};
use serde::Deserialize;

use super::Call;

// the admin query's one row: both json_agg columns, either of which a real query returns as null
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AdminRowsInput {
    #[serde(default)]
    pub(super) teams: Option<Vec<LiteLLMTeamTable>>,
    #[serde(default)]
    pub(super) keys: Option<Vec<LiteLLMVerificationToken>>,
}

pub(super) fn store_of(call: &Call) -> Option<FakeStore> {
    if !call.database {
        return None;
    }
    let admin = call
        .admin_rows
        .as_ref()
        .map_or_else(AdminRows::default, |rows| AdminRows {
            teams: rows.teams.clone().unwrap_or_default(),
            keys: rows.keys.clone().unwrap_or_default(),
        });
    Some(FakeStore {
        users: call.users.clone(),
        keys: call.keys.clone(),
        teams: call.teams.clone(),
        admin,
    })
}

pub(super) struct FakeStore {
    users: Vec<LiteLLMUserTable>,
    keys: Vec<LiteLLMVerificationToken>,
    teams: Vec<LiteLLMTeamTable>,
    admin: AdminRows,
}

#[async_trait]
impl UserInfoStore for FakeStore {
    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserInfoStoreError> {
        self.user_with_object_permission(user_id).await
    }

    async fn user_with_object_permission(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, UserInfoStoreError> {
        Ok(self
            .users
            .iter()
            .find(|row| row.user_id == user_id)
            .cloned())
    }

    async fn keys(
        &self,
        user_id: &str,
    ) -> Result<Vec<LiteLLMVerificationToken>, UserInfoStoreError> {
        let mut owned = Vec::new();
        for key in &self.keys {
            if key.user_id.as_deref() == Some(user_id) {
                owned.push(key.clone());
            }
        }
        Ok(owned)
    }

    async fn teams(
        &self,
        team_ids: &[String],
    ) -> Result<Vec<LiteLLMTeamTable>, UserInfoStoreError> {
        Ok(self
            .teams
            .iter()
            .filter(|team| team_ids.contains(&team.fields.base.team_id))
            .cloned()
            .collect())
    }

    async fn admin_rows(&self) -> Result<AdminRows, UserInfoStoreError> {
        Ok(self.admin.clone())
    }
}
