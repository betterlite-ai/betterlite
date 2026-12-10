use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::daily_usage::{self, DailyUsageRow};
use crate::dashboard::{self, DashboardSeed, payload::JsonPayload};
use crate::dashboard_governance::{self, DashboardGovernanceSeed};
use crate::discovery_skills::DiscoverySeed;
use crate::error::FixtureError;
use crate::finops::{FinOpsSeed, model::secret_eq};
use crate::scim::ScimSeed;
use crate::search_tools::SearchSeed;
use crate::seed_validate::{unique, validate_grants, validate_references};

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseFixture {
    #[serde(default)]
    pub seed: FixtureSeed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureSeed {
    #[serde(default)]
    pub users: Vec<UserRow>,
    #[serde(default)]
    pub keys: Vec<KeyRow>,
    #[serde(default)]
    pub teams: Vec<TeamRow>,
    #[serde(default)]
    pub memberships: Vec<Membership>,
    #[serde(default)]
    pub organization_memberships: Vec<OrganizationMembershipRow>,
    #[serde(default)]
    pub budgets: Vec<BudgetRow>,
    #[serde(default)]
    pub projects: Vec<ProjectRow>,
    #[serde(default)]
    pub access_groups: Vec<AccessGroupRow>,
    #[serde(default)]
    pub jwt_mappings: Vec<JwtMapping>,
    #[serde(default)]
    pub daily_usage: Option<Vec<DailyUsageRow>>,
    #[serde(default)]
    pub finops: Option<FinOpsSeed>,
    #[serde(default)]
    pub scim: Option<ScimSeed>,
    #[serde(default)]
    pub discovery_skills: Option<DiscoverySeed>,
    #[serde(default)]
    pub search_tools: Option<SearchSeed>,
    #[serde(default)]
    pub dashboard: Option<DashboardSeed>,
    #[serde(default)]
    pub dashboard_governance: Option<DashboardGovernanceSeed>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyRow {
    pub token: SecretString,
    pub user_id: String,
    #[serde(default)]
    pub team_id: Option<String>,
    #[serde(default)]
    pub role: Option<CallerRole>,
    #[serde(default)]
    pub blocked: Option<bool>,
    #[serde(default)]
    pub expires: Option<DateTime<Utc>>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub allowed_routes: Vec<String>,
    #[serde(default)]
    pub access_group_ids: Vec<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, JsonPayload>,
}

impl PartialEq for KeyRow {
    fn eq(&self, other: &Self) -> bool {
        secret_eq(&self.token, &other.token)
            && self.user_id == other.user_id
            && self.team_id == other.team_id
            && self.role == other.role
            && self.blocked == other.blocked
            && self.expires == other.expires
            && self.models == other.models
            && self.allowed_routes == other.allowed_routes
            && self.access_group_ids == other.access_group_ids
            && self.project_id == other.project_id
            && self.metadata == other.metadata
    }
}

impl Eq for KeyRow {}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserRow {
    pub user_id: String,
    #[serde(default)]
    pub user_email: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
}

// TeamRowWire in seed_sql reads the null_lists key the row itself has no field for
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "crate::seed_sql::TeamRowWire")]
pub struct TeamRow {
    pub team_id: String,
    pub team_alias: Option<String>,
    pub models: Vec<String>,
    pub access_group_ids: Vec<String>,
    pub metadata: BTreeMap<String, JsonPayload>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Membership {
    pub user_id: String,
    pub team_id: String,
    #[serde(default)]
    pub budget_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrganizationMembershipRow {
    pub user_id: String,
    pub organization_id: String,
    #[serde(default)]
    pub user_role: Option<CallerRole>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetRow {
    pub budget_id: String,
    pub user_id: String,
    #[serde(default)]
    pub max_budget: Option<Decimal>,
    #[serde(default)]
    pub soft_budget: Option<Decimal>,
    #[serde(default)]
    pub allowed_models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRow {
    pub project_id: String,
    #[serde(default)]
    pub models: Vec<String>,
    pub created_by: String,
    pub updated_by: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessGroupRow {
    pub access_group_id: String,
    pub access_group_name: String,
    #[serde(default)]
    pub access_model_names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JwtMapping {
    pub subject: String,
    pub user_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallerRole {
    ProxyAdmin,
    ProxyAdminViewer,
    OrgAdmin,
    InternalUser,
    InternalUserViewer,
    Team,
    Customer,
}

impl CallerRole {
    #[must_use]
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::ProxyAdmin => "proxy_admin",
            Self::ProxyAdminViewer => "proxy_admin_viewer",
            Self::OrgAdmin => "org_admin",
            Self::InternalUser => "internal_user",
            Self::InternalUserViewer => "internal_user_viewer",
            Self::Team => "team",
            Self::Customer => "customer",
        }
    }
}

impl FixtureSeed {
    pub fn validate(&self) -> Result<(), FixtureError> {
        if !self.jwt_mappings.is_empty() {
            return Err(FixtureError::UnsupportedJwtMappings);
        }
        self.validate_identities()?;
        let mut roles = BTreeMap::new();
        for key in &self.keys {
            if let Some(role) = key.role
                && let Some(previous) = roles.insert(key.user_id.as_str(), role)
                && previous != role
            {
                return Err(FixtureError::ConflictingUserRole {
                    user_id: key.user_id.clone(),
                });
            }
        }
        validate_references(self)?;
        validate_grants(self)?;
        self.validate_extensions()
    }

    fn validate_identities(&self) -> Result<(), FixtureError> {
        unique(self.users.iter().map(|row| row.user_id.as_str()), "user")?;
        unique(self.keys.iter().map(|row| row.token.expose_secret()), "key")?;
        unique(self.teams.iter().map(|row| row.team_id.as_str()), "team")?;
        unique(
            self.memberships
                .iter()
                .map(|row| (row.user_id.as_str(), row.team_id.as_str())),
            "membership",
        )?;
        unique(
            self.budgets.iter().map(|row| row.budget_id.as_str()),
            "budget",
        )?;
        unique(
            self.projects.iter().map(|row| row.project_id.as_str()),
            "project",
        )?;
        unique(
            self.access_groups
                .iter()
                .map(|row| row.access_group_id.as_str()),
            "access group",
        )?;
        unique(
            self.access_groups
                .iter()
                .map(|row| row.access_group_name.as_str()),
            "access group name",
        )?;
        unique(
            self.jwt_mappings.iter().map(|row| row.subject.as_str()),
            "JWT mapping",
        )?;
        Ok(())
    }

    fn validate_extensions(&self) -> Result<(), FixtureError> {
        if let Some(rows) = &self.daily_usage {
            daily_usage::validate(rows, &self.keys)?;
        }
        if let Some(finops) = &self.finops {
            finops.validate(self)?;
        }
        if let Some(dashboard_seed) = &self.dashboard {
            dashboard::validate(dashboard_seed, self)?;
        }
        if let Some(governance) = &self.dashboard_governance {
            dashboard_governance::validate(governance, self)?;
        }
        if let Some(scim) = &self.scim {
            scim.validate(self)?;
        }
        Ok(())
    }

    #[must_use]
    pub fn key_hash(token: &str) -> String {
        let mut hash = Sha256::new();
        hash.update(token.as_bytes());
        hex::encode(hash.finalize())
    }
}
