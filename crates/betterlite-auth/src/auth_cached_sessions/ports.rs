use async_trait::async_trait;
use betterlite_db::budget_permission_rows::LiteLLMBudgetTable;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use secrecy::SecretString;

use crate::auth_end_users::object::{EndUserObjectError, EndUserRequest};
use crate::auth_prefetch::fill::PrefetchError;
use crate::auth_team_lookup::error::TeamLookupError;
use crate::end_user_identity::resolve::ResolveError;
use crate::identity_grants::denial::PublicDenial;
use crate::identity_store::error::IdentityStoreError;
use crate::resolved_key::auth::UserAPIKeyAuth;
use crate::session_token_codec::builders::SessionTokenError;

#[async_trait]
pub trait EndUserIdSource: Send + Sync {
    async fn resolve_end_user_id(
        &self,
        raw_end_user_id: Option<&str>,
    ) -> Result<Option<String>, ResolveError>;
}

#[async_trait]
pub trait IdentityPrefetcher: Send + Sync {
    async fn prefetch(&self, cache_keys: &[String]) -> Result<(), PrefetchError>;
}

#[derive(Debug, thiserror::Error)]
pub enum EndUserSourceError {
    #[error(transparent)]
    Lookup(#[from] EndUserObjectError),
    #[error("{message}")]
    BudgetExceeded {
        message: String,
        status_code: Option<u16>,
        llm_provider: String,
    },
}

#[async_trait]
pub trait EndUserSource: Send + Sync {
    async fn end_user_object(
        &self,
        request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserSourceError>;

    async fn default_end_user_budget(
        &self,
    ) -> Result<Option<LiteLLMBudgetTable>, EndUserSourceError>;
}

#[async_trait]
pub trait CachedTokenSource: Send + Sync {
    async fn cached_token(&self, hashed_token: &str) -> Result<UserAPIKeyAuth, IdentityStoreError>;

    async fn blob_token(
        &self,
        presented: &SecretString,
    ) -> Result<Option<UserAPIKeyAuth>, SessionTokenError>;

    async fn refreshed_session_token(
        &self,
        token: &UserAPIKeyAuth,
    ) -> Result<UserAPIKeyAuth, PublicDenial>;

    async fn cached_team(
        &self,
        team_id: &str,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError>;

    async fn evict_key(&self, presented: &SecretString);
}
