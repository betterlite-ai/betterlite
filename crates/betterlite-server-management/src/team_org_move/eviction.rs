use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use futures_util::future::join_all;

// invalidate_team_member_spend_state behind a port, so the eviction loop can be checked without a live cache
#[async_trait]
pub trait MembershipCacheEviction: Send + Sync {
    async fn evict_membership(&self, user_id: &str, team_id: &str)
    -> Result<(), InvalidationError>;
}

pub struct AuthMembershipEviction<'deps> {
    pub invalidation: &'deps AuthInvalidation,
    pub inflight: &'deps MembershipInflight<()>,
}

#[async_trait]
impl MembershipCacheEviction for AuthMembershipEviction<'_> {
    async fn evict_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), InvalidationError> {
        self.invalidation
            .invalidate_team_member_spend(self.inflight, user_id, team_id, None)
            .await
    }
}

// ast-grep-ignore: no-long-names - LiteLLM's function name, so the create path reads the same as its Python
pub async fn evict_created_membership_caches(
    user_ids: &[String],
    team_id: &str,
    eviction: &dyn MembershipCacheEviction,
) -> Result<(), InvalidationError> {
    let requests = user_ids
        .iter()
        .map(|user_id| eviction.evict_membership(user_id, team_id));
    let outcomes = join_all(requests).await;
    // every invalidation has finished before the first failure is raised
    for outcome in outcomes {
        outcome?;
    }
    Ok(())
}
