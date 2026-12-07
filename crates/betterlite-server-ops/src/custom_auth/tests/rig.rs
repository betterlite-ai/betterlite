use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_end_users::object::EndUserRequest;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_key_validation::ports::{
    EndUserModelBudgetLimiter, KeyAccessEnforcer, KeyBudgetFallback, ProjectSnapshot,
    ProjectSource, RequestModels, ZeroCostProbe,
};
use betterlite_auth::auth_model_budgets::limits::UserModelBudgetLimiter;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::key_context::end_user::{EndUserSource, EnrichmentError};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::BudgetExceededDetails;
use betterlite_models::model_registration::JsonObject;
use rust_decimal::Decimal;

use crate::custom_auth::post::{EndUserBudgetCheck, PostPorts, UserModelBudgetLookup};

use super::{SharedLog, record, shared};

pub(super) fn exceeded_details(status_code: u16) -> BudgetExceededDetails {
    BudgetExceededDetails {
        current_cost: Decimal::new(5, 0),
        max_budget: Decimal::new(4, 0),
        message: Some("budget reached".to_owned()),
        provider: String::new(),
        entity_type: None,
        entity_id: None,
        status_code,
    }
}

pub(super) struct Rig {
    pub(super) log: SharedLog,
    pub(super) end_users: ScriptedEndUsers,
    pub(super) end_user_budget: ScriptedEndUserBudget,
    pub(super) access: ScriptedAccess,
    models: ScriptedModels,
    pub(super) zero: ScriptedZeroCost,
    key_budget: ScriptedKeyBudget,
    pub(super) user_budget: ScriptedUserBudget,
    user_model: ScriptedUserModelBudget,
    pub(super) end_user_model: ScriptedEndUserModelBudget,
    pub(super) projects: ScriptedProjects,
}

impl Rig {
    pub(super) fn new() -> Self {
        let log = shared();
        Self {
            end_users: ScriptedEndUsers::new(&log),
            end_user_budget: ScriptedEndUserBudget::new(&log),
            access: ScriptedAccess::new(&log),
            models: ScriptedModels::new(&log),
            zero: ScriptedZeroCost::new(&log),
            key_budget: ScriptedKeyBudget::new(&log),
            user_budget: ScriptedUserBudget::new(&log),
            user_model: ScriptedUserModelBudget::new(&log),
            end_user_model: ScriptedEndUserModelBudget::new(&log),
            projects: ScriptedProjects::new(&log),
            log,
        }
    }

    pub(super) const fn ports(&self) -> PostPorts<'_> {
        PostPorts {
            end_users: &self.end_users,
            end_user_budget: &self.end_user_budget,
            access: &self.access,
            models: &self.models,
            zero_cost: &self.zero,
            key_budget: &self.key_budget,
            user_budget: &self.user_budget,
            user_model_budget: &self.user_model,
            end_user_model_budget: &self.end_user_model,
            projects: &self.projects,
        }
    }

    pub(super) fn reply(&self, model: Option<&str>) {
        self.models
            .replies
            .lock()
            .unwrap()
            .push_back(model.map(|name| RequestedModels::One(name.to_owned())));
    }
}

pub(super) enum LookupFault {
    Budget,
    Other,
}

pub(super) struct ScriptedEndUsers {
    log: SharedLog,
    pub(super) row: Option<LiteLLMEndUserTable>,
    pub(super) fault: Option<LookupFault>,
}

impl ScriptedEndUsers {
    fn new(log: &SharedLog) -> Self {
        Self {
            log: Arc::clone(log),
            row: None,
            fault: None,
        }
    }
}

#[async_trait]
impl EndUserSource for ScriptedEndUsers {
    async fn end_user_object(
        &self,
        request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EnrichmentError> {
        record(
            &self.log,
            format!("end_user:{}", request.end_user_id.unwrap_or("none")),
        );
        match self.fault {
            Some(LookupFault::Budget) => Err(EnrichmentError::BudgetExceeded {
                details: Box::new(exceeded_details(422)),
            }),
            Some(LookupFault::Other) => Err(EnrichmentError::Other {
                message: "lookup failed".to_owned(),
            }),
            None => Ok(self.row.clone()),
        }
    }

    async fn default_budget(
        &self,
        _key_end_user_budget_id: Option<&str>,
    ) -> Result<Option<LiteLLMBudgetTable>, EnrichmentError> {
        record(&self.log, "default_budget".to_owned());
        Ok(None)
    }
}

pub(super) struct ScriptedEndUserBudget {
    log: SharedLog,
    pub(super) failure: Option<AuthFailure>,
}

impl ScriptedEndUserBudget {
    fn new(log: &SharedLog) -> Self {
        Self {
            log: Arc::clone(log),
            failure: None,
        }
    }
}

#[async_trait]
impl EndUserBudgetCheck for ScriptedEndUserBudget {
    async fn check(&self, end_user: &LiteLLMEndUserTable, route: &str) -> Result<(), AuthFailure> {
        record(
            &self.log,
            format!("end_user_budget:{}:{route}", end_user.user_id),
        );
        self.failure.clone().map_or(Ok(()), Err)
    }
}

pub(super) struct ScriptedAccess {
    log: SharedLog,
    pub(super) failure: Option<AuthFailure>,
}

impl ScriptedAccess {
    fn new(log: &SharedLog) -> Self {
        Self {
            log: Arc::clone(log),
            failure: None,
        }
    }
}

#[async_trait]
impl KeyAccessEnforcer for ScriptedAccess {
    async fn enforce(
        &self,
        _token: &UserAPIKeyAuth,
        _request_data: &mut JsonObject,
        route: &str,
    ) -> Result<(), AuthFailure> {
        record(&self.log, format!("access:{route}"));
        self.failure.clone().map_or(Ok(()), Err)
    }
}

struct ScriptedModels {
    log: SharedLog,
    replies: Mutex<VecDeque<Option<RequestedModels>>>,
}

impl ScriptedModels {
    fn new(log: &SharedLog) -> Self {
        Self {
            log: Arc::clone(log),
            replies: Mutex::new(VecDeque::new()),
        }
    }
}

impl RequestModels for ScriptedModels {
    fn model(
        &self,
        _request_data: &JsonObject,
        _route: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<RequestedModels>, Box<AuthFailure>> {
        record(&self.log, "model".to_owned());
        let mut replies = self.replies.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(replies.pop_front().flatten())
    }
}

pub(super) struct ScriptedZeroCost {
    log: SharedLog,
    pub(super) zero: bool,
}

impl ScriptedZeroCost {
    fn new(log: &SharedLog) -> Self {
        Self {
            log: Arc::clone(log),
            zero: false,
        }
    }
}

impl ZeroCostProbe for ScriptedZeroCost {
    fn is_zero(&self, _model: &RequestedModels) -> bool {
        record(&self.log, "zero_cost".to_owned());
        self.zero
    }
}

struct ScriptedKeyBudget {
    log: SharedLog,
    failure: Option<AuthFailure>,
}

impl ScriptedKeyBudget {
    fn new(log: &SharedLog) -> Self {
        Self {
            log: Arc::clone(log),
            failure: None,
        }
    }
}

#[async_trait]
impl KeyBudgetFallback for ScriptedKeyBudget {
    async fn check(
        &self,
        _token: &UserAPIKeyAuth,
        model: &str,
        _request_data: &mut JsonObject,
        _route: &str,
    ) -> Result<(), AuthFailure> {
        record(&self.log, format!("key_budget:{model}"));
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        Ok(())
    }
}

pub(super) struct ScriptedUserBudget {
    log: SharedLog,
    pub(super) answer: Option<BTreeMap<String, JsonData>>,
}

impl ScriptedUserBudget {
    fn new(log: &SharedLog) -> Self {
        Self {
            log: Arc::clone(log),
            answer: None,
        }
    }
}

#[async_trait]
impl UserModelBudgetLookup for ScriptedUserBudget {
    async fn read(&self, user_id: Option<&str>) -> Option<BTreeMap<String, JsonData>> {
        record(
            &self.log,
            format!("user_budget:{}", user_id.unwrap_or("none")),
        );
        self.answer.clone()
    }
}

struct ScriptedUserModelBudget {
    log: SharedLog,
    failure: Option<ErrorClass>,
}

impl ScriptedUserModelBudget {
    fn new(log: &SharedLog) -> Self {
        Self {
            log: Arc::clone(log),
            failure: None,
        }
    }
}

pub(super) struct ScriptedEndUserModelBudget {
    log: SharedLog,
    pub(super) failure: Option<ErrorClass>,
}

impl ScriptedEndUserModelBudget {
    fn new(log: &SharedLog) -> Self {
        Self {
            log: Arc::clone(log),
            failure: None,
        }
    }
}

// the post checks ignore the boolean answer unless it raises, as LiteLLM's limiter raises
macro_rules! scripted_limiter {
    ($fake:ident, $port:ident, $method:ident, $id:ident, $model:ident, $label:literal) => {
        #[async_trait]
        impl $port for $fake {
            async fn $method(
                &self,
                $id: &str,
                _budget: &BTreeMap<String, JsonData>,
                $model: &str,
            ) -> Result<bool, ErrorClass> {
                record(&self.log, format!($label));
                self.failure.clone().map_or(Ok(true), Err)
            }
        }
    };
}

scripted_limiter!(
    ScriptedUserModelBudget,
    UserModelBudgetLimiter,
    is_user_within_model_budget,
    user_id,
    model,
    "user_model:{user_id}:{model}"
);

scripted_limiter!(
    ScriptedEndUserModelBudget,
    EndUserModelBudgetLimiter,
    is_end_user_within_model_budget,
    end_user_id,
    model,
    "end_user_model:{end_user_id}:{model}"
);

pub(super) struct ScriptedProjects {
    log: SharedLog,
    pub(super) row: Option<(Option<Payload>, Option<String>)>,
}

impl ScriptedProjects {
    fn new(log: &SharedLog) -> Self {
        Self {
            log: Arc::clone(log),
            row: None,
        }
    }
}

#[async_trait]
impl ProjectSource for ScriptedProjects {
    async fn get(&self, project_id: &str) -> Result<Option<ProjectSnapshot>, AuthFailure> {
        record(&self.log, format!("project:{project_id}"));
        Ok(self
            .row
            .clone()
            .map(|(metadata, alias)| ProjectSnapshot { metadata, alias }))
    }
}
