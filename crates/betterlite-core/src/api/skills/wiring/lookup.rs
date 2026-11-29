use std::convert::Infallible;
use std::fmt::Display;
use std::future::Future;

use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::managed_resource_rows::skills::SkillTable;

use crate::skills::store::HostedSkillStore;
use crate::skills::store::repository::SkillRepository;

pub type SkillRow = SkillTable;

pub trait SkillLookup {
    type Error: Display;

    fn fetch_skill(
        &self,
        skill_id: &str,
        principal: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Option<SkillRow>, Self::Error>> + Send;
}

// The store already answers not-found, not-authorized and failed reads with None, so the hook sees only Ok
impl<R: SkillRepository> SkillLookup for HostedSkillStore<R> {
    type Error = Infallible;

    async fn fetch_skill(
        &self,
        skill_id: &str,
        principal: &UserAPIKeyAuth,
    ) -> Result<Option<SkillRow>, Infallible> {
        let projected = principal_from_key(principal, skill_projection());
        Ok(self.fetch_skill_from_db(skill_id, Some(&projected)).await)
    }
}

// The projection B1502 takes: a key read with the identity scopes the resolved key carries
#[must_use]
pub(crate) const fn skill_projection() -> Projection<'static> {
    Projection {
        auth_method: AuthMethod::ApiKey,
        issuer: None,
        subject_fallback: None,
        scopes: &[],
        credential_ref: None,
        network: None,
    }
}
