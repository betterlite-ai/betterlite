use std::collections::BTreeMap;
use std::convert::Infallible;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTableFull};
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::table_ops::{TableOpsError, rows::RowError};
use betterlite_db::team_repository::decoder::{TeamRecord, TeamRecordError, decode_team_record};
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use serde::Deserialize;

pub mod postgres;

use crate::team_limits::memberships::MembershipError as StoredMembershipError;
use crate::team_list_query::TeamListQueryError;

pub const DATABASE_NOT_CONNECTED: &str = "Database not connected. Connect a database to your proxy - https://docs.litellm.ai/docs/simple_proxy#managing-auth---virtual-keys";

// A raw find_unique row plus the relation the endpoint only decodes for a caller who manages the team.
#[derive(Debug, Clone)]
pub struct TeamRow {
    pub team: LiteLLMTeamTable,
    pub organization: Option<JsonData>,
}

#[derive(Debug, thiserror::Error)]
pub enum TeamInfoRowError {
    #[error("the stored team row is not a JSON object")]
    NotAnObject,
    #[error("the stored team row cannot be decoded")]
    Team(#[from] TeamRecordError),
    #[error("the stored organization row cannot be decoded")]
    Organization,
}

impl TeamRow {
    pub fn from_value(value: JsonData) -> Result<Self, TeamInfoRowError> {
        let JsonData::Object(fields) = value else {
            return Err(TeamInfoRowError::NotAnObject);
        };
        let organization = fields
            .get("litellm_organization_table")
            .filter(|found| !matches!(found, JsonData::Null))
            .cloned();
        // team writes store the model's JSON columns as text, as Prisma stores json.dumps
        let record = TeamRecord {
            fields: fields.into_iter().collect(),
        };
        let team = decode_team_record(Some(&record))?.ok_or(TeamInfoRowError::NotAnObject)?;
        Ok(Self { team, organization })
    }

    // _parent_organization_models: no org is None, an org without models is []
    pub fn organization_models(&self) -> Result<Option<Vec<String>>, TeamInfoRowError> {
        let Some(organization) = &self.organization else {
            return Ok(None);
        };
        let JsonData::Object(fields) = organization else {
            return Err(TeamInfoRowError::Organization);
        };
        let Some(models) = fields.get("models") else {
            return Ok(Some(Vec::new()));
        };
        let JsonData::Array(items) = models else {
            return Err(TeamInfoRowError::Organization);
        };
        let mut decoded = Vec::with_capacity(items.len());
        for item in items {
            let JsonData::String(model) = item else {
                return Err(TeamInfoRowError::Organization);
            };
            decoded.push(model.clone());
        }
        Ok(Some(decoded))
    }
}

// The LiteLLM_UserTable columns member hydration reads
#[derive(Debug, Clone, Deserialize)]
pub struct UserRow {
    pub user_id: String,
    #[serde(default)]
    pub user_email: Option<String>,
    #[serde(default)]
    pub user_alias: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum TeamInfoStoreError {
    #[error(transparent)]
    Keys(#[from] TableOpsError<Infallible>),
    #[error(transparent)]
    Membership(#[from] StoredMembershipError),
    #[error(transparent)]
    AccessGroups(#[from] TeamListQueryError),
    #[error(transparent)]
    Database(#[from] DbError),
    #[error("a stored row cannot be decoded")]
    Decode(#[from] serde_json::Error),
    #[error(transparent)]
    Budget(#[from] RowError),
}

// The reads team_info performs against the database, in the order the endpoint makes them.
#[async_trait]
pub trait TeamInfoStore: Send + Sync {
    async fn team(&self, team_id: &str) -> Result<Option<JsonData>, TeamInfoStoreError>;
    async fn keys(
        &self,
        team_id: &str,
        limit: Option<i64>,
    ) -> Result<Vec<LiteLLMVerificationToken>, TeamInfoStoreError>;
    async fn memberships(
        &self,
        team_id: &str,
    ) -> Result<Vec<LiteLLMTeamMembership>, TeamInfoStoreError>;
    async fn budget(
        &self,
        budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTableFull>, TeamInfoStoreError>;
    async fn users(&self, user_ids: &[String]) -> Result<Vec<UserRow>, TeamInfoStoreError>;
    async fn access_groups(
        &self,
        ids: &[String],
    ) -> Result<BTreeMap<String, AccessGroupTable>, TeamInfoStoreError>;
}
