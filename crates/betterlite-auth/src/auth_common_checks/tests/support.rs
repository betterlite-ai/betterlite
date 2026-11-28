use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::auth_common_checks::Settings as CommonSettings;
use betterlite_config::sections::auth_pricing::MaxBudget;
use betterlite_config::sections::auth_pricing::Settings as PricingSettings;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use rust_decimal::Decimal;

use crate::agent_access_groups::ceiling::AgentAccessGroupCeiling;
use crate::agent_access_groups::error::AccessGroupsError;
use crate::agent_caller::error::AgentCallerError;
use crate::agent_policy::AgentResponse;
use crate::agent_registry::AgentRegistry;
use crate::auth_common_checks::context::{
    Collaborators, EndUserBudgetPort, RequestMetadataPort, RequestState, ResourceGrantPort,
    RouteGate, RouteRequest, TeamOrganizationFailure, TeamOrganizationPort, TraceIdPort,
    UserAlertSink, UserBudget, UserBudgetAlert,
};
use crate::auth_common_checks::error::CommonChecksError;
use crate::auth_common_checks::run_common_checks;
use crate::auth_end_users::defaults::MemberBudgetError;
use crate::auth_key_budgets::spend::{SpendReadError, SpendReader};
use crate::auth_model_grants::access_source::AgentAccessSource;
use crate::auth_model_patterns::decision::ModelAccessContext;
use crate::auth_model_patterns::pattern::UnresolvedProviderInference;
use crate::auth_org_lookup::error::OrgLookupError;
use crate::auth_prefetch::rows::CachedProject;
use crate::auth_pricing::cache::ZeroCostCache;
use crate::auth_pricing::catalog::{
    ModelGroupCosts, PricingCatalog, PricingDeployment, PricingError,
};
use crate::auth_request_models::catalog::{CoreDecoders, EmptyCatalog, RequestModelResolver};
use crate::auth_team_lookup::error::TeamLookupError;
use crate::auth_team_lookup::lookup::TeamLookup;
use crate::auth_tenant_budgets::{TenantAdmission, TenantSources};
use crate::auth_user_lookup::error::UserLookupError;
use crate::budget_primitives::window_start::DurationParser;
use crate::current_spend::SpendQuery;
use crate::end_user_registry::errors::RegistryError;
use crate::membership_load::error::MembershipLoadError;
use crate::model_grant_intersection::sources::{GrantSources, ServingFailure, ServingGroups};
use crate::pass_through_registry::PassThroughRegistry;
use crate::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use crate::team_budget_admission::TeamAdmission;
use crate::team_budget_admission::sources::{DefaultBudgetSource, MembershipSource};

pub(crate) static UNRESOLVED: UnresolvedProviderInference = UnresolvedProviderInference;

pub(crate) static EMPTY_ROUTES: PassThroughRegistry = PassThroughRegistry {
    root_path: String::new(),
    registrations: Vec::new(),
};

// every collaborator this suite scripts, recording the calls the ordering tests assert
#[derive(Default)]
pub(crate) struct Recorded {
    pub(crate) events: Mutex<Vec<String>>,
    pub(crate) memberships: Mutex<Vec<(String, String)>>,
    pub(crate) membership: Mutex<Option<LiteLLMTeamMembership>>,
    pub(crate) membership_failure: Mutex<bool>,
    pub(crate) spends: Mutex<Vec<String>>,
    pub(crate) spend: Mutex<Decimal>,
    pub(crate) alerts: Mutex<Vec<UserBudgetAlert>>,
    pub(crate) chain_id: Mutex<Option<String>>,
    pub(crate) route_deny: Mutex<bool>,
    pub(crate) route_result: Mutex<bool>,
    pub(crate) organization: Mutex<Option<String>>,
    pub(crate) organization_http: Mutex<bool>,
    pub(crate) organization_other: Mutex<Option<String>>,
    pub(crate) end_users: Mutex<u32>,
    pub(crate) end_user_failure: Mutex<Option<String>>,
    pub(crate) vectors: Mutex<u32>,
    pub(crate) groups: Mutex<u32>,
}

impl Recorded {
    pub(crate) fn record(&self, event: String) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }

    pub(crate) fn seen(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn membership_calls(&self) -> Vec<(String, String)> {
        self.memberships
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn spend_calls(&self) -> Vec<String> {
        self.spends
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn alerts(&self) -> Vec<UserBudgetAlert> {
        self.alerts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl MembershipSource for Recorded {
    async fn team_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipLoadError> {
        self.record(format!("membership {user_id} {team_id}"));
        self.memberships
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((user_id.to_owned(), team_id.to_owned()));
        if *self
            .membership_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            return Err(MembershipLoadError::NoDatabase);
        }
        Ok(self
            .membership
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }
}

#[async_trait]
impl DefaultBudgetSource for Recorded {
    async fn team_member_default(
        &self,
        _budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTable>, MemberBudgetError> {
        Ok(None)
    }
}

#[async_trait]
impl SpendReader for Recorded {
    async fn read_spend(&self, query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError> {
        self.record(format!("spend {}", query.counter_key));
        self.spends
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(query.counter_key.to_owned());
        Ok(*self.spend.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl DurationParser for Recorded {
    fn seconds(&self, _spec: &str, _now: DateTime<Utc>) -> Option<i64> {
        None
    }
}

impl UserAlertSink for Recorded {
    fn schedule_user_budget(&self, alert: UserBudgetAlert) {
        self.record("user_alert".to_owned());
        self.alerts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(alert);
    }
}

impl RequestMetadataPort for Recorded {
    fn pre_seed_metadata(&self, body: &mut JsonObject, _route: &str) {
        self.record("pre_seed".to_owned());
        body.entry("metadata".to_owned())
            .or_insert_with(|| Json::Object(IndexMap::new()));
    }

    fn apply_key_tags(&self, body: &mut JsonObject, key_metadata: &Payload) {
        self.record("key_tags".to_owned());
        let Some(JsonData::Array(tags)) = key_metadata.0.get("tags") else {
            return;
        };
        let slot = body
            .entry("metadata".to_owned())
            .or_insert_with(|| Json::Object(IndexMap::new()));
        let Json::Object(metadata) = slot else {
            return;
        };
        let existing = metadata
            .entry("tags".to_owned())
            .or_insert_with(|| Json::List(Vec::new()));
        let Json::List(list) = existing else {
            return;
        };
        for tag in tags {
            if let JsonData::String(text) = tag {
                list.push(Json::Text(text.clone()));
            }
        }
    }

    fn tags(&self, body: &JsonObject) -> Vec<String> {
        let Some(Json::Object(metadata)) = body.get("metadata") else {
            return Vec::new();
        };
        let Some(Json::List(tags)) = metadata.get("tags") else {
            return Vec::new();
        };
        tags.iter()
            .filter_map(|tag| match tag {
                Json::Text(text) => Some(text.clone()),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            })
            .collect()
    }
}

impl TraceIdPort for Recorded {
    fn chain_id(&self, _headers: &IndexMap<String, String>) -> Option<String> {
        self.chain_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl RouteGate for Recorded {
    fn check(&self, request: &RouteRequest<'_>) -> Result<bool, Box<ProxyException>> {
        self.record(format!("route {}", request.route));
        if *self
            .route_deny
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            return Err(Box::new(ProxyException::new(ProxyExceptionInit {
                message: "the route is admin only".to_owned(),
                error_type: "custom_admin_only_route".to_owned(),
                param: Some("None".to_owned()),
                code: ExceptionCode::Status(403),
                headers: BTreeMap::new(),
                openai_code: None,
                provider_specific_fields: BTreeMap::new(),
            })));
        }
        Ok(*self
            .route_result
            .lock()
            .unwrap_or_else(PoisonError::into_inner))
    }
}

#[async_trait]
impl EndUserBudgetPort for Recorded {
    async fn check_budget(
        &self,
        end_user: &LiteLLMEndUserTable,
        _route: &str,
    ) -> Result<(), CommonChecksError> {
        *self
            .end_users
            .lock()
            .unwrap_or_else(PoisonError::into_inner) += 1;
        match self
            .end_user_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        {
            Some(message) => Err(CommonChecksError::other(message)),
            None => {
                self.record(format!("end_user {}", end_user.user_id));
                Ok(())
            }
        }
    }
}

#[async_trait]
impl TeamOrganizationPort for Recorded {
    async fn team_organization_id(
        &self,
        team_id: &str,
    ) -> Result<Option<String>, TeamOrganizationFailure> {
        self.record(format!("team_org {team_id}"));
        if *self
            .organization_http
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            return Err(TeamOrganizationFailure::Http);
        }
        if let Some(message) = self
            .organization_other
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        {
            return Err(TeamOrganizationFailure::Other(message));
        }
        Ok(self
            .organization
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }
}

#[async_trait]
impl ResourceGrantPort for Recorded {
    async fn check_vector_stores(
        &self,
        _body: &JsonObject,
        _token: Option<&UserAPIKeyAuth>,
        _team: Option<&LiteLLMTeamTable>,
    ) -> Result<(), CommonChecksError> {
        *self.vectors.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        self.record("vector".to_owned());
        Ok(())
    }
}

#[async_trait]
impl ServingGroups for Recorded {
    async fn groups_for(
        &self,
        model: &str,
        _team_id: Option<&str>,
    ) -> Result<BTreeSet<String>, ServingFailure> {
        *self.groups.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        self.record(format!("groups {model}"));
        Ok(BTreeSet::new())
    }
}

// no agent access group or caller stand-in answers, so only the key's own agent record narrows a model
pub(crate) struct NoAgentAccess;

#[async_trait]
impl AgentAccessSource for NoAgentAccess {
    fn managed_policy(&self, _auth: Option<&UserAPIKeyAuth>) -> Option<AgentResponse> {
        None
    }

    async fn managed_ceilings(
        &self,
        _policy: &AgentResponse,
    ) -> Result<Vec<AgentAccessGroupCeiling>, AccessGroupsError> {
        Ok(Vec::new())
    }

    async fn unmanaged_ceiling(
        &self,
        _agent_id: &str,
    ) -> Result<Option<AgentAccessGroupCeiling>, AccessGroupsError> {
        Ok(None)
    }

    async fn caller_auth(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<UserAPIKeyAuth>, AgentCallerError> {
        Ok(None)
    }

    async fn caller_team(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, AgentCallerError> {
        Ok(None)
    }

    async fn caller_user(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<LiteLLMUserTable>, AgentCallerError> {
        Ok(None)
    }
}

// the stamp's sources: one budgeted group answers, so the serving lookup runs, and every object walk finds nothing
pub(crate) struct NoGrantObjects;

#[async_trait]
impl GrantSources for NoGrantObjects {
    async fn team_object(
        &self,
        _team_id: &str,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        Err(TeamLookupError::NoDatabase)
    }

    async fn user_object(
        &self,
        _user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, UserLookupError> {
        Ok(None)
    }

    async fn project_object(
        &self,
        _project_id: &str,
        _now: f64,
    ) -> Result<Option<CachedProject>, OrgLookupError> {
        Ok(None)
    }

    async fn organization(
        &self,
        _org_id: &str,
    ) -> Result<Option<OrganizationTable>, OrgLookupError> {
        Ok(None)
    }

    async fn membership(
        &self,
        _user_id: &str,
        _team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipLoadError> {
        Ok(None)
    }

    async fn budget_groups(&self) -> Result<Option<BTreeSet<String>>, RegistryError> {
        Ok(Some(BTreeSet::from(["ag-key".to_owned()])))
    }
}

// the router's pricing answer: one deployment with a positive input cost, or a group with none
#[derive(Debug)]
pub(crate) struct Pricing {
    pub(crate) priced: bool,
}

impl PricingCatalog for Pricing {
    fn model_group_info(&self, _model: &str) -> Result<Option<ModelGroupCosts>, PricingError> {
        Ok(Some(ModelGroupCosts {
            input_cost_per_token: None,
            output_cost_per_token: None,
        }))
    }

    fn model_list(&self, _model: &str) -> Result<Vec<PricingDeployment>, PricingError> {
        if !self.priced {
            return Ok(Vec::new());
        }
        let mut params = JsonObject::new();
        params.insert("model".to_owned(), Json::Text("gpt-4".to_owned()));
        params.insert(
            "input_cost_per_token".to_owned(),
            Json::Number(serde_json::Number::from_f64(0.000_001).expect("the cost is finite")),
        );
        Ok(vec![PricingDeployment {
            litellm_params: params,
            model_info: JsonObject::new(),
        }])
    }

    fn deployment_model_info(
        &self,
        _model_id: &str,
        _model_name: &str,
    ) -> Result<Option<JsonObject>, PricingError> {
        Ok(None)
    }

    fn raw_cost_entry(&self, _model_id: &str) -> Option<&JsonObject> {
        None
    }

    fn zero_cost_cache(&self) -> Option<&ZeroCostCache> {
        None
    }
}

// the request and the collaborators one run_common_checks call reads
pub(crate) struct Harness {
    pub(crate) recorder: Arc<Recorded>,
    pub(crate) pricing: Option<Arc<dyn PricingCatalog>>,
    pub(crate) team_lookup: Option<TeamLookup>,
    pub(crate) grants: Option<NoGrantObjects>,
    pub(crate) registry: AgentRegistry,
    pub(crate) global_model_aliases: BTreeMap<String, String>,
    pub(crate) settings: CommonSettings,
    pub(crate) pricing_settings: PricingSettings,
    pub(crate) route: String,
    pub(crate) method: String,
    pub(crate) body: JsonObject,
    pub(crate) headers: JsonObject,
    pub(crate) query: JsonObject,
    pub(crate) trace_headers: IndexMap<String, String>,
    pub(crate) path_params: BTreeSet<String>,
    pub(crate) team_id: Option<String>,
    pub(crate) token: Option<UserAPIKeyAuth>,
    pub(crate) team: Option<LiteLLMTeamTable>,
    pub(crate) team_cached: Option<LiteLLMTeamTableCachedObj>,
    pub(crate) project: Option<CachedProject>,
    pub(crate) user: Option<LiteLLMUserTable>,
    pub(crate) user_budget: Option<UserBudget>,
    pub(crate) end_user: Option<LiteLLMEndUserTable>,
    pub(crate) global_spend: Option<Decimal>,
    pub(crate) skip_budget_checks: bool,
}

impl Harness {
    pub(crate) fn new() -> Self {
        Self {
            recorder: Arc::new(Recorded::default()),
            pricing: None,
            team_lookup: None,
            grants: None,
            registry: AgentRegistry::default(),
            global_model_aliases: BTreeMap::new(),
            settings: CommonSettings::default(),
            pricing_settings: PricingSettings {
                enforce_user_param: false,
                reject_clientside_tags: false,
                max_budget: MaxBudget::Finite(Decimal::ZERO),
            },
            route: "/v1/chat/completions".to_owned(),
            method: "POST".to_owned(),
            body: JsonObject::new(),
            headers: JsonObject::new(),
            query: JsonObject::new(),
            trace_headers: IndexMap::new(),
            path_params: BTreeSet::new(),
            team_id: None,
            token: None,
            team: None,
            team_cached: None,
            project: None,
            user: None,
            user_budget: None,
            end_user: None,
            global_spend: None,
            skip_budget_checks: false,
        }
    }

    pub(crate) fn with_model(mut self, model: &str) -> Self {
        self.body
            .insert("model".to_owned(), Json::Text(model.to_owned()));
        self
    }

    pub(crate) fn with_token(mut self, text: &str) -> Self {
        self.token = Some(key(text));
        self
    }

    pub(crate) async fn run(&mut self) -> Result<bool, CommonChecksError> {
        let recorder = Arc::clone(&self.recorder);
        let user_budget = self
            .user_budget
            .clone()
            .or_else(|| self.user.as_ref().and_then(UserBudget::from_row));
        let resolver = RequestModelResolver {
            catalog: Arc::new(EmptyCatalog),
            decoders: Arc::new(CoreDecoders),
        };
        let models = ModelAccessContext {
            view: None,
            global_model_aliases: &self.global_model_aliases,
            compaction: None,
            provider: &UNRESOLVED,
            max_recurse_depth: 5,
        };
        let durations: &(dyn DurationParser + Sync) = recorder.as_ref();
        let teams = TeamAdmission {
            reader: recorder.as_ref(),
            memberships: recorder.as_ref(),
            defaults: recorder.as_ref(),
            member_alerts: None,
            team_alerts: None,
            durations,
            models: &models,
            now: Utc::now(),
        };
        let tenant = TenantAdmission {
            reader: recorder.as_ref(),
            alerts: None,
        };
        let agent_access = NoAgentAccess;
        let sources = TenantSources {
            database: false,
            organizations: None,
            cache: None,
            tags: None,
            groups: None,
        };
        let mut request = RequestState {
            route: &self.route,
            method: Some(self.method.as_str()),
            headers: Some(&self.headers),
            query: Some(&self.query),
            endpoint_marker: None,
            path_params: &self.path_params,
            team_id: self.team_id.as_deref(),
            body: &mut self.body,
            token: self.token.as_mut(),
            team: self.team.as_ref(),
            team_cached: self.team_cached.as_ref(),
            project: self.project.as_ref(),
            user: self.user.as_ref(),
            user_budget,
            end_user: self.end_user.as_ref(),
            global_spend: self.global_spend,
            skip_budget_checks: self.skip_budget_checks,
            settings: self.settings,
            pricing_settings: self.pricing_settings,
            trace_headers: &self.trace_headers,
        };
        let grants: Option<&dyn GrantSources> = match &self.grants {
            Some(grant) => Some(grant),
            None => None,
        };
        let deps = Collaborators {
            resolver: &resolver,
            pricing: self.pricing.as_deref(),
            team_lookup: self.team_lookup.as_ref(),
            models: &models,
            teams: &teams,
            tenant_sources: &sources,
            tenant: &tenant,
            grants,
            serving: Some(recorder.as_ref()),
            metadata: recorder.as_ref(),
            trace: recorder.as_ref(),
            user_alerts: Some(recorder.as_ref()),
            end_user_budget: Some(recorder.as_ref()),
            registry: &self.registry,
            agent_access: Some(&agent_access),
            route_gate: recorder.as_ref(),
            route_registry: &EMPTY_ROUTES,
            admin_only_routes: &[],
            team_allowed_routes: &[],
            user_id_query: None,
            team_org: Some(recorder.as_ref()),
            route_template: None,
            resources: Some(recorder.as_ref()),
            tools: None,
        };
        run_common_checks(&mut request, &deps).await
    }
}

pub(crate) fn key(text: &str) -> UserAPIKeyAuth {
    let JsonData::Object(fields) = serde_json::from_str(text).expect("the key fixture decodes")
    else {
        panic!("the key fixture is an object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key fixture constructs")
}

pub(crate) fn team(text: &str) -> LiteLLMTeamTable {
    serde_json::from_str(text).expect("the team fixture decodes")
}

pub(crate) fn user(text: &str) -> LiteLLMUserTable {
    serde_json::from_str(text).expect("the user fixture decodes")
}

pub(crate) fn membership(text: &str) -> LiteLLMTeamMembership {
    serde_json::from_str(text).expect("the membership fixture decodes")
}
