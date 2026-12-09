use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_end_users::object::{EndUserObjectError, EndUserRequest};
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::identity_grants::records::{IdentityLoadError, ResolvedIdentity, UserQuery};
use betterlite_auth::jwt_provisioning::error::ProvisioningError;
use betterlite_auth::jwt_provisioning::objects::{IdentityReader, OrgReader};
use betterlite_auth::jwt_provisioning::ports::{EndUserRead, ProvisioningWrites};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_oracle_helper_api::error::HelperError;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::case::{MemberAdd, Scenario};

// The rows and effects a case scripts, read in LiteLLM's order and recorded as one event each, on both sides.
pub(crate) struct Script {
    events: Mutex<Vec<String>>,
    user: Option<LiteLLMUserTable>,
    organization: Option<OrganizationTable>,
    membership: Option<LiteLLMTeamMembership>,
    end_user: Option<LiteLLMEndUserTable>,
    team: Option<LiteLLMTeamTable>,
    member_add: MemberAdd,
    cache_ttl: f64,
}

impl Script {
    pub(crate) fn new(scenario: &Scenario) -> Result<Self, Box<HelperError>> {
        Ok(Self {
            events: Mutex::new(Vec::new()),
            user: decode(scenario.user.as_ref())?,
            organization: decode(scenario.org.as_ref())?,
            membership: decode(scenario.membership.as_ref())?,
            end_user: decode(scenario.end_user.as_ref())?,
            team: decode(scenario.team.as_ref())?,
            member_add: scenario.member_add,
            cache_ttl: scenario.cache_ttl,
        })
    }

    pub(crate) fn team(&self) -> Option<&LiteLLMTeamTable> {
        self.team.as_ref()
    }

    pub(crate) fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, event: String) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }
}

// A scripted row decodes once, before the run, so a malformed row fails the case rather than the seam.
fn decode<Row>(row: Option<&Value>) -> Result<Option<Row>, Box<HelperError>>
where
    Row: DeserializeOwned,
{
    match row {
        Some(value) => Ok(Some(serde_json::from_value(value.clone())?)),
        None => Ok(None),
    }
}

#[async_trait]
impl OrgReader for Script {
    async fn by_id(&self, org_id: &str) -> Result<Option<OrganizationTable>, ProvisioningError> {
        self.record(format!("org:{org_id}"));
        Ok(self.organization.clone())
    }

    async fn by_alias(
        &self,
        org_alias: &str,
    ) -> Result<Option<OrganizationTable>, ProvisioningError> {
        self.record(format!("org_alias:{org_alias}"));
        Ok(self.organization.clone())
    }
}

// B2318's resolve_identity over scripted rows: the loader call, the canonical id, then the membership call.
#[async_trait]
impl IdentityReader for Script {
    async fn resolve_identity(
        &self,
        query: &UserQuery,
        team_id: Option<&str>,
    ) -> Result<ResolvedIdentity, IdentityLoadError> {
        let lookup_user = query
            .user_id
            .as_deref()
            .filter(|user_id| !user_id.is_empty());
        let user = match lookup_user {
            Some(_) => {
                self.record(format!(
                    "user:{}:{}:{}:{}",
                    text(query.user_id.as_deref()),
                    text(query.user_email.as_deref()),
                    text(query.sso_user_id.as_deref()),
                    query.upsert,
                ));
                self.user.clone()
            }
            None => None,
        };
        let effective_user_id = canonical(user.as_ref(), query.user_id.as_deref());
        let membership = match effective_user_id
            .as_deref()
            .filter(|user_id| !user_id.is_empty())
            .zip(team_id.filter(|team_id| !team_id.is_empty()))
        {
            Some((user_id, team_id)) => {
                self.record(format!("membership:{user_id}:{team_id}"));
                self.membership.clone()
            }
            None => None,
        };
        Ok(ResolvedIdentity {
            user,
            membership,
            effective_user_id,
        })
    }
}

#[async_trait]
impl EndUserRead for Script {
    async fn get_end_user_object(
        &self,
        request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserObjectError> {
        self.record(format!("end_user:{}", text(request.end_user_id)));
        Ok(self.end_user.clone())
    }
}

#[async_trait]
impl ProvisioningWrites for Script {
    async fn update_user_role(&self, user_id: &str, role: &str) -> Result<(), ProvisioningError> {
        self.record(format!("role:{user_id}:{role}"));
        Ok(())
    }

    async fn add_team_member(
        &self,
        user_id: &str,
        team: &LiteLLMTeamTable,
        principal: &UserAPIKeyAuth,
    ) -> Result<(), ProvisioningError> {
        self.record(format!(
            "add:{user_id}:{}:{}",
            team.fields.base.team_id,
            principal_role(principal),
        ));
        match self.member_add {
            MemberAdd::Ok => Ok(()),
            MemberAdd::Duplicate => Err(write_error("team_member_already_in_team", 400_i64)),
            MemberAdd::Fail => Err(write_error("internal_server_error", 500_i64)),
        }
    }

    async fn patch_team_membership(
        &self,
        user_id: &str,
        teams_to_add: &[String],
        teams_to_remove: &[String],
    ) {
        self.record(format!(
            "patch:{user_id}:add=[{}]:remove=[{}]",
            joined(teams_to_add),
            joined(teams_to_remove),
        ));
    }
}

#[async_trait]
impl UserCache for Script {
    async fn read(&self, _key: &str) -> Result<Option<LiteLLMUserTable>, UserCacheError> {
        Ok(None)
    }

    async fn write(
        &self,
        key: &str,
        user: &LiteLLMUserTable,
        ttl: f64,
    ) -> Result<(), UserCacheError> {
        self.record(format!(
            "cache:{key}:{ttl}:{}:{}",
            joined(&user.teams),
            user.user_role.clone().unwrap_or_default(),
        ));
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        self.cache_ttl
    }
}

// canonical_user_id: the matched row's id when it is truthy, and the credential's own id otherwise.
fn canonical(user: Option<&LiteLLMUserTable>, fallback: Option<&str>) -> Option<String> {
    match user
        .map(|row| row.user_id.as_str())
        .filter(|user_id| !user_id.is_empty())
    {
        Some(user_id) => Some(user_id.to_owned()),
        None => fallback.map(str::to_owned),
    }
}

// A missing value renders as LiteLLM's own "None" in the event it is recorded in.
fn text(value: Option<&str>) -> &str {
    value.unwrap_or("None")
}

// Set-derived team lists are recorded in sorted order: CPython's set iteration order is arbitrary.
pub(crate) fn sorted(teams: &[String]) -> Vec<String> {
    let mut ordered = teams.to_vec();
    ordered.sort_unstable();
    ordered
}

fn joined(teams: &[String]) -> String {
    sorted(teams).join("|")
}

// UserAPIKeyAuth's own serialized user_role, the way the service principal reaches the add.
fn principal_role(principal: &UserAPIKeyAuth) -> String {
    let value = serde_json::to_value(principal).unwrap_or(Value::Null);
    let role = value.get("user_role").and_then(Value::as_str);
    role.unwrap_or_default().to_owned()
}

// The exception a scripted add raises, shaped as the service raises it.
fn write_error(error_type: &str, status: i64) -> ProvisioningError {
    ProvisioningError::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
        message: String::from("the scripted team_member_add failed"),
        error_type: error_type.to_owned(),
        param: None,
        code: ExceptionCode::Status(status),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })))
}
