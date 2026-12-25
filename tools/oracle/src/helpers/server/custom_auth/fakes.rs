use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_end_users::object::EndUserRequest;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_key_validation::ports::{
    EndUserModelBudgetLimiter, KeyAccessEnforcer, KeyBudgetFallback, ProjectSnapshot,
    ProjectSource, RequestModels, ZeroCostProbe,
};
use betterlite_auth::auth_model_budgets::checks::ModelMaxBudget;
use betterlite_auth::auth_model_budgets::limits::UserModelBudgetLimiter;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::key_context::end_user::{EndUserSource, EnrichmentError};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::PydanticBool;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_error::error::ErrorClass;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_ops::custom_auth::post::{EndUserBudgetCheck, UserModelBudgetLookup};
use rust_decimal::Decimal;

use super::post::Episode;

const END_USER_ID: &str = "eu-1";
const PROJECT_ALIAS: &str = "new";
const BUDGET_MESSAGE: &str = "budget reached";
const ACCESS_MESSAGE: &str = "model not allowed";
const BUDGET_STATUS: u16 = 422;
const ACCESS_STATUS: u16 = 403;

pub(super) struct EndUsers(pub(super) Arc<Episode>);

#[async_trait]
impl EndUserSource for EndUsers {
    async fn end_user_object(
        &self,
        _request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EnrichmentError> {
        self.0.push("lookup_end_user".to_owned());
        Ok(self.0.script.end_user_row.0.then(end_user_row))
    }

    async fn default_budget(
        &self,
        _key_end_user_budget_id: Option<&str>,
    ) -> Result<Option<LiteLLMBudgetTable>, EnrichmentError> {
        Ok(None)
    }
}

pub(super) struct EndUserBudget(pub(super) Arc<Episode>);

#[async_trait]
impl EndUserBudgetCheck for EndUserBudget {
    async fn check(
        &self,
        _end_user: &LiteLLMEndUserTable,
        _route: &str,
    ) -> Result<(), AuthFailure> {
        self.0.push("end_user_budget".to_owned());
        if !self.0.script.end_user_budget_exceeded.0 {
            return Ok(());
        }
        Err(AuthFailure::BudgetExceeded {
            message: BUDGET_MESSAGE.to_owned(),
            status_code: Some(BUDGET_STATUS),
            llm_provider: String::new(),
        })
    }
}

pub(super) struct Access(pub(super) Arc<Episode>);

#[async_trait]
impl KeyAccessEnforcer for Access {
    async fn enforce(
        &self,
        _key: &UserAPIKeyAuth,
        _body: &mut JsonObject,
        route: &str,
    ) -> Result<(), AuthFailure> {
        self.0.push(format!("access:{route}"));
        if !self.0.script.access_denied.0 {
            return Ok(());
        }
        Err(AuthFailure::Http {
            detail: ACCESS_MESSAGE.to_owned(),
            param: None,
            status_code: ACCESS_STATUS,
            invalid_virtual_key: false,
        })
    }
}

pub(super) struct Models(pub(super) Arc<Episode>);

impl RequestModels for Models {
    fn model(
        &self,
        _request_data: &JsonObject,
        _route: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<RequestedModels>, Box<AuthFailure>> {
        self.0.push("models".to_owned());
        Ok(self.0.next_model().map(RequestedModels::One))
    }
}

pub(super) struct Zero(pub(super) Arc<Episode>);

impl ZeroCostProbe for Zero {
    fn is_zero(&self, _model: &RequestedModels) -> bool {
        self.0.push("zero_cost".to_owned());
        self.0.script.free.0
    }
}

pub(super) struct KeyBudget(pub(super) Arc<Episode>);

#[async_trait]
impl KeyBudgetFallback for KeyBudget {
    async fn check(
        &self,
        _auth: &UserAPIKeyAuth,
        model: &str,
        _data: &mut JsonObject,
        _path: &str,
    ) -> Result<(), AuthFailure> {
        // LiteLLM reaches the fallback only for a key that carries a model budget map of its own
        if self.0.script.key_model_max_budget.0 {
            self.0.push(format!("key_budget:{model}"));
        }
        Ok(())
    }
}

pub(super) struct UserBudget(pub(super) Arc<Episode>);

#[async_trait]
impl UserModelBudgetLookup for UserBudget {
    async fn read(&self, _user_id: Option<&str>) -> Option<ModelMaxBudget> {
        self.0.push("user_budget".to_owned());
        self.0.script.user_budget.clone()
    }
}

pub(super) struct UserModelLimiter(pub(super) Arc<Episode>);

pub(super) struct EndUserModelLimiter(pub(super) Arc<Episode>);

// LiteLLM raises on an exceeded model budget and ignores the boolean, so both limiters only record the call
macro_rules! model_limiter {
    ($fake:ident, $port:ident, $method:ident, $id:ident, $model:ident, $label:literal) => {
        #[async_trait]
        impl $port for $fake {
            async fn $method(
                &self,
                $id: &str,
                _budget: &BTreeMap<String, JsonData>,
                $model: &str,
            ) -> Result<bool, ErrorClass> {
                self.0.push(format!($label));
                Ok(true)
            }
        }
    };
}

model_limiter!(
    UserModelLimiter,
    UserModelBudgetLimiter,
    is_user_within_model_budget,
    user_id,
    model,
    "user_model:{user_id}:{model}"
);

model_limiter!(
    EndUserModelLimiter,
    EndUserModelBudgetLimiter,
    // ast-grep-ignore: no-long-names
    is_end_user_within_model_budget,
    end_user_id,
    _model,
    "end_user_model:{end_user_id}"
);

pub(super) struct Projects(pub(super) Arc<Episode>);

#[async_trait]
impl ProjectSource for Projects {
    async fn get(&self, project_id: &str) -> Result<Option<ProjectSnapshot>, AuthFailure> {
        self.0.push(format!("project:{project_id}"));
        if !self.0.script.project_row.0 {
            return Ok(None);
        }
        Ok(Some(ProjectSnapshot {
            metadata: Some(Payload(BTreeMap::from([(
                "team".to_owned(),
                JsonData::String("t1".to_owned()),
            )]))),
            alias: Some(PROJECT_ALIAS.to_owned()),
        }))
    }
}

fn end_user_row() -> LiteLLMEndUserTable {
    LiteLLMEndUserTable {
        user_id: END_USER_ID.to_owned(),
        blocked: PydanticBool(false),
        alias: None,
        spend: Decimal::ZERO,
        allowed_model_region: None,
        default_model: None,
        budget_id: None,
        litellm_budget_table: None,
        object_permission_id: None,
        object_permission: None,
    }
}
