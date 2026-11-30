use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::auth_common_checks::error::CommonChecksError;
use betterlite_auth::auth_end_users::defaults::MemberBudgetError;
use betterlite_auth::auth_key_budgets::spend::{SpendReadError, SpendReader};
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::current_spend::SpendQuery;
use betterlite_auth::membership_load::error::MembershipLoadError;
use betterlite_auth::pass_through_registry::PassThroughRegistry;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::team_budget_admission::TeamAdmission;
use betterlite_auth::team_budget_admission::sources::{DefaultBudgetSource, MembershipSource};
use betterlite_core::api::request_destination::RequestData;
use betterlite_db::budget_permission_rows::LiteLLMBudgetTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::project::ProjectTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_mcp::sampling_convert::model_preferences::ModelInfo;
use betterlite_mcp::server_utils::synthetic::SyntheticMcpRequest;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server::mcp::sampling_handler::entry::handle_create_message;
use betterlite_server::mcp::sampling_handler::params::CreateMessageRequestParams;
use betterlite_server::mcp::sampling_handler::ports::{
    SamplingBudgetCheck, SamplingBudgetRequest, SamplingCallError, SamplingEntities,
    SamplingEntityError, SamplingPipeline,
};
use betterlite_server::mcp::sampling_handler::wiring::{
    SamplingAccess, SamplingCatalog, SamplingContext, SamplingWiring,
};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::runtime::Builder;

use super::input::Input;

static UNRESOLVED: UnresolvedProviderInference = UnresolvedProviderInference;

pub(crate) fn run(input: &Input) -> HelperResult {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| failure(error.to_string()))?;
    runtime.block_on(answer(input))
}

// one createMessage call through the real handler with the case's rows, budget denial and headers
async fn answer(input: &Input) -> Result<Value, Box<HelperError>> {
    let caller = caller_of(input)?;
    let params = params_of(input)?;
    let entities = entities_of(input)?;
    let admission = Admission {
        memberships: MembershipRows {
            row: row_of(input.membership.as_ref())?,
        },
    };
    let budget = ScriptedBudget {
        denial: input.budget_denial.clone(),
    };
    let pipeline = Unscripted;
    let registry = PassThroughRegistry {
        root_path: String::new(),
        registrations: Vec::new(),
    };
    let raw_headers = header_lines(input);
    let headers = if raw_headers.is_empty() {
        None
    } else {
        Some(raw_headers.as_slice())
    };
    let context = SamplingContext {
        raw_headers: headers,
        client_ip: input.client_ip.as_deref(),
    };
    let aliases = BTreeMap::new();
    let models = ModelAccessContext {
        view: None,
        global_model_aliases: &aliases,
        compaction: None,
        provider: &UNRESOLVED,
        max_recurse_depth: 5,
    };
    let team_admission = admission.team_admission(&models);
    let router_names: Vec<String> = Vec::new();
    let model_list: Vec<String> = Vec::new();
    let model_info: BTreeMap<String, ModelInfo> = BTreeMap::new();
    let wiring = SamplingWiring {
        catalog: SamplingCatalog {
            router_model_names: &router_names,
            model_list_names: &model_list,
            model_info: &model_info,
            default_model: input.default_model.as_deref(),
            fallback_sampling_model: None,
        },
        access: SamplingAccess {
            context: &models,
            teams: None,
            entities: Some(&entities as &dyn SamplingEntities),
            admission: Some(&team_admission),
        },
        budget: &budget,
        pipeline: &pipeline,
        route_registry: &registry,
        route_exclusions: &[],
    };
    match handle_create_message(&wiring, &context, &params, caller.as_ref()).await {
        Ok(response) => value_of(&response),
        Err(exception) => Err(failure(exception.message.clone())),
    }
}

fn params_of(input: &Input) -> Result<CreateMessageRequestParams, Box<HelperError>> {
    let params =
        serde_json::from_value(input.params.clone()).map_err(|error| failure(error.to_string()))?;
    Ok(params)
}

fn caller_of(input: &Input) -> Result<Option<UserAPIKeyAuth>, Box<HelperError>> {
    let Some(fields) = input.token.as_ref() else {
        return Ok(None);
    };
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(fields.clone()))
        .map_err(|error| failure(error.to_string()))?;
    Ok(Some(caller))
}

fn entities_of(input: &Input) -> Result<Entities, Box<HelperError>> {
    let team = row_of(input.team.as_ref())?;
    let user = row_of(input.user.as_ref())?;
    let project = row_of(input.project.as_ref())?;
    Ok(Entities {
        team,
        user,
        project,
    })
}

fn row_of<T>(value: Option<&Value>) -> Result<Option<T>, Box<HelperError>>
where
    T: DeserializeOwned,
{
    let Some(value) = value else {
        return Ok(None);
    };
    let row = serde_json::from_value(value.clone()).map_err(|error| failure(error.to_string()))?;
    Ok(Some(row))
}

fn header_lines(input: &Input) -> Vec<(String, String)> {
    input
        .headers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

fn value_of<T>(value: &T) -> Result<Value, Box<HelperError>>
where
    T: Serialize,
{
    let encoded = serde_json::to_value(value).map_err(|error| failure(error.to_string()))?;
    Ok(encoded)
}

fn failure(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: String::from("HelperFailure"),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}

// the get_team_object, get_user_object and get_project_object rows the case seeds
#[derive(Default)]
struct Entities {
    team: Option<LiteLLMTeamTable>,
    user: Option<LiteLLMUserTable>,
    project: Option<ProjectTable>,
}

#[async_trait]
impl SamplingEntities for Entities {
    async fn team(&self, _team_id: &str) -> Result<Option<LiteLLMTeamTable>, SamplingEntityError> {
        Ok(self.team.clone())
    }

    async fn user(&self, _user_id: &str) -> Result<Option<LiteLLMUserTable>, SamplingEntityError> {
        Ok(self.user.clone())
    }

    async fn project(
        &self,
        _project_id: &str,
    ) -> Result<Option<ProjectTable>, SamplingEntityError> {
        Ok(self.project.clone())
    }
}

struct MembershipRows {
    row: Option<LiteLLMTeamMembership>,
}

#[async_trait]
impl MembershipSource for MembershipRows {
    async fn team_membership(
        &self,
        _user_id: &str,
        _team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipLoadError> {
        Ok(self.row.clone())
    }
}

// the member model check never reads spend, so the reader only has to exist
struct NoSpend;

#[async_trait]
impl SpendReader for NoSpend {
    async fn read_spend(
        &self,
        query: &SpendQuery<'_>,
    ) -> Result<rust_decimal::Decimal, SpendReadError> {
        Err(SpendReadError::Unverifiable {
            counter_key: query.counter_key.to_owned(),
        })
    }
}

struct NoDefaults;

#[async_trait]
impl DefaultBudgetSource for NoDefaults {
    async fn team_member_default(
        &self,
        _budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTable>, MemberBudgetError> {
        Ok(None)
    }
}

struct NoDurations;

impl DurationParser for NoDurations {
    fn seconds(&self, _spec: &str, _now: DateTime<Utc>) -> Option<i64> {
        None
    }
}

static NO_SPEND: NoSpend = NoSpend;
static NO_DEFAULTS: NoDefaults = NoDefaults;
static NO_DURATIONS: NoDurations = NoDurations;

struct Admission {
    memberships: MembershipRows,
}

impl Admission {
    fn team_admission<'deps>(
        &'deps self,
        models: &'deps ModelAccessContext<'deps>,
    ) -> TeamAdmission<'deps> {
        TeamAdmission {
            reader: &NO_SPEND,
            memberships: &self.memberships,
            defaults: &NO_DEFAULTS,
            member_alerts: None,
            team_alerts: None,
            durations: &NO_DURATIONS,
            models,
            now: DateTime::UNIX_EPOCH,
        }
    }
}

// the budget scope's own text comes from the Python run and is carried in the case
struct ScriptedBudget {
    denial: Option<String>,
}

#[async_trait]
impl SamplingBudgetCheck for ScriptedBudget {
    async fn common_checks(
        &self,
        _request: SamplingBudgetRequest<'_>,
    ) -> Result<(), CommonChecksError> {
        let Some(message) = self.denial.as_deref() else {
            return Ok(());
        };
        Err(CommonChecksError::other(message.to_owned()))
    }
}

// access and budget refusals return before this point; no oracle case reaches the completion
struct Unscripted;

#[async_trait]
impl SamplingPipeline for Unscripted {
    async fn enrich(
        &self,
        data: RequestData,
        _request: &SyntheticMcpRequest,
        _token: &UserAPIKeyAuth,
    ) -> Result<RequestData, SamplingCallError> {
        Ok(data)
    }

    async fn guardrails(
        &self,
        data: RequestData,
        _token: &UserAPIKeyAuth,
    ) -> Result<RequestData, SamplingCallError> {
        Ok(data)
    }

    async fn complete(&self, _data: RequestData) -> Result<ChatResponse, SamplingCallError> {
        Err(SamplingCallError::Failed(
            "the completion is not scripted".to_owned(),
        ))
    }
}
