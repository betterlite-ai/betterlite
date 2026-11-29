use std::convert::Infallible;
use std::fmt::Display;
use std::future::Future;

use betterlite_auth::auth_identity::records::CredentialRef;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::managed_resource_rows::skills::SkillTable;
use serde::Deserialize;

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
        let projected = principal_from_key(principal, skill_projection(principal));
        Ok(self.fetch_skill_from_db(skill_id, Some(&projected)).await)
    }
}

// only the fields the projection needs, read from the credential's own serialization as the other auth projections do
#[derive(Default, Deserialize)]
struct SkillIdentityFields {
    #[serde(default)]
    token: Option<String>,
}

// The projection B1502 takes: an API-key read carrying the key's stored token, so a skill stamped key:<token> reaches its key
#[must_use]
pub(crate) fn skill_projection(principal: &UserAPIKeyAuth) -> Projection<'static> {
    let fields: SkillIdentityFields = serde_json::to_value(principal)
        .and_then(serde_json::from_value)
        .unwrap_or_default();
    Projection {
        auth_method: AuthMethod::ApiKey,
        issuer: None,
        subject_fallback: None,
        scopes: &[],
        credential_ref: Some(CredentialRef {
            key_id: None,
            token_id: fields.token,
        }),
        network: None,
    }
}
