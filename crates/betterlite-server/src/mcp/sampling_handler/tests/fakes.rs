use std::collections::BTreeMap;
use std::str::from_utf8;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_auth::auth_common_checks::error::CommonChecksError;
use betterlite_auth::auth_end_users::defaults::MemberBudgetError;
use betterlite_auth::auth_key_budgets::key_budget::{BUDGET_EXCEEDED_STATUS, Denial};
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
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::project::ProjectTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_mcp::sampling_convert::model_preferences::ModelInfo;
use betterlite_mcp::server_utils::synthetic::SyntheticMcpRequest;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::response::ChatResponse;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;

use super::super::params::CreateMessageRequestParams;
use super::super::ports::{
    SamplingBudgetCheck, SamplingBudgetRequest, SamplingCallError, SamplingEntities,
    SamplingEntityError, SamplingPipeline,
};
use super::super::wiring::{SamplingAccess, SamplingCatalog, SamplingContext, SamplingWiring};

static UNRESOLVED: UnresolvedProviderInference = UnresolvedProviderInference;

pub(super) fn params(json: &str) -> CreateMessageRequestParams {
    serde_json::from_str(json).unwrap()
}

pub(super) const fn no_context() -> SamplingContext<'static> {
    SamplingContext {
        raw_headers: None,
        client_ip: None,
    }
}

pub(super) fn token(fields: &[(&str, JsonData)]) -> UserAPIKeyAuth {
    let mut map = BTreeMap::new();
    for (name, value) in fields {
        map.insert((*name).to_owned(), value.clone());
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(map)).unwrap()
}

pub(super) fn text(value: &str) -> JsonData {
    JsonData::String(value.to_owned())
}

// a key that carries a real API key plus the case's identity fields
pub(super) fn keyed(extra: &[(&str, JsonData)]) -> UserAPIKeyAuth {
    let mut fields: Vec<(&str, JsonData)> = vec![("api_key", text("sk-test"))];
    for (name, value) in extra {
        fields.push((*name, value.clone()));
    }
    token(&fields)
}

pub(super) fn string_list(values: &[&str]) -> JsonData {
    let mut items = Vec::with_capacity(values.len());
    for value in values {
        items.push(JsonData::String((*value).to_owned()));
    }
    JsonData::Array(items)
}

pub(super) fn row_of<T>(fields: BTreeMap<String, JsonData>) -> T
where
    T: DeserializeOwned,
{
    let encoded = serde_json::to_string(&JsonData::Object(fields)).unwrap();
    serde_json::from_str(&encoded).unwrap()
}

pub(super) fn team_row(team_id: &str, models: &[&str]) -> LiteLLMTeamTable {
    let mut fields = BTreeMap::new();
    fields.insert("team_id".to_owned(), JsonData::String(team_id.to_owned()));
    fields.insert("models".to_owned(), string_list(models));
    row_of(fields)
}

pub(super) fn user_row(user_id: &str, models: &[&str]) -> LiteLLMUserTable {
    let mut fields = BTreeMap::new();
    fields.insert("user_id".to_owned(), JsonData::String(user_id.to_owned()));
    fields.insert("models".to_owned(), string_list(models));
    row_of(fields)
}

pub(super) fn project_row(project_id: &str, models: &[&str]) -> ProjectTable {
    let mut fields = BTreeMap::new();
    fields.insert(
        "project_id".to_owned(),
        JsonData::String(project_id.to_owned()),
    );
    fields.insert("models".to_owned(), string_list(models));
    row_of(fields)
}

pub(super) fn membership_row(
    user_id: &str,
    team_id: &str,
    allowed_models: &[&str],
) -> LiteLLMTeamMembership {
    let mut budget = BTreeMap::new();
    budget.insert("allowed_models".to_owned(), string_list(allowed_models));
    let mut fields = BTreeMap::new();
    fields.insert("user_id".to_owned(), JsonData::String(user_id.to_owned()));
    fields.insert("team_id".to_owned(), JsonData::String(team_id.to_owned()));
    fields.insert("litellm_budget_table".to_owned(), JsonData::Object(budget));
    row_of(fields)
}

#[derive(Debug, Default)]
pub(super) struct Entities {
    pub team: Option<Result<Option<LiteLLMTeamTable>, ()>>,
    pub user: Option<Result<Option<LiteLLMUserTable>, ()>>,
    pub project: Option<Result<Option<ProjectTable>, ()>>,
}

#[async_trait]
impl SamplingEntities for Entities {
    async fn team(&self, _team_id: &str) -> Result<Option<LiteLLMTeamTable>, SamplingEntityError> {
        match &self.team {
            Some(Ok(row)) => Ok(row.clone()),
            Some(Err(())) => Err(SamplingEntityError::Lookup("team".to_owned())),
            None => Ok(None),
        }
    }

    async fn user(&self, _user_id: &str) -> Result<Option<LiteLLMUserTable>, SamplingEntityError> {
        match &self.user {
            Some(Ok(row)) => Ok(row.clone()),
            Some(Err(())) => Err(SamplingEntityError::Lookup("user".to_owned())),
            None => Ok(None),
        }
    }

    async fn project(
        &self,
        _project_id: &str,
    ) -> Result<Option<ProjectTable>, SamplingEntityError> {
        match &self.project {
            Some(Ok(row)) => Ok(row.clone()),
            Some(Err(())) => Err(SamplingEntityError::Lookup("project".to_owned())),
            None => Ok(None),
        }
    }
}

#[derive(Default)]
pub(super) struct MembershipRows {
    pub row: Option<LiteLLMTeamMembership>,
    pub failing: bool,
}

#[async_trait]
impl MembershipSource for MembershipRows {
    async fn team_membership(
        &self,
        _user_id: &str,
        _team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipLoadError> {
        if self.failing {
            return Err(MembershipLoadError::NoDatabase);
        }
        Ok(self.row.clone())
    }
}

struct NoSpend;

#[async_trait]
impl SpendReader for NoSpend {
    async fn read_spend(&self, _query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError> {
        Ok(Decimal::ZERO)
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

#[derive(Default)]
pub(super) struct Admission {
    pub memberships: MembershipRows,
}

impl Admission {
    pub(super) fn team_admission<'deps>(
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

#[derive(Debug, Default)]
pub(super) struct Observed {
    pub bodies: Vec<RequestData>,
    pub teams: Vec<Option<String>>,
    pub users: Vec<Option<String>>,
    pub paths: Vec<String>,
    pub headers: Vec<Vec<String>>,
}

#[derive(Debug, Default)]
pub(super) struct ScriptedBudget {
    pub denial: Mutex<Option<String>>,
    pub observed: Mutex<Observed>,
}

#[async_trait]
impl SamplingBudgetCheck for ScriptedBudget {
    async fn common_checks(
        &self,
        request: SamplingBudgetRequest<'_>,
    ) -> Result<(), CommonChecksError> {
        {
            let mut observed = self.observed.lock().unwrap();
            observed.bodies.push(request.body.clone());
            observed
                .teams
                .push(request.team.map(|team| team.fields.base.team_id.clone()));
            observed
                .users
                .push(request.user.as_ref().map(|user| user.user_id.clone()));
            observed.paths.push(request.request.path.clone());
            observed.headers.push(header_text(request.request));
        }
        let denial = self.denial.lock().unwrap().clone();
        match denial {
            Some(message) => Err(CommonChecksError::denial(&Denial {
                current_cost: Decimal::ZERO,
                max_budget: Decimal::ZERO,
                entity_type: "team".to_owned(),
                entity_id: None,
                message,
                status_code: BUDGET_EXCEEDED_STATUS,
            })),
            None => Ok(()),
        }
    }
}

fn header_text(request: &SyntheticMcpRequest) -> Vec<String> {
    let mut lines = Vec::with_capacity(request.headers.len());
    for (raw_name, raw_value) in &request.headers {
        let (Ok(name), Ok(value)) = (from_utf8(raw_name), from_utf8(raw_value)) else {
            continue;
        };
        lines.push(format!("{name}: {value}"));
    }
    lines
}

#[derive(Default)]
pub(super) struct Pipeline {
    pub calls: Mutex<Vec<&'static str>>,
    pub propagated: Option<&'static str>,
    pub guardrail_failed: Option<&'static str>,
    pub completion: Mutex<Option<ChatResponse>>,
    pub completed: Mutex<Option<RequestData>>,
}

#[async_trait]
impl SamplingPipeline for Pipeline {
    async fn enrich(
        &self,
        mut data: RequestData,
        _request: &SyntheticMcpRequest,
        _token: &UserAPIKeyAuth,
    ) -> Result<RequestData, SamplingCallError> {
        self.enter(&mut data, "enrich");
        Ok(data)
    }

    async fn guardrails(
        &self,
        mut data: RequestData,
        _token: &UserAPIKeyAuth,
    ) -> Result<RequestData, SamplingCallError> {
        self.enter(&mut data, "guardrails");
        if let Some(message) = self.propagated {
            return Err(SamplingCallError::Propagated(Box::new(
                ProxyException::new(ProxyExceptionInit {
                    message: message.to_owned(),
                    error_type: String::new(),
                    param: None,
                    code: ExceptionCode::Absent,
                    headers: BTreeMap::new(),
                    openai_code: None,
                    provider_specific_fields: BTreeMap::new(),
                }),
            )));
        }
        if let Some(message) = self.guardrail_failed {
            return Err(SamplingCallError::Failed(message.to_owned()));
        }
        Ok(data)
    }

    async fn complete(&self, data: RequestData) -> Result<ChatResponse, SamplingCallError> {
        self.calls.lock().unwrap().push("complete");
        *self.completed.lock().unwrap() = Some(data);
        let scripted = self.completion.lock().unwrap().take();
        match scripted {
            Some(response) => Ok(response),
            None => Err(SamplingCallError::Failed(
                "no completion is scripted".to_owned(),
            )),
        }
    }
}

impl Pipeline {
    fn enter(&self, data: &mut RequestData, stage: &'static str) {
        self.calls.lock().unwrap().push(stage);
        push_stage(data, stage);
    }
}

pub(super) fn push_stage(data: &mut RequestData, stage: &str) {
    let mut stages = Vec::new();
    if let Some(Json::List(existing)) = data.shift_remove("stages") {
        stages = existing;
    }
    stages.push(Json::Text(stage.to_owned()));
    data.insert("stages".to_owned(), Json::List(stages));
}

pub(super) struct Harness {
    pub router_names: Vec<String>,
    pub model_list_names: Vec<String>,
    pub model_info: BTreeMap<String, ModelInfo>,
    pub default_model: Option<String>,
    pub fallback_sampling_model: Option<String>,
    pub aliases: BTreeMap<String, String>,
    pub entities: Option<Entities>,
    pub admission: Admission,
    pub budget: ScriptedBudget,
    pub pipeline: Pipeline,
    pub registry: PassThroughRegistry,
    pub exclusions: Vec<String>,
}

impl Default for Harness {
    fn default() -> Self {
        Self {
            router_names: Vec::new(),
            model_list_names: Vec::new(),
            model_info: BTreeMap::new(),
            default_model: Some("gpt-4o".to_owned()),
            fallback_sampling_model: None,
            aliases: BTreeMap::new(),
            entities: None,
            admission: Admission::default(),
            budget: ScriptedBudget::default(),
            pipeline: Pipeline::default(),
            registry: PassThroughRegistry {
                root_path: String::new(),
                registrations: Vec::new(),
            },
            exclusions: Vec::new(),
        }
    }
}

pub(super) fn model_context(harness: &Harness) -> ModelAccessContext<'_> {
    ModelAccessContext {
        view: None,
        global_model_aliases: &harness.aliases,
        compaction: None,
        provider: &UNRESOLVED,
        max_recurse_depth: 5,
    }
}

impl Harness {
    pub(super) fn with_entities(mut self, entities: Option<Entities>) -> Self {
        self.entities = entities;
        self
    }

    pub(super) fn with_exclusions(mut self, exclusions: Vec<String>) -> Self {
        self.exclusions = exclusions;
        self
    }

    pub(super) fn with_router_names(mut self, names: Vec<String>) -> Self {
        self.router_names = names;
        self
    }

    pub(super) fn with_model_list_names(mut self, names: Vec<String>) -> Self {
        self.model_list_names = names;
        self
    }

    pub(super) fn without_default_model(mut self) -> Self {
        self.default_model = None;
        self
    }

    pub(super) fn wiring<'proxy>(
        &'proxy self,
        context: &'proxy ModelAccessContext<'proxy>,
        admission: Option<&'proxy TeamAdmission<'proxy>>,
    ) -> SamplingWiring<'proxy> {
        SamplingWiring {
            catalog: SamplingCatalog {
                router_model_names: &self.router_names,
                model_list_names: &self.model_list_names,
                model_info: &self.model_info,
                default_model: self.default_model.as_deref(),
                fallback_sampling_model: self.fallback_sampling_model.as_deref(),
            },
            access: SamplingAccess {
                context,
                teams: None,
                entities: self
                    .entities
                    .as_ref()
                    .map(|entities: &Entities| -> &dyn SamplingEntities { entities }),
                admission,
            },
            budget: &self.budget,
            pipeline: &self.pipeline,
            route_registry: &self.registry,
            route_exclusions: &self.exclusions,
        }
    }
}
