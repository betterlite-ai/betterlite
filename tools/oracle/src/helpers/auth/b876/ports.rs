use async_trait::async_trait;
use betterlite_auth::auth_cached_sessions::ports::{
    CachedTokenSource, EndUserIdSource, EndUserSource, EndUserSourceError, IdentityPrefetcher,
};
use betterlite_auth::auth_end_users::object::{EndUserObjectError, EndUserRequest};
use betterlite_auth::auth_prefetch::fill::PrefetchError;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::end_user_identity::resolve::ResolveError;
use betterlite_auth::identity_grants::denial::PublicDenial;
use betterlite_auth::identity_store::error::IdentityStoreError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::session_token_codec::builders::SessionTokenError;
use betterlite_db::budget_permission_rows::LiteLLMBudgetTable;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use secrecy::SecretString;

use super::Ports;

#[async_trait]
impl EndUserIdSource for Ports {
    async fn resolve_end_user_id(
        &self,
        raw_end_user_id: Option<&str>,
    ) -> Result<Option<String>, ResolveError> {
        Ok(raw_end_user_id.map(str::to_owned))
    }
}

#[async_trait]
impl IdentityPrefetcher for Ports {
    async fn prefetch(&self, _cache_keys: &[String]) -> Result<(), PrefetchError> {
        Ok(())
    }
}

#[async_trait]
impl EndUserSource for Ports {
    async fn end_user_object(
        &self,
        _request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserSourceError> {
        // get_end_user_object raises before any lookup when no database is wired
        if !self.database {
            return Err(EndUserSourceError::Lookup(EndUserObjectError::NoDatabase));
        }
        if let Some(script) = self.budget_error.as_ref() {
            return Err(EndUserSourceError::BudgetExceeded {
                message: script.message.clone(),
                status_code: script.status_code,
                llm_provider: script.llm_provider.clone(),
            });
        }
        // a missing row answers None, and the caller then applies the configured default budget
        Ok(self.end_user.clone())
    }

    async fn default_end_user_budget(
        &self,
    ) -> Result<Option<LiteLLMBudgetTable>, EndUserSourceError> {
        Ok(self.default_budget.clone())
    }
}

#[async_trait]
impl CachedTokenSource for Ports {
    async fn cached_token(
        &self,
        _hashed_token: &str,
    ) -> Result<UserAPIKeyAuth, IdentityStoreError> {
        self.token.as_ref().map_or_else(
            || Err(IdentityStoreError::PrincipalMissingSourceKey),
            |token| Ok(token.clone()),
        )
    }

    async fn blob_token(
        &self,
        _presented: &SecretString,
    ) -> Result<Option<UserAPIKeyAuth>, SessionTokenError> {
        Ok(self.blob.clone())
    }

    async fn refreshed_session_token(
        &self,
        token: &UserAPIKeyAuth,
    ) -> Result<UserAPIKeyAuth, PublicDenial> {
        self.refreshed
            .as_ref()
            .map_or_else(|| Ok(token.clone()), |refreshed| Ok(refreshed.clone()))
    }

    async fn cached_team(
        &self,
        team_id: &str,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        self.team.as_ref().map_or_else(
            || {
                Err(TeamLookupError::NotInCache {
                    team_id: team_id.to_owned(),
                })
            },
            |team| Ok(team.clone()),
        )
    }

    async fn evict_key(&self, _presented: &SecretString) {}
}
