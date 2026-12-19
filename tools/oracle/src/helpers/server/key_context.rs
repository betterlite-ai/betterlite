use std::collections::BTreeMap;
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_errors::conversion::{budget_details_exception, other_message_exception};
use betterlite_auth::key_context::assemble::{AssembleInput, assemble};
use betterlite_auth::key_context::end_user::{EndUserEnrichment, lookup_end_user_and_budget};
use betterlite_auth::key_context::model_access::{ModelAccess, enforce_model_access};
use betterlite_auth::key_context::view::{TokenView, token_view};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::request_body_safety::DEFAULT_MAX_FALLBACKS;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::auth::key_context::errors::model_exception;
use chrono::DateTime;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;

#[path = "key_context/fixtures/doubles.rs"]
mod doubles;

use doubles::{Authorizer, Clock, Names, Primary, Probe, Rows, Sink};

const DEFAULT_ROUTE: &str = "/v1/chat/completions";
const DEFAULT_START: &str = "2026-01-01T00:00:00+00:00";
const ORACLE_KEY: &str = "sk-oracle";

type Log = Arc<Mutex<Vec<String>>>;

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    checks: Vec<Check>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Check {
    scenario: String,
    function: Function,
    #[serde(default)]
    route: Option<String>,
    #[serde(default)]
    role: Option<UserRole>,
    #[serde(default)]
    token: BTreeMap<String, JsonData>,
    #[serde(default)]
    user: Option<LiteLLMUserTable>,
    #[serde(default)]
    end_user_row: Option<LiteLLMEndUserTable>,
    #[serde(default)]
    default_budget: Option<LiteLLMBudgetTable>,
    #[serde(default)]
    end_user_error: Option<FailureKind>,
    #[serde(default)]
    default_error: Option<FailureKind>,
    #[serde(default)]
    max_end_user_budget_id: Option<String>,
    #[serde(default)]
    body: Option<JsonObject>,
    #[serde(default)]
    primary: Option<String>,
    #[serde(default)]
    deny: Option<Failure>,
    #[serde(default)]
    probe_error: Option<Failure>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Function {
    Assemble,
    EndUser,
    Model,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FailureKind {
    Budget,
    Other,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Failure {
    model: String,
    #[serde(rename = "type")]
    error_type: String,
    #[serde(default)]
    param: Option<String>,
    code: String,
}

#[derive(Serialize)]
struct CheckView {
    scenario: String,
    calls: Vec<String>,
    token: Option<TokenView>,
    end_user_present: Option<bool>,
    body_model: Option<String>,
    error: Option<FailureView>,
}

#[derive(Serialize)]
struct FailureView {
    #[serde(rename = "type")]
    error_type: String,
    param: Option<String>,
    code: String,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let mut views = Vec::with_capacity(input.checks.len());
        for check in &input.checks {
            views.push(runtime.block_on(answer(check))?);
        }
        serde_json::to_value(views).or_value_error()
    }
}

async fn answer(check: &Check) -> Result<CheckView, Box<HelperError>> {
    let log = Log::default();
    let start_time = DateTime::parse_from_rfc3339(DEFAULT_START).or_value_error()?;
    let api_key = SecretString::from(ORACLE_KEY);
    let mut token = match assemble(
        AssembleInput {
            user: check.user.as_ref(),
            api_key: &api_key,
            parent_otel_span: None,
            valid_token_dict: check.token.clone(),
            route: check.route.as_deref().unwrap_or(DEFAULT_ROUTE),
            start_time,
            explicit_role: check.role,
        },
        &Clock(start_time),
        &Sink(Arc::clone(&log)),
    ) {
        Ok(token) => token,
        Err(error) => {
            return Ok(failure(
                check,
                &log,
                other_message_exception(&error.to_string()),
            ));
        }
    };
    Ok(match check.function {
        Function::Assemble => success(check, &log, Some(token_view(&token)), None, None),
        Function::EndUser => end_user(check, &log, &mut token).await,
        Function::Model => model(check, &log, &token).await,
    })
}

async fn end_user(check: &Check, log: &Log, token: &mut UserAPIKeyAuth) -> CheckView {
    let source = Rows {
        row: check.end_user_row.clone(),
        default_budget: check.default_budget.clone(),
        end_user_error: check.end_user_error,
        default_error: check.default_error,
        log: Arc::clone(log),
    };
    let outcome = lookup_end_user_and_budget(EndUserEnrichment {
        token: &mut *token,
        source: &source,
        max_end_user_budget_id: check.max_end_user_budget_id.as_deref(),
    })
    .await;
    match outcome {
        Ok(found) => success(
            check,
            log,
            Some(token_view(token)),
            Some(found.is_some()),
            None,
        ),
        Err(exceeded) => failure(check, log, budget_details_exception(&exceeded.details)),
    }
}

async fn model(check: &Check, log: &Log, token: &UserAPIKeyAuth) -> CheckView {
    let mut request_data = check.body.clone().unwrap_or_default();
    let names = Names(Arc::clone(log));
    let models = Primary(check.primary.clone());
    let authorizer = Authorizer {
        deny: check.deny.clone(),
        log: Arc::clone(log),
    };
    let probe = Probe {
        error: check.probe_error.clone(),
        log: Arc::clone(log),
    };
    let outcome = enforce_model_access(ModelAccess {
        token,
        request_data: &mut request_data,
        max_fallbacks: DEFAULT_MAX_FALLBACKS,
        names: &names,
        models: &models,
        authorizer: &authorizer,
        probe: &probe,
    })
    .await;
    match outcome {
        Ok(()) => success(
            check,
            log,
            Some(token_view(token)),
            None,
            body_model(&request_data),
        ),
        Err(error) => failure(check, log, model_exception(&error)),
    }
}

fn success(
    check: &Check,
    log: &Log,
    token: Option<TokenView>,
    end_user_present: Option<bool>,
    body_model: Option<String>,
) -> CheckView {
    CheckView {
        scenario: check.scenario.clone(),
        calls: mem::take(&mut *log.lock().unwrap_or_else(PoisonError::into_inner)),
        token,
        end_user_present,
        body_model,
        error: None,
    }
}

fn failure(check: &Check, log: &Log, exception: ProxyException) -> CheckView {
    CheckView {
        scenario: check.scenario.clone(),
        calls: mem::take(&mut *log.lock().unwrap_or_else(PoisonError::into_inner)),
        token: None,
        end_user_present: None,
        body_model: None,
        error: Some(FailureView {
            error_type: exception.error_type,
            param: exception.param,
            code: exception.code,
        }),
    }
}

fn body_model(request_data: &JsonObject) -> Option<String> {
    match request_data.get("model") {
        Some(Json::Text(text)) => Some(text.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Object(_) | Json::List(_))
        | None => None,
    }
}

fn record(log: &Log, line: String) {
    log.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(line);
}
