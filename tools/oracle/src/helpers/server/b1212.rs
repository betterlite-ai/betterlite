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
use betterlite_server_management::organization_read::access::{
    OrgAccessCheck, OrganizationAccessFailure,
};
use betterlite_server_management::organization_read::caller::OrganizationCaller;
use betterlite_server_management::organization_read::error::OrganizationReadError;
use betterlite_server_management::organization_read::projection::RawOrganization;
use betterlite_server_management::organization_read::query::{
    OrganizationQuery, OrganizationScope,
};
use betterlite_server_management::organization_read::read::{
    OrganizationReadStore, info_get_response, info_post_response, list_response,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::runtime::Builder;
#[derive(Deserialize)]
pub(crate) struct Input {
    scenarios: Vec<Scenario>,
}
#[derive(Deserialize, Clone)]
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
    let store = build_store(scenario);
    let read = store.as_deref();
    let admin_view = matches!(scenario.role.as_str(), "proxy_admin" | "proxy_admin_viewer");
    let user = scenario
        .caller_user
        .as_ref()
        .map(|value| serde_json::from_value::<LiteLLMUserTable>(value.clone()))
        .transpose()?;
    let access = ScenarioAccess {
        caller: OrgCaller {
            user_id: scenario.user_id.clone(),
            user_role: None,
            models: Vec::new(),
            admin_view,
        },
        user,
    };
    let caller = OrganizationCaller {
        user_id: scenario.user_id.clone(),
        admin_view,
    };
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
fn build_store(scenario: &Scenario) -> Option<Box<dyn OrganizationReadStore>> {
    if !scenario.database {
        return None;
    }
    Some(Box::new(ScenarioStore {
        scenario: scenario.clone(),
    }))
}
struct ScenarioStore {
    scenario: Scenario,
}
#[async_trait]
impl OrganizationReadStore for ScenarioStore {
    async fn membership_organization_ids(
        &self,
        _user_id: Option<&str>,
    ) -> Result<Vec<String>, OrganizationReadError> {
        Ok(self.scenario.memberships.clone())
    }
    async fn find_organizations(
        &self,
        query: &OrganizationQuery,
    ) -> Result<Vec<OrganizationTableWithMembers>, OrganizationReadError> {
        let mut found = Vec::new();
        for value in &self.scenario.organizations {
            let native: Json =
                serde_json::from_value(value.clone()).map_err(OrganizationReadError::Row)?;
            let row = OrganizationTableWithMembers::from_value(&native)
                .map_err(OrganizationReadError::Contract)?;
            if matches_query(query, &row) {
                found.push(row);
            }
        }
        Ok(found)
    }
    async fn find_organization(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTableWithMembers>, OrganizationReadError> {
        let Some(value) = self.scenario.organization.as_ref() else {
            return Ok(None);
        };
        let native: Json =
            serde_json::from_value(value.clone()).map_err(OrganizationReadError::Row)?;
        let row = OrganizationTableWithMembers::from_value(&native)
            .map_err(OrganizationReadError::Contract)?;
        Ok((row.table.organization_id.as_deref() == Some(organization_id)).then_some(row))
    }
    async fn find_organizations_by_ids(
        &self,
        organization_ids: &[String],
    ) -> Result<Vec<RawOrganization>, OrganizationReadError> {
        let mut found = Vec::new();
        for value in &self.scenario.organizations {
            let raw: RawOrganization =
                serde_json::from_value(value.clone()).map_err(OrganizationReadError::Row)?;
            if organization_ids.contains(&raw.organization_id) {
                found.push(raw);
            }
        }
        Ok(found)
    }
}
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
const fn access_failure(error: &OrgAccessError) -> OrganizationAccessFailure {
    match error {
        OrgAccessError::Denied => OrganizationAccessFailure::Denied,
        OrgAccessError::DatabaseNotConnected
        | OrgAccessError::Session(_)
        | OrgAccessError::MembershipRead(_)
        | OrgAccessError::Record(_) => OrganizationAccessFailure::Unavailable,
    }
}

#[async_trait]
impl OrgAccessCheck for ScenarioAccess {
    async fn verify(&self, organization_id: &str) -> Result<(), OrganizationAccessFailure> {
        verify_org_access(organization_id, &self.caller, self)
            .await
            .map_err(|error| access_failure(&error))
    }
}
