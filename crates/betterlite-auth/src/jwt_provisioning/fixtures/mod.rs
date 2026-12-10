#![cfg(test)]

pub mod rows;
pub mod writes;

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;

use crate::auth_cache::AuthCacheError;
use crate::auth_end_users::object::{EndUserObjectError, EndUserRequest};
use crate::auth_org_lookup::organization::OrgLookup;
use crate::auth_org_lookup::ports::{OrgCache, OrgStore, StoreAnswer};
use crate::auth_prefetch::rows::CachedProject;
use crate::auth_team_lookup::error::TeamLookupError;
use crate::auth_team_lookup::lookup::TeamRequest;
use crate::auth_user_lookup::error::UserLookupError;
use crate::auth_user_lookup::lookup::UserLookupRequest;
use crate::identity_grants::loaders::{MembershipLoader, TeamLoader, UserLoader};
use crate::identity_grants::resolver::GrantResolver;
use crate::membership_load::error::MembershipLoadError;

use super::ports::EndUserRead;

pub type Log = Arc<Mutex<Vec<String>>>;

#[must_use]
pub fn log() -> Log {
    Arc::new(Mutex::new(Vec::new()))
}

#[must_use]
pub fn recorded(log: &Log) -> Vec<String> {
    log.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

pub(crate) fn record(log: &Log, line: String) {
    log.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(line);
}

// The scripted answers the identity reader returns, one read each.
pub struct IdentityWorld {
    log: Log,
    user: Mutex<Option<Result<Option<LiteLLMUserTable>, UserLookupError>>>,
    membership: Mutex<Option<Result<Option<LiteLLMTeamMembership>, MembershipLoadError>>>,
}

impl IdentityWorld {
    #[must_use]
    pub fn new(log: Log) -> Self {
        Self {
            log,
            user: Mutex::new(None),
            membership: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn with_user(self, answer: Result<Option<LiteLLMUserTable>, UserLookupError>) -> Self {
        *self.user.lock().unwrap_or_else(PoisonError::into_inner) = Some(answer);
        self
    }

    #[must_use]
    pub fn with_membership(
        self,
        answer: Result<Option<LiteLLMTeamMembership>, MembershipLoadError>,
    ) -> Self {
        *self
            .membership
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(answer);
        self
    }

    #[must_use]
    pub const fn resolver(&self) -> GrantResolver<'_, Self, Self, Self> {
        GrantResolver {
            users: self,
            teams: self,
            memberships: self,
        }
    }
}

#[async_trait]
impl UserLoader for IdentityWorld {
    async fn load_user(
        &self,
        request: UserLookupRequest<'_>,
    ) -> Result<Option<LiteLLMUserTable>, UserLookupError> {
        record(
            &self.log,
            format!(
                "user:{}:{}:{}:{}",
                request.user_id.unwrap_or("None"),
                request.user_email.unwrap_or("None"),
                request.sso_user_id.unwrap_or("None"),
                request.user_id_upsert,
            ),
        );
        self.user
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .expect("one scripted user read")
    }
}

#[async_trait]
impl TeamLoader for IdentityWorld {
    async fn load_team(
        &self,
        _request: TeamRequest<'_>,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        panic!("resolve_identity never reads a team")
    }
}

#[async_trait]
impl MembershipLoader for IdentityWorld {
    async fn load_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipLoadError> {
        record(&self.log, format!("membership:{user_id}:{team_id}"));
        self.membership
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .expect("one scripted membership read")
    }
}

// The organization rows B879 reads, recorded on the shared log.
pub struct RecordingOrgStore {
    log: Log,
    org: Mutex<Option<Option<String>>>,
    aliases: Mutex<Option<Vec<String>>>,
}

impl RecordingOrgStore {
    #[must_use]
    pub fn new(log: Log) -> Self {
        Self {
            log,
            org: Mutex::new(None),
            aliases: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn with_org(self, row: Option<String>) -> Self {
        *self.org.lock().unwrap_or_else(PoisonError::into_inner) = Some(row);
        self
    }

    #[must_use]
    pub fn with_alias_rows(self, rows: Vec<String>) -> Self {
        *self.aliases.lock().unwrap_or_else(PoisonError::into_inner) = Some(rows);
        self
    }
}

#[async_trait]
impl OrgStore for RecordingOrgStore {
    async fn find_org(&self, org_id: &str, include_budget: bool) -> StoreAnswer<Option<String>> {
        record(&self.log, format!("org:{org_id}:{include_budget}"));
        Ok(self
            .org
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .unwrap_or(None))
    }

    async fn find_by_alias(&self, org_alias: &str) -> StoreAnswer<Vec<String>> {
        record(&self.log, format!("alias:{org_alias}"));
        Ok(self
            .aliases
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .unwrap_or_default())
    }

    async fn find_project(&self, _project_id: &str) -> StoreAnswer<Option<String>> {
        Ok(None)
    }
}

// the fake cache stores neither an organization nor a project: every write reports the same empty result
type CacheWrite = Result<(), AuthCacheError>;

pub struct EmptyOrgCache;

#[async_trait]
impl OrgCache for EmptyOrgCache {
    async fn read_org(
        &self,
        _key: &str,
        _local_only: bool,
    ) -> Result<Option<OrganizationTable>, AuthCacheError> {
        Ok(None)
    }

    async fn write_org(&self, _key: &str, _org: &OrganizationTable, _ttl: f64) -> CacheWrite {
        Ok(())
    }

    async fn read_project(&self, _key: &str) -> Result<Option<CachedProject>, AuthCacheError> {
        Ok(None)
    }

    async fn write_project(&self, _key: &str, _project: &CachedProject, _ttl: f64) -> CacheWrite {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        60.0_f64
    }
}

#[must_use]
pub fn org_lookup(store: Arc<RecordingOrgStore>) -> OrgLookup {
    OrgLookup {
        store: Some(store),
        cache: Arc::new(EmptyOrgCache),
        in_memory_ttl: 0.0_f64,
    }
}

// B739's read, recorded on the shared log, with an optional row.
pub struct RecordingEndUsers {
    log: Log,
    row: Mutex<Option<LiteLLMEndUserTable>>,
}

impl RecordingEndUsers {
    #[must_use]
    pub fn new(log: Log) -> Self {
        Self {
            log,
            row: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn with_row(self, row: LiteLLMEndUserTable) -> Self {
        *self.row.lock().unwrap_or_else(PoisonError::into_inner) = Some(row);
        self
    }
}

#[async_trait]
impl EndUserRead for RecordingEndUsers {
    async fn get_end_user_object(
        &self,
        request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserObjectError> {
        record(
            &self.log,
            format!("end_user:{}", request.end_user_id.unwrap_or("None")),
        );
        Ok(self
            .row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }
}
