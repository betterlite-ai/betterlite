use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;

use crate::daily_usage::{self, DailyUsageRow};
use crate::dashboard::{self, DashboardSeed};
use crate::dashboard_governance::{self, DashboardGovernanceSeed};
use crate::discovery_skills::DiscoverySeed;
use crate::error::FixtureError;
use crate::finops::FinOpsSeed;
use crate::scim::ScimSeed;
use crate::search_tools::SearchSeed;
use crate::seed_sql::validate_grants;

// the remaining stored rows sit in seed_sql beside the statements that write them, and this module re-exports them
pub use crate::seed_sql::{AccessGroupRow, BudgetRow, Membership, ProjectRow, TeamRow, UserRow};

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
}

impl PartialEq for KeyRow {
    fn eq(&self, other: &Self) -> bool {
        bool::from(
            self.token
                .expose_secret()
                .as_bytes()
                .ct_eq(other.token.expose_secret().as_bytes()),
        ) && self.user_id == other.user_id
            && self.team_id == other.team_id
            && self.role == other.role
            && self.blocked == other.blocked
            && self.expires == other.expires
            && self.models == other.models
            && self.allowed_routes == other.allowed_routes
            && self.access_group_ids == other.access_group_ids
            && self.project_id == other.project_id
    }
}

impl Eq for KeyRow {}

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
        let users: BTreeSet<&str> = self.users.iter().map(|row| row.user_id.as_str()).collect();
        let teams: BTreeSet<&str> = self.teams.iter().map(|row| row.team_id.as_str()).collect();
        validate_references(&users, &teams, self)?;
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

fn validate_references(
    users: &BTreeSet<&str>,
    teams: &BTreeSet<&str>,
    seed: &FixtureSeed,
) -> Result<(), FixtureError> {
    for key in &seed.keys {
        ensure_reference(users, &key.user_id, "key")?;
        if let Some(team_id) = &key.team_id
            && !teams.contains(team_id.as_str())
        {
            return Err(FixtureError::MissingReference {
                relation: "key",
                kind: "team",
                identity: team_id.clone(),
            });
        }
    }
    for membership in &seed.memberships {
        ensure_reference(users, &membership.user_id, "membership")?;
        ensure_reference(teams, &membership.team_id, "membership")?;
    }
    for budget in &seed.budgets {
        ensure_reference(users, &budget.user_id, "budget")?;
    }
    for mapping in &seed.jwt_mappings {
        ensure_reference(users, &mapping.user_id, "JWT mapping")?;
    }
    Ok(())
}

fn ensure_reference(
    principals: &BTreeSet<&str>,
    identity: &str,
    relation: &'static str,
) -> Result<(), FixtureError> {
    if !principals.contains(identity) {
        return Err(FixtureError::MissingReference {
            relation,
            kind: "principal",
            identity: identity.to_owned(),
        });
    }
    Ok(())
}

fn unique<T, I>(values: I, kind: &'static str) -> Result<(), FixtureError>
where
    T: Ord,
    I: IntoIterator<Item = T>,
{
    let mut seen = BTreeSet::new();
    for (index, value) in values.into_iter().enumerate() {
        if !seen.insert(value) {
            return Err(FixtureError::DuplicateIdentity { kind, index });
        }
    }
    Ok(())
}
