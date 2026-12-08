use std::collections::BTreeMap;
use std::future::pending;

use async_trait::async_trait;
use betterlite_auth::auth_end_users::defaults::MemberBudgetError;
use betterlite_auth::auth_key_budgets::spend::{SpendReadError, SpendReader};
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::current_spend::SpendQuery;
use betterlite_auth::membership_load::error::MembershipLoadError;
use betterlite_auth::team_budget_admission::TeamAdmission;
use betterlite_auth::team_budget_admission::sources::{DefaultBudgetSource, MembershipSource};
use betterlite_db::budget_permission_rows::LiteLLMBudgetTable;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::resource_rows::project::ProjectTable;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredCipher};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;

use super::super::dependencies::DependencyObjectRows;
use super::super::error::ObjectReadError;

pub struct NoSpend {
    pub spend: Decimal,
}

#[async_trait]
impl SpendReader for NoSpend {
    async fn read_spend(&self, _query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError> {
        Ok(self.spend)
    }
}

pub struct NoDefaults;

#[async_trait]
impl DefaultBudgetSource for NoDefaults {
    async fn team_member_default(
        &self,
        _budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTable>, MemberBudgetError> {
        Ok(None)
    }
}

pub struct NoDurations;

impl DurationParser for NoDurations {
    fn seconds(&self, _spec: &str, _now: DateTime<Utc>) -> Option<i64> {
        None
    }
}

pub struct NoMemberships;

#[async_trait]
impl MembershipSource for NoMemberships {
    async fn team_membership(
        &self,
        _user_id: &str,
        _team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipLoadError> {
        Ok(None)
    }
}

static NO_SPEND: NoSpend = NoSpend {
    spend: Decimal::ZERO,
};
static NO_DEFAULTS: NoDefaults = NoDefaults;
static NO_DURATIONS: NoDurations = NoDurations;
static NO_MEMBERSHIPS: NoMemberships = NoMemberships;

#[must_use]
pub fn admission<'deps>(models: &'deps ModelAccessContext<'deps>) -> TeamAdmission<'deps> {
    TeamAdmission {
        reader: &NO_SPEND,
        memberships: &NO_MEMBERSHIPS,
        defaults: &NO_DEFAULTS,
        member_alerts: None,
        team_alerts: None,
        durations: &NO_DURATIONS,
        models,
        now: DateTime::UNIX_EPOCH,
    }
}

#[must_use]
pub fn model_context(global_aliases: &BTreeMap<String, String>) -> ModelAccessContext<'_> {
    ModelAccessContext {
        view: None,
        global_model_aliases: global_aliases,
        compaction: None,
        provider: &UnresolvedProviderInference,
        max_recurse_depth: 100,
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub enum ObjectsFailure {
    #[default]
    None,
    Membership,
    Organization,
    Project,
    Pending,
}

#[derive(Default)]
pub struct ObjectsPort {
    pub membership: Option<LiteLLMTeamMembership>,
    pub organization: Option<OrganizationTable>,
    pub project: Option<ProjectTable>,
    pub failure: ObjectsFailure,
}

#[async_trait]
impl DependencyObjectRows for ObjectsPort {
    async fn team_membership(
        &self,
        _user_id: &str,
        _team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipLoadError> {
        if self.failure == ObjectsFailure::Pending {
            pending::<()>().await;
        }
        if self.failure == ObjectsFailure::Membership {
            return Err(MembershipLoadError::NoDatabase);
        }
        Ok(self.membership.clone())
    }

    async fn organization(
        &self,
        _organization_id: &str,
    ) -> Result<Option<OrganizationTable>, ObjectReadError> {
        if self.failure == ObjectsFailure::Organization {
            return Err(ObjectReadError::Organization(Box::new(
                DbError::NoDbConnected,
            )));
        }
        Ok(self.organization.clone())
    }

    async fn project(&self, _project_id: &str) -> Result<Option<ProjectTable>, ObjectReadError> {
        if self.failure == ObjectsFailure::Project {
            return Err(ObjectReadError::Project(Box::new(DbError::NoDbConnected)));
        }
        Ok(self.project.clone())
    }
}

#[must_use]
pub const fn keyless_cipher() -> DbCipher {
    StoredCipher {
        settings: CipherSettings {
            signing_key: None,
            algorithm: Algorithm::Aes256Gcm,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}
