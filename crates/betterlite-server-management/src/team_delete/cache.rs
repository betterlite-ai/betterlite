use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_key_lookup::jwt::JwtMappingSource;
// ast-grep-ignore: no-long-names
use betterlite_auth::auth_key_lookup::jwt::get_jwt_key_mapping_cache_keys_for_tokens;

use super::error::TeamDeleteError;

// the post-commit evictions delete_team orders, behind a port so the endpoint owns their sequence
#[async_trait]
pub trait TeamDeleteCache: Send + Sync {
    async fn delete_key_objects(&self, hashed_tokens: &[String]);

    async fn evict_jwt_keys(&self, cache_keys: &[String]);

    async fn delete_team_object(&self, team_id: &str, team_alias: Option<&str>);

    async fn evict_member_objects(&self, user_ids: &[String]);

    async fn invalidate_member_spend(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), InvalidationError>;
}

// B738's JWT mapping cache keys for the deleted tokens, behind a port so a scenario can hand them over
#[async_trait]
pub trait JwtCacheKeys: Send + Sync {
    async fn cache_keys(&self, hashed_tokens: &[String]) -> Result<Vec<String>, TeamDeleteError>;
}

pub struct MappedJwtCacheKeys<'deps> {
    pub source: &'deps dyn JwtMappingSource,
}

#[async_trait]
impl JwtCacheKeys for MappedJwtCacheKeys<'_> {
    async fn cache_keys(&self, hashed_tokens: &[String]) -> Result<Vec<String>, TeamDeleteError> {
        // ast-grep-ignore: no-long-names
        get_jwt_key_mapping_cache_keys_for_tokens(hashed_tokens, self.source)
            .await
            .map_err(TeamDeleteError::from)
    }
}

pub struct AuthTeamDeleteCache<'deps> {
    pub invalidation: &'deps AuthInvalidation,
    pub inflight: &'deps MembershipInflight<()>,
}

#[async_trait]
impl TeamDeleteCache for AuthTeamDeleteCache<'_> {
    async fn delete_key_objects(&self, hashed_tokens: &[String]) {
        self.invalidation
            .delete_cache_key_objects(hashed_tokens)
            .await;
    }

    async fn evict_jwt_keys(&self, cache_keys: &[String]) {
        self.invalidation
            .transport
            .evict_and_broadcast(cache_keys, self.invalidation)
            .await;
    }

    async fn delete_team_object(&self, team_id: &str, team_alias: Option<&str>) {
        self.invalidation
            .delete_cache_team_object(team_id, team_alias)
            .await;
    }

    async fn evict_member_objects(&self, user_ids: &[String]) {
        self.invalidation
            .transport
            .evict_and_broadcast(user_ids, self.invalidation)
            .await;
    }

    async fn invalidate_member_spend(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), InvalidationError> {
        self.invalidation
            .invalidate_team_member_spend(self.inflight, user_id, team_id, None)
            .await
    }
}
