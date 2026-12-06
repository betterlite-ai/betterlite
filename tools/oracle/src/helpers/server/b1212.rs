use async_trait::async_trait;
use axum::body::to_bytes;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::organization_create::access::{
    OrgAccessError, OrgUserLookup, verify_org_access,
};
use betterlite_server::organization_create::caller::OrgCaller;
use betterlite_server_management::member_request_contracts::organization::OrganizationTableWithMembers;
use betterlite_server_management::organization_read::{
    OrgAccessCheck, OrganizationAccessFailure, OrganizationCaller, OrganizationQuery,
    OrganizationReadError, OrganizationReadStore, OrganizationScope, RawOrganization,
    info_get_response, info_post_response, list_response,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::runtime::Builder;

// one organization route call: the row seeds, the caller, and the request the route reads
#[derive(Deserialize)]
pub(crate) struct Input {
    scenarios: Vec<Scenario>,
}

#[derive(Deserialize)]
pub(crate) struct Scenario {
    route: Route,
    database: bool,
    role: String,
    user_id: Option<String>,
    query: Option<String>,
    #[serde(default)]
    body: Value,
    #[serde(default)]
    memberships: Vec<String>,
    #[serde(default)]
    organizations: Vec<Value>,
    #[serde(default)]
    organization: Option<Value>,
    #[serde(default)]
    caller_user: Option<Value>,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Route {
    List,
    InfoGet,
    InfoPost,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Input) -> HelperResult {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        runtime.block_on(async {
            let mut answers = Vec::with_capacity(input.scenarios.len());
            for scenario in &input.scenarios {
                answers.push(answer(scenario).await?);
            }
            Ok(Value::Array(answers))
        })
    }
}

async fn answer(scenario: &Scenario) -> Result<Value, Box<HelperError>> {
    let store = build_store(scenario)?;
    let read = store.as_deref();
    let caller = organization_caller(scenario);
    let access = build_access(scenario)?;
    let response = match scenario.route {
        Route::List => list_response(read, Some(&caller), scenario.query.as_deref()).await,
        Route::InfoGet => {
            info_get_response(read, &access, Some(&caller), scenario.query.as_deref()).await
        }
        Route::InfoPost => {
            let body: Json = serde_json::from_value(scenario.body.clone())?;
            info_post_response(read, &access, Some(&caller), &body).await
        }
    };
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .or_value_error()?;
    let body = serde_json::from_slice::<Value>(&bytes)?;
    Ok(serde_json::json!({ "status": status, "body": body }))
}

fn build_store(
    scenario: &Scenario,
) -> Result<Option<Box<dyn OrganizationReadStore>>, Box<HelperError>> {
    if !scenario.database {
        return Ok(None);
    }
    let mut organizations = Vec::with_capacity(scenario.organizations.len());
    let mut raw_organizations = Vec::with_capacity(scenario.organizations.len());
    for value in &scenario.organizations {
        match scenario.route {
            Route::List | Route::InfoGet => {
                let native: Json = serde_json::from_value(value.clone())?;
                organizations
                    .push(OrganizationTableWithMembers::from_value(&native).or_value_error()?);
            }
            Route::InfoPost => {
                raw_organizations.push(serde_json::from_value::<RawOrganization>(value.clone())?);
            }
        }
    }
    let organization = scenario
        .organization
        .as_ref()
        .map(|value| {
            let native: Json = serde_json::from_value(value.clone())?;
            OrganizationTableWithMembers::from_value(&native).or_value_error()
        })
        .transpose()?;
    Ok(Some(Box::new(ScenarioStore {
        memberships: scenario.memberships.clone(),
        organizations,
        organization,
        raw_organizations,
    })))
}

fn build_access(scenario: &Scenario) -> Result<ScenarioAccess, Box<HelperError>> {
    let user = scenario
        .caller_user
        .as_ref()
        .map(|value| serde_json::from_value::<LiteLLMUserTable>(value.clone()))
        .transpose()?;
    Ok(ScenarioAccess {
        caller: org_caller(scenario),
        user,
    })
}

fn organization_caller(scenario: &Scenario) -> OrganizationCaller {
    OrganizationCaller {
        user_id: scenario.user_id.clone(),
        admin_view: is_admin_view(&scenario.role),
    }
}

fn org_caller(scenario: &Scenario) -> OrgCaller {
    OrgCaller {
        user_id: scenario.user_id.clone(),
        user_role: None,
        models: Vec::new(),
        admin_view: is_admin_view(&scenario.role),
    }
}

// B2314's user_api_key_has_admin_view
fn is_admin_view(role: &str) -> bool {
    matches!(role, "proxy_admin" | "proxy_admin_viewer")
}

struct ScenarioStore {
    memberships: Vec<String>,
    organizations: Vec<OrganizationTableWithMembers>,
    organization: Option<OrganizationTableWithMembers>,
    raw_organizations: Vec<RawOrganization>,
}

#[async_trait]
impl OrganizationReadStore for ScenarioStore {
    async fn membership_organization_ids(
        &self,
        _user_id: Option<&str>,
    ) -> Result<Vec<String>, OrganizationReadError> {
        Ok(self.memberships.clone())
    }

    async fn find_organizations(
        &self,
        query: &OrganizationQuery,
    ) -> Result<Vec<OrganizationTableWithMembers>, OrganizationReadError> {
        Ok(self
            .organizations
            .iter()
            .filter(|row| matches_query(query, row))
            .cloned()
            .collect())
    }

    async fn find_organization(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTableWithMembers>, OrganizationReadError> {
        Ok(self
            .organization
            .as_ref()
            .filter(|row| row.table.organization_id.as_deref() == Some(organization_id))
            .cloned())
    }

    async fn find_organizations_by_ids(
        &self,
        organization_ids: &[String],
    ) -> Result<Vec<RawOrganization>, OrganizationReadError> {
        Ok(self
            .raw_organizations
            .iter()
            .filter(|row| {
                organization_ids
                    .iter()
                    .any(|requested| requested == &row.organization_id)
            })
            .cloned()
            .collect())
    }
}

// the where clause the fake table applies: the id scope and the insensitive alias contains
fn matches_query(query: &OrganizationQuery, row: &OrganizationTableWithMembers) -> bool {
    let organization_id = row.table.organization_id.as_deref().unwrap_or_default();
    let scope = match &query.scope {
        OrganizationScope::All => true,
        OrganizationScope::Exact(expected) => expected == organization_id,
        OrganizationScope::In(ids) => ids.iter().any(|id| id == organization_id),
    };
    let alias = query.alias.as_ref().is_none_or(|expected| {
        row.table
            .organization_alias
            .as_deref()
            .is_some_and(|actual| actual.to_lowercase().contains(&expected.to_lowercase()))
    });
    scope && alias
}

struct ScenarioAccess {
    caller: OrgCaller,
    user: Option<LiteLLMUserTable>,
}

#[async_trait]
impl OrgUserLookup for ScenarioAccess {
    async fn find_user(&self, _user_id: &str) -> Result<Option<LiteLLMUserTable>, OrgAccessError> {
        Ok(self.user.clone())
    }
}

#[async_trait]
impl OrgAccessCheck for ScenarioAccess {
    async fn verify(&self, organization_id: &str) -> Result<(), OrganizationAccessFailure> {
        match verify_org_access(organization_id, &self.caller, self).await {
            Ok(()) => Ok(()),
            Err(OrgAccessError::Denied) => Err(OrganizationAccessFailure::Denied),
            Err(
                OrgAccessError::DatabaseNotConnected
                | OrgAccessError::Session(_)
                | OrgAccessError::MembershipRead(_)
                | OrgAccessError::Record(_),
            ) => Err(OrganizationAccessFailure::Unavailable),
        }
    }
}
