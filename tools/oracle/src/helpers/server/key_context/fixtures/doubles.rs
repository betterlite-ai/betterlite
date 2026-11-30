use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::auth_end_users::object::EndUserRequest;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_request_models::catalog::CatalogError;
use betterlite_auth::entity_model_access::error::EntityModelAccessError;
use betterlite_auth::key_context::end_user::{EndUserSource, EnrichmentError};
use betterlite_auth::key_context::model_access::{
    FallbackRouteProbe, KeyModelAuthorizer, ModelNameRules, ProbeDenial, RequestModelSource,
};
use betterlite_auth::key_context::service::{AuthServiceEvent, AuthServiceSink};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::LiteLLMBudgetTable;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_error::error::details::BudgetExceededDetails;
// ast-grep-ignore: no-long-names
use betterlite_error::proxy_exception::model_access_denied::ModelAccessDeniedProxyException;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset};
use rust_decimal::Decimal;

use super::{Failure, FailureKind, Log, record};

pub(super) struct Clock(pub(super) DateTime<FixedOffset>);

impl SuccessClock for Clock {
    fn now(&self) -> DateTime<FixedOffset> {
        self.0
    }
}

pub(super) struct Sink(pub(super) Log);

impl AuthServiceSink for Sink {
    fn emit(&self, event: &AuthServiceEvent) {
        record(
            &self.0,
            format!("hook:{}:{}", event.route, event.start_time.timestamp()),
        );
    }
}

pub(super) struct Names(pub(super) Log);

#[async_trait]
impl ModelNameRules for Names {
    async fn normalize(&self, request_data: &mut JsonObject) -> Result<(), CatalogError> {
        record(&self.0, "normalize".to_owned());
        request_data.insert("model".to_owned(), Json::Text("normalized".to_owned()));
        Ok(())
    }

    async fn resolve_alias(&self, request_data: &mut JsonObject) -> Result<(), CatalogError> {
        record(&self.0, "alias".to_owned());
        request_data.insert("model".to_owned(), Json::Text("aliased".to_owned()));
        Ok(())
    }
}

pub(super) struct Primary(pub(super) Option<String>);

impl RequestModelSource for Primary {
    fn model(&self, _request_data: &JsonObject) -> Result<RequestedModels, CatalogError> {
        match &self.0 {
            Some(name) => Ok(RequestedModels::One(name.clone())),
            None => Ok(RequestedModels::None),
        }
    }
}

pub(super) struct Authorizer {
    pub(super) deny: Option<Failure>,
    pub(super) log: Log,
}

#[async_trait]
impl KeyModelAuthorizer for Authorizer {
    async fn authorize(
        &self,
        model: &RequestedModels,
        _token: &UserAPIKeyAuth,
    ) -> Result<(), EntityModelAccessError> {
        let name = requested_name(model);
        record(&self.log, format!("authorize:{name}"));
        match &self.deny {
            Some(failure) => {
                if failure.model != name {
                    return Ok(());
                }
                // ast-grep-ignore: no-long-names
                let denial = ModelAccessDeniedProxyException::new(
                    format!("model {name} not allowed"),
                    String::new(),
                    failure.error_type.clone(),
                    failure.param.clone(),
                    exception_code(&failure.code),
                );
                Err(EntityModelAccessError::Denied(Box::new(denial)))
            }
            None => Ok(()),
        }
    }
}

pub(super) struct Probe {
    pub(super) error: Option<Failure>,
    pub(super) log: Log,
}

#[async_trait]
impl FallbackRouteProbe for Probe {
    async fn probe(&self, model: &str) -> Result<(), ProbeDenial> {
        record(&self.log, format!("probe:{model}"));
        match &self.error {
            Some(failure) => {
                if failure.model != model {
                    return Ok(());
                }
                Err(ProbeDenial(Box::new(proxy_exception(failure))))
            }
            None => Ok(()),
        }
    }
}

pub(super) struct Rows {
    pub(super) row: Option<LiteLLMEndUserTable>,
    pub(super) default_budget: Option<LiteLLMBudgetTable>,
    pub(super) end_user_error: Option<FailureKind>,
    pub(super) default_error: Option<FailureKind>,
    pub(super) log: Log,
}

#[async_trait]
impl EndUserSource for Rows {
    async fn end_user_object(
        &self,
        request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EnrichmentError> {
        record(
            &self.log,
            format!(
                "end_user:{}:{}:{}",
                request.end_user_id.unwrap_or("-"),
                request.key_end_user_budget_id.unwrap_or("-"),
                request
                    .token_end_user_max_budget
                    .map_or_else(|| "-".to_owned(), |amount| amount.normalize().to_string()),
            ),
        );
        match self.end_user_error {
            Some(FailureKind::Budget) => Err(budget_error()),
            Some(FailureKind::Other) => Err(other_error()),
            None => Ok(self.row.clone()),
        }
    }

    async fn default_budget(
        &self,
        key_end_user_budget_id: Option<&str>,
    ) -> Result<Option<LiteLLMBudgetTable>, EnrichmentError> {
        record(
            &self.log,
            format!("default_budget:{}", key_end_user_budget_id.unwrap_or("-")),
        );
        match self.default_error {
            Some(FailureKind::Budget) => Err(budget_error()),
            Some(FailureKind::Other) => Err(other_error()),
            None => Ok(self.default_budget.clone()),
        }
    }
}

fn requested_name(model: &RequestedModels) -> String {
    match model {
        RequestedModels::None => String::new(),
        RequestedModels::One(name) => name.clone(),
        RequestedModels::Many(names) => names.join(","),
    }
}

fn exception_code(code: &str) -> ExceptionCode {
    match code.parse::<i64>() {
        Ok(status) => ExceptionCode::Status(status),
        Err(_) => ExceptionCode::Text(code.to_owned()),
    }
}

fn proxy_exception(failure: &Failure) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: format!("model {} is unavailable", failure.model),
        error_type: failure.error_type.clone(),
        param: failure.param.clone(),
        code: exception_code(&failure.code),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

fn budget_error() -> EnrichmentError {
    EnrichmentError::BudgetExceeded {
        details: Box::new(BudgetExceededDetails {
            current_cost: Decimal::ZERO,
            max_budget: Decimal::ONE,
            message: Some("Budget has been exceeded!".to_owned()),
            provider: String::new(),
            entity_type: None,
            entity_id: None,
            status_code: 422,
        }),
    }
}

fn other_error() -> EnrichmentError {
    EnrichmentError::Other {
        message: "the end-user read failed".to_owned(),
    }
}
