use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::settings::JsonValue;
use rust_decimal::Decimal;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(super) endpoint: Endpoint,
    #[serde(default = "default_database")]
    pub(super) database: bool,
    #[serde(default = "default_allowed")]
    pub(super) allowed: bool,
    pub(super) caller: CallerSeed,
    pub(super) team_id: String,
    pub(super) user_id: String,
    pub(super) team: TeamSeed,
    #[serde(default)]
    pub(super) membership: Option<MembershipSeed>,
    #[serde(default)]
    pub(super) budgets: Vec<String>,
    #[serde(default)]
    pub(super) body: JsonValue,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Endpoint {
    Spend,
    Budget,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CallerSeed {
    #[serde(default)]
    pub(super) user_id: Option<String>,
    #[serde(default)]
    pub(super) user_role: Option<Role>,
}

// the LitellmUserRoles spellings the reset compares the caller against
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Role {
    ProxyAdmin,
    OrgAdmin,
    InternalUser,
}

impl Role {
    pub(super) const fn user_role(self) -> UserRole {
        match self {
            Self::ProxyAdmin => UserRole::ProxyAdmin,
            Self::OrgAdmin => UserRole::OrgAdmin,
            Self::InternalUser => UserRole::InternalUser,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TeamSeed {
    #[serde(default)]
    pub(super) member_budget_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MembershipSeed {
    #[serde(default)]
    pub(super) spend: Option<Decimal>,
    #[serde(default)]
    pub(super) budget_id: Option<String>,
    #[serde(default)]
    pub(super) max_budget: Option<Decimal>,
}

const fn default_database() -> bool {
    true
}

const fn default_allowed() -> bool {
    true
}
