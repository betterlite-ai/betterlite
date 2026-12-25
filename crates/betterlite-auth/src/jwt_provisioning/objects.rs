use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use crate::auth_end_users::object::EndUserRequest;
use crate::auth_org_lookup::alias::get_org_object_by_alias;
use crate::auth_org_lookup::organization::{OrgId, OrgLookup, get_org_object};
use crate::identity_grants::loaders::{MembershipLoader, TeamLoader, UserLoader};
use crate::identity_grants::records::{IdentityLoadError, ResolvedIdentity, UserQuery};
use crate::identity_grants::resolver::GrantResolver;
use crate::jwt_claims::settings::JwtAuthSettings;

use super::error::ProvisioningError;
use super::ports::EndUserRead;

// get_objects' arguments once the JWT readers have run.
#[derive(Clone, Debug, Default)]
pub struct ObjectRequest {
    pub user_id: Option<String>,
    pub user_email: Option<String>,
    pub org_id: Option<String>,
    pub org_alias: Option<String>,
    pub end_user_id: Option<String>,
    pub team_id: Option<String>,
    pub valid_user_email: Option<bool>,
    pub user_id_upsert: Option<bool>,
}

// B879's two organization reads behind a trait object: the server builds the lookup over its database and cache.
#[async_trait]
pub trait OrgReader: Send + Sync {
    async fn by_id(&self, org_id: &str) -> Result<Option<OrganizationTable>, ProvisioningError>;

    async fn by_alias(
        &self,
        org_alias: &str,
    ) -> Result<Option<OrganizationTable>, ProvisioningError>;
}

#[async_trait]
impl OrgReader for OrgLookup {
    async fn by_id(&self, org_id: &str) -> Result<Option<OrganizationTable>, ProvisioningError> {
        get_org_object(self, OrgId::Text(org_id.to_owned()), false)
            .await
            .map_err(ProvisioningError::from)
    }

    async fn by_alias(
        &self,
        org_alias: &str,
    ) -> Result<Option<OrganizationTable>, ProvisioningError> {
        get_org_object_by_alias(self, org_alias)
            .await
            .map(Some)
            .map_err(ProvisioningError::from)
    }
}

// B2318's identity read behind a trait object, so the server installs the resolver it built over its loaders.
#[async_trait]
pub trait IdentityReader: Send + Sync {
    async fn read_identity(
        &self,
        query: &UserQuery,
        team_id: Option<&str>,
    ) -> Result<ResolvedIdentity, IdentityLoadError>;
}

#[async_trait]
impl<Users, Teams, Members> IdentityReader for GrantResolver<'_, Users, Teams, Members>
where
    Users: UserLoader,
    Teams: TeamLoader,
    Members: MembershipLoader,
{
    async fn read_identity(
        &self,
        query: &UserQuery,
        team_id: Option<&str>,
    ) -> Result<ResolvedIdentity, IdentityLoadError> {
        GrantResolver::resolve_identity(self, query, team_id).await
    }
}

// The reads get_objects performs: B879's organization rows, B2318's identity resolver and B739's end user.
pub struct ObjectReads<'readers> {
    pub orgs: &'readers dyn OrgReader,
    pub identity: &'readers dyn IdentityReader,
    pub end_users: &'readers dyn EndUserRead,
}

// get_objects' tuple in LiteLLM's order: user, organization, end user, membership and the effective user id.
#[derive(Clone, Debug, Default)]
pub struct Objects {
    pub user: Option<LiteLLMUserTable>,
    pub organization: Option<OrganizationTable>,
    pub end_user: Option<LiteLLMEndUserTable>,
    pub membership: Option<LiteLLMTeamMembership>,
    pub effective_user_id: Option<String>,
}

// get_objects: the organization first, the domain denial before any user is created, then identity and the end user.
pub async fn get_objects(
    request: &ObjectRequest,
    reads: &ObjectReads<'_>,
    settings: &JwtAuthSettings,
) -> Result<Objects, ProvisioningError> {
    let organization = read_organization(request, reads.orgs).await?;
    if request.valid_user_email == Some(false) {
        return Err(ProvisioningError::Proxy(Box::new(domain_denial(
            request.user_email.as_deref(),
            settings.user_allowed_email_domain.as_deref(),
        ))));
    }
    let identity = read_identity(request, reads, settings).await?;
    let end_user = read_end_user(request, reads.end_users).await?;
    Ok(Objects {
        user: identity.user,
        organization,
        end_user,
        membership: identity.membership,
        effective_user_id: identity.effective_user_id,
    })
}

// The identity read with the upsert decision an explicit argument or the setting decides.
async fn read_identity(
    request: &ObjectRequest,
    reads: &ObjectReads<'_>,
    settings: &JwtAuthSettings,
) -> Result<ResolvedIdentity, ProvisioningError> {
    let upsert = request
        .user_id_upsert
        .unwrap_or_else(|| is_upsert_user_id(settings, request.valid_user_email));
    reads
        .identity
        .read_identity(
            &UserQuery {
                user_id: request.user_id.clone(),
                user_email: request.user_email.clone(),
                sso_user_id: request.user_id.clone(),
                upsert,
            },
            request.team_id.as_deref(),
        )
        .await
        .map_err(ProvisioningError::from)
}

// B739's end-user read, which a truthy id alone reaches.
async fn read_end_user(
    request: &ObjectRequest,
    end_users: &dyn EndUserRead,
) -> Result<Option<LiteLLMEndUserTable>, ProvisioningError> {
    let Some(end_user_id) = request
        .end_user_id
        .as_deref()
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    end_users
        .get_end_user_object(&EndUserRequest {
            end_user_id: Some(end_user_id),
            key_end_user_budget_id: None,
            token_end_user_max_budget: None,
        })
        .await
        .map_err(ProvisioningError::from)
}

// org_id before org_alias, and a falsey value of either falls through to the next branch.
async fn read_organization(
    request: &ObjectRequest,
    lookup: &dyn OrgReader,
) -> Result<Option<OrganizationTable>, ProvisioningError> {
    let requested_id = request.org_id.as_deref().filter(|value| !value.is_empty());
    if let Some(org_id) = requested_id {
        return lookup.by_id(org_id).await;
    }
    let Some(org_alias) = request
        .org_alias
        .as_deref()
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    lookup.by_alias(org_alias).await
}

// is_upsert_user_id: an explicit argument wins, and a rejected email never upserts.
const fn is_upsert_user_id(settings: &JwtAuthSettings, valid_user_email: Option<bool>) -> bool {
    match valid_user_email {
        Some(false) => false,
        Some(true) | None => settings.user_id_upsert,
    }
}

// The 403 ProxyException get_objects raises before any user read.
fn domain_denial(user_email: Option<&str>, allowed: Option<&str>) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: format!(
            "Email domain not allowed. User email: {}. Allowed domain: {}",
            user_email.unwrap_or("None"),
            allowed.unwrap_or("None"),
        ),
        error_type: ProxyErrorTypes::AuthError.to_string(),
        param: Some(String::from("user_email")),
        code: ExceptionCode::Status(403_i64),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}
