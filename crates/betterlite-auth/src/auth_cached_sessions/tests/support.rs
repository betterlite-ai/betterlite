use std::collections::BTreeMap;
use std::mem::take;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_cache::dual_cache::DualCacheError;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_exception::ProxyException;
use chrono::{DateTime, FixedOffset};
use secrecy::{ExposeSecret as _, SecretString};

use crate::auth_cache::AuthCacheError;
use crate::auth_end_users::object::{EndUserObjectError, EndUserRequest};
use crate::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use crate::auth_prefetch::fill::PrefetchError;
use crate::auth_team_lookup::error::{TeamFailure, TeamLookupError};
use crate::end_user_identity::resolve::ResolveError;
use crate::identity_grants::denial::PublicDenial;
use crate::identity_store::error::IdentityStoreError;
use crate::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use crate::session_token_codec::builders::SessionTokenError;

use super::super::ports::{
    CachedTokenSource, EndUserIdSource, EndUserSource, EndUserSourceError, IdentityPrefetcher,
};
use super::super::request::{
    CachedSessionDependencies, CachedSessionOutcome, CachedSessionRequest,
};

#[derive(Default)]
pub(super) struct Harness {
    pub(super) resolve: Mutex<ResolveScript>,
    pub(super) resolve_calls: Mutex<Vec<Option<String>>>,
    pub(super) resolve_fails: AtomicBool,
    pub(super) prefetch_keys: Mutex<Vec<String>>,
    pub(super) prefetch_fails: AtomicBool,
    pub(super) object: Mutex<ObjectScript>,
    pub(super) object_calls: Mutex<Vec<Option<String>>>,
    pub(super) default_budget: Mutex<DefaultScript>,
    pub(super) default_calls: AtomicUsize,
    pub(super) cached: Mutex<CacheScript>,
    pub(super) cached_calls: Mutex<Vec<String>>,
    pub(super) blob: Mutex<BlobScript>,
    pub(super) blob_calls: Mutex<Vec<String>>,
    pub(super) refreshed: Mutex<RefreshScript>,
    pub(super) refresh_calls: AtomicUsize,
    pub(super) team: Mutex<TeamScript>,
    pub(super) team_calls: Mutex<Vec<String>>,
    pub(super) evicted: Mutex<Vec<String>>,
}

#[derive(Clone, Default)]
pub(super) enum ResolveScript {
    #[default]
    Header,
    Scripted(Option<String>),
}

#[derive(Default)]
pub(super) enum ObjectScript {
    #[default]
    Missing,
    Row(Box<LiteLLMEndUserTable>),
    Budget,
    Lookup,
}

#[derive(Default)]
pub(super) enum DefaultScript {
    #[default]
    Missing,
    Row(Box<LiteLLMBudgetTable>),
}

#[derive(Default)]
pub(super) enum CacheScript {
    #[default]
    Miss,
    Token(Box<UserAPIKeyAuth>),
    Failure,
}

#[derive(Default)]
pub(super) enum BlobScript {
    #[default]
    Skip,
    Token(Box<UserAPIKeyAuth>),
    Failure,
}

#[derive(Default)]
pub(super) enum RefreshScript {
    #[default]
    Clone,
    Token(Box<UserAPIKeyAuth>),
    Denial,
}

#[derive(Default)]
pub(super) enum TeamScript {
    #[default]
    Missing,
    Row(Box<LiteLLMTeamTableCachedObj>),
    Error,
}

#[async_trait]
impl EndUserIdSource for Harness {
    async fn resolve_end_user_id(
        &self,
        raw_end_user_id: Option<&str>,
    ) -> Result<Option<String>, ResolveError> {
        self.resolve_calls
            .lock()
            .unwrap()
            .push(raw_end_user_id.map(str::to_owned));
        if self.resolve_fails.load(Ordering::Relaxed) {
            return Err(resolve_error());
        }
        // an unscripted resolver hands the header value through, as the production one does
        let script = self.resolve.lock().unwrap().clone();
        Ok(match script {
            ResolveScript::Header => raw_end_user_id.map(str::to_owned),
            ResolveScript::Scripted(resolved) => resolved,
        })
    }
}

#[async_trait]
impl IdentityPrefetcher for Harness {
    async fn prefetch(&self, cache_keys: &[String]) -> Result<(), PrefetchError> {
        self.prefetch_keys
            .lock()
            .unwrap()
            .extend_from_slice(cache_keys);
        if self.prefetch_fails.load(Ordering::Relaxed) {
            return Err(PrefetchError::Shape);
        }
        Ok(())
    }
}

#[async_trait]
impl EndUserSource for Harness {
    async fn end_user_object(
        &self,
        request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserSourceError> {
        self.object_calls
            .lock()
            .unwrap()
            .push(request.end_user_id.map(str::to_owned));
        let script = take(&mut *self.object.lock().unwrap());
        match script {
            ObjectScript::Missing => Ok(None),
            ObjectScript::Row(row) => Ok(Some(*row)),
            ObjectScript::Budget => Err(budget_error()),
            ObjectScript::Lookup => Err(EndUserSourceError::Lookup(EndUserObjectError::NoDatabase)),
        }
    }

    async fn default_end_user_budget(
        &self,
    ) -> Result<Option<LiteLLMBudgetTable>, EndUserSourceError> {
        self.default_calls.fetch_add(1, Ordering::Relaxed);
        let script = take(&mut *self.default_budget.lock().unwrap());
        match script {
            DefaultScript::Missing => Ok(None),
            DefaultScript::Row(row) => Ok(Some(*row)),
        }
    }
}

#[async_trait]
impl CachedTokenSource for Harness {
    async fn cached_token(&self, hashed_token: &str) -> Result<UserAPIKeyAuth, IdentityStoreError> {
        self.cached_calls
            .lock()
            .unwrap()
            .push(hashed_token.to_owned());
        let script = take(&mut *self.cached.lock().unwrap());
        match script {
            CacheScript::Miss | CacheScript::Failure => {
                Err(IdentityStoreError::PrincipalMissingSourceKey)
            }
            CacheScript::Token(token) => Ok(*token),
        }
    }

    async fn blob_token(
        &self,
        presented: &SecretString,
    ) -> Result<Option<UserAPIKeyAuth>, SessionTokenError> {
        self.blob_calls
            .lock()
            .unwrap()
            .push(presented.expose_secret().to_owned());
        let script = take(&mut *self.blob.lock().unwrap());
        match script {
            BlobScript::Skip => Ok(None),
            BlobScript::Token(token) => Ok(Some(*token)),
            BlobScript::Failure => Err(SessionTokenError::MissingSecret),
        }
    }

    async fn refreshed_session_token(
        &self,
        token: &UserAPIKeyAuth,
    ) -> Result<UserAPIKeyAuth, PublicDenial> {
        self.refresh_calls.fetch_add(1, Ordering::Relaxed);
        let script = take(&mut *self.refreshed.lock().unwrap());
        match script {
            RefreshScript::Clone => Ok(token.clone()),
            RefreshScript::Token(refreshed) => Ok(*refreshed),
            RefreshScript::Denial => Err(PublicDenial::NotAMember {
                team_id: "t1".to_owned(),
            }),
        }
    }

    async fn cached_team(
        &self,
        team_id: &str,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        self.team_calls.lock().unwrap().push(team_id.to_owned());
        let script = take(&mut *self.team.lock().unwrap());
        match script {
            TeamScript::Missing => Err(TeamLookupError::NotInCache {
                team_id: team_id.to_owned(),
            }),
            TeamScript::Row(row) => Ok(*row),
            TeamScript::Error => Err(TeamLookupError::TeamUnavailable {
                team_id: team_id.to_owned(),
                cause: Box::new(TeamFailure::Throttled),
            }),
        }
    }

    async fn evict_key(&self, presented: &SecretString) {
        self.evicted
            .lock()
            .unwrap()
            .push(presented.expose_secret().to_owned());
    }
}

// the request-time resolver failure, outside LiteLLM's enrichment try, that reaches the handler
fn resolve_error() -> ResolveError {
    ResolveError::CacheRead(AuthCacheError::from(DualCacheError::UnrepresentableValue))
}

fn budget_error() -> EndUserSourceError {
    EndUserSourceError::BudgetExceeded {
        message: "budget gone".to_owned(),
        status_code: None,
        llm_provider: "openai".to_owned(),
    }
}

pub(super) fn dependencies(harness: &Harness) -> CachedSessionDependencies<'_> {
    CachedSessionDependencies {
        end_user_ids: harness,
        prefetch: harness,
        end_users: harness,
        tokens: harness,
        has_database: true,
        ui_login: None,
        max_end_user_budget_id: None,
        minimum_custom_key_length: 16,
        master_key: None,
    }
}

pub(super) fn request<'req>(
    api_key: &'req SecretString,
    resolved_token: Option<&'req UserAPIKeyAuth>,
    raw_end_user_id: Option<&'req str>,
    now: DateTime<FixedOffset>,
) -> CachedSessionRequest<'req> {
    CachedSessionRequest {
        api_key,
        resolved_token,
        raw_end_user_id,
        parent_otel_span: None,
        now,
    }
}

pub(super) fn now_at(text: &str) -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339(text).unwrap()
}

pub(super) fn presented(text: &str) -> SecretString {
    SecretString::from(text.to_owned())
}

pub(super) fn token(fields: &str) -> UserAPIKeyAuth {
    let values: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(values)).unwrap()
}

pub(super) fn end_user_row(fields: &str) -> LiteLLMEndUserTable {
    serde_json::from_str(fields).unwrap()
}

pub(super) fn budget_row(fields: &str) -> LiteLLMBudgetTable {
    serde_json::from_str(fields).unwrap()
}

pub(super) fn team_row(fields: &str) -> LiteLLMTeamTableCachedObj {
    serde_json::from_str(fields).unwrap()
}

pub(super) fn ok_token(result: Result<CachedSessionOutcome, Box<AuthFailure>>) -> UserAPIKeyAuth {
    let Ok(outcome) = result else {
        panic!("expected a resolved session");
    };
    let Some(token) = outcome.token else {
        panic!("expected a token");
    };
    token
}

pub(super) fn failure(result: Result<CachedSessionOutcome, Box<AuthFailure>>) -> ProxyException {
    let Err(error) = result else {
        panic!("expected a failure");
    };
    as_proxy_exception(&error).exception().clone()
}
