use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::{Mutex, PoisonError};

use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::organization_activity::error::OrganizationActivityError;
use betterlite_server_management::organization_activity::error::forbidden_detail;
use betterlite_server_management::organization_activity::scope::{
    OrganizationActivityCaller, OrganizationActivityStore, OrganizationDailyActivityScope,
    OrganizationMembershipRow, OrganizationMetadataRow, resolve_organization_daily_activity_scope,
};
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use tokio::runtime::Builder;

// the membership rows and organization rows the fake Prisma client is seeded with
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MembershipInput {
    organization_id: String,
    user_role: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OrganizationInput {
    organization_id: String,
    organization_alias: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Step {
    organization_ids: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    admin_view: bool,
    user_id: Option<String>,
    memberships: Vec<MembershipInput>,
    organizations: Vec<OrganizationInput>,
    steps: Vec<Step>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let store = Script::new(input);
        let caller = OrganizationActivityCaller {
            user_id: input.user_id.as_deref(),
            admin_view: input.admin_view,
        };
        let mut steps = Vec::with_capacity(input.steps.len());
        for step in &input.steps {
            store
                .events
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            let answer = runtime.block_on(resolve_organization_daily_activity_scope(
                &store,
                caller,
                step.organization_ids.as_deref(),
            ));
            let events = store
                .events
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            steps.push(step_answer(answer, events)?);
        }
        Ok(json!({"steps": steps}))
    }
}

// the two reads the resolver performs, recording each one in LiteLLM's Prisma order
struct Script {
    memberships: Vec<OrganizationMembershipRow>,
    organizations: Vec<OrganizationMetadataRow>,
    events: Mutex<Vec<String>>,
}

impl Script {
    fn new(input: &Input) -> Self {
        Self {
            memberships: input
                .memberships
                .iter()
                .map(|row| OrganizationMembershipRow {
                    organization_id: row.organization_id.clone(),
                    user_role: row.user_role.clone(),
                })
                .collect(),
            organizations: input
                .organizations
                .iter()
                .map(|row| OrganizationMetadataRow {
                    organization_id: Some(row.organization_id.clone()),
                    organization_alias: row.organization_alias.clone(),
                })
                .collect(),
            events: Mutex::new(Vec::new()),
        }
    }
}

impl OrganizationActivityStore for Script {
    fn memberships(
        &self,
        user_id: &str,
    ) -> impl Future<Output = Result<Vec<OrganizationMembershipRow>, OrganizationActivityError>> + Send
    {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("memberships {user_id}"));
        ready(Ok(self.memberships.clone()))
    }

    fn organizations(
        &self,
        organization_ids: Option<&[String]>,
    ) -> impl Future<Output = Result<Vec<OrganizationMetadataRow>, OrganizationActivityError>> + Send
    {
        let Some(organization_ids) = organization_ids else {
            self.events
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push("organizations all".to_owned());
            return ready(Ok(self.organizations.clone()));
        };
        let mut unique: Vec<&str> = Vec::new();
        for organization_id in organization_ids {
            if !unique.iter().any(|seen| *seen == organization_id.as_str()) {
                unique.push(organization_id);
            }
        }
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("organizations in {}", unique.join(",")));
        ready(Ok(self
            .organizations
            .iter()
            .filter(|row| {
                row.organization_id
                    .as_deref()
                    .is_some_and(|id| unique.iter().any(|wanted| *wanted == id))
            })
            .cloned()
            .collect()))
    }
}

fn step_answer(
    answer: Result<OrganizationDailyActivityScope, OrganizationActivityError>,
    events: Vec<String>,
) -> Result<Value, Box<HelperError>> {
    match answer {
        Ok(scope) => Ok(json!({
            "organization_ids": scope.organization_ids,
            "metadata": metadata_view(&scope.organization_metadata),
            "error": Value::Null,
            "events": events,
        })),
        Err(OrganizationActivityError::Forbidden { organization_id }) => Ok(json!({
            "organization_ids": Value::Null,
            "metadata": {},
            "error": {"status": 403, "detail": forbidden_detail(&organization_id)},
            "events": events,
        })),
        Err(
            other @ (OrganizationActivityError::DatabaseNotConnected
            | OrganizationActivityError::Database(_)
            | OrganizationActivityError::Organizations(_)
            | OrganizationActivityError::Activity(_)),
        ) => {
            let failure: Result<Value, _> = Err(other);
            failure.or_value_error()
        }
    }
}

// organization_id -> {organization_alias: text or null}, the map LiteLLM passes as entity_metadata_field
fn metadata_view(metadata: &BTreeMap<String, Option<String>>) -> Value {
    metadata
        .iter()
        .map(|(organization_id, alias)| {
            let alias = alias
                .as_ref()
                .map_or(Value::Null, |text| Value::String(text.clone()));
            (
                organization_id.clone(),
                json!({"organization_alias": alias}),
            )
        })
        .collect()
}
