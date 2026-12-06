use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_end_users::object::EndUserRequest;
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::auth_key_validation::ports::{
    EndUserModelBudgetLimiter, KeyAccessEnforcer, KeyBudgetFallback, ProjectSnapshot,
    ProjectSource, RequestModels, ZeroCostProbe,
};
use betterlite_auth::auth_model_budgets::limits::UserModelBudgetLimiter;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::key_context::end_user::{EndUserSource, EnrichmentError};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::key::Expiry;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::BudgetExceededDetails;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset};
use rust_decimal::Decimal;
use secrecy::SecretString;

use super::expiry::check_expiry;
use super::flags::{
    BUDGET_RESERVATION_DISABLED_INFO, CUSTOM_AUTH_COMMON_CHECKS_WARNING, LogFlags,
    custom_auth_common_checks_warning,
};
use super::hook::{self, HookArguments, HookCaller, HookFailure, HookRequest, Raised};
use super::post::{
    EndUserBudgetCheck, PostChecks, PostPorts, UserModelBudgetLookup, run_post_custom_checks,
};
use super::token::PostToken;

const CHAT_ROUTE: &str = "/v1/chat/completions";
const DEADLINE_SECONDS: u64 = 30;

type SharedLog = Arc<Mutex<Vec<String>>>;

fn shared() -> SharedLog {
    Arc::new(Mutex::new(Vec::new()))
}

fn record(log: &SharedLog, entry: String) {
    log.lock().unwrap().push(entry);
}

fn seen(log: &SharedLog) -> Vec<String> {
    log.lock().unwrap().clone()
}

fn at(text: &str) -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339(text).unwrap()
}

fn now() -> DateTime<FixedOffset> {
    at("2026-06-01T12:00:00+00:00")
}

fn key(text: &str) -> SecretString {
    SecretString::from(text.to_owned())
}

fn token(fields: &str) -> UserAPIKeyAuth {
    let parsed: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(parsed)).unwrap()
}

fn checks(run_common_checks: bool) -> PostChecks<'static> {
    PostChecks {
        run_common_checks,
        has_router: true,
        minimum_custom_key_length: 16,
        max_end_user_budget_id: None,
        now: now(),
    }
}

fn wire(failure: &AuthFailure) -> ProxyException {
    as_proxy_exception(failure).exception().clone()
}

fn exceeded_details(status_code: u16) -> BudgetExceededDetails {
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

fn budget_failure(status_code: u16) -> AuthFailure {
    AuthFailure::BudgetExceeded {
        message: "budget reached".to_owned(),
        status_code: Some(status_code),
        llm_provider: String::new(),
    }
}

fn end_user_row() -> LiteLLMEndUserTable {
    serde_json::from_str(
        r#"{"user_id":"eu-1","blocked":false,"spend":2.0,"litellm_budget_table":{"max_budget":10.0}}"#,
    )
    .unwrap()
}

fn model_budget(entries: &[(&str, i64)]) -> BTreeMap<String, JsonData> {
    entries
        .iter()
        .map(|(name, limit)| {
            (
                (*name).to_owned(),
                JsonData::Number(serde_json::Number::from(*limit)),
            )
        })
        .collect()
}

struct Rig {
    log: SharedLog,
    end_users: ScriptedEndUsers,
    end_user_budget: ScriptedEndUserBudget,
    access: ScriptedAccess,
    models: ScriptedModels,
    zero: ScriptedZeroCost,
    key_budget: ScriptedKeyBudget,
    user_budget: ScriptedUserBudget,
    user_model: ScriptedUserModelBudget,
    end_user_model: ScriptedEndUserModelBudget,
    projects: ScriptedProjects,
}

impl Rig {
    fn new() -> Self {
        let log = shared();
        Self {
            end_users: ScriptedEndUsers {
                log: Arc::clone(&log),
                row: None,
                fault: None,
            },
            end_user_budget: ScriptedEndUserBudget {
                log: Arc::clone(&log),
                failure: None,
            },
            access: ScriptedAccess {
                log: Arc::clone(&log),
                failure: None,
            },
            models: ScriptedModels {
                log: Arc::clone(&log),
                replies: Mutex::new(VecDeque::new()),
            },
            zero: ScriptedZeroCost {
                log: Arc::clone(&log),
                zero: false,
            },
            key_budget: ScriptedKeyBudget {
                log: Arc::clone(&log),
                failure: None,
            },
            user_budget: ScriptedUserBudget {
                log: Arc::clone(&log),
                answer: None,
            },
            user_model: ScriptedUserModelBudget {
                log: Arc::clone(&log),
                failure: None,
            },
            end_user_model: ScriptedEndUserModelBudget {
                log: Arc::clone(&log),
                failure: None,
            },
            projects: ScriptedProjects {
                log: Arc::clone(&log),
                row: None,
            },
            log,
        }
    }

    fn ports(&self) -> PostPorts<'_> {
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

    fn reply(&self, model: Option<&str>) {
        self.models
            .replies
            .lock()
            .unwrap()
            .push_back(model.map(|name| RequestedModels::One(name.to_owned())));
    }
}

enum LookupFault {
    Budget,
    Other,
}

struct ScriptedEndUsers {
    log: SharedLog,
    row: Option<LiteLLMEndUserTable>,
    fault: Option<LookupFault>,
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

struct ScriptedEndUserBudget {
    log: SharedLog,
    failure: Option<AuthFailure>,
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

struct ScriptedAccess {
    log: SharedLog,
    failure: Option<AuthFailure>,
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

impl RequestModels for ScriptedModels {
    fn model(
        &self,
        _request_data: &JsonObject,
        _route: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<RequestedModels>, Box<AuthFailure>> {
        record(&self.log, "model".to_owned());
        Ok(self.replies.lock().unwrap().pop_front().flatten())
    }
}

struct ScriptedZeroCost {
    log: SharedLog,
    zero: bool,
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
        self.failure.clone().map_or(Ok(()), Err)
    }
}

struct ScriptedUserBudget {
    log: SharedLog,
    answer: Option<BTreeMap<String, JsonData>>,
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

#[async_trait]
impl UserModelBudgetLimiter for ScriptedUserModelBudget {
    async fn is_user_within_model_budget(
        &self,
        user_id: &str,
        _user_model_max_budget: &BTreeMap<String, JsonData>,
        model: &str,
    ) -> Result<bool, ErrorClass> {
        record(&self.log, format!("user_model:{user_id}:{model}"));
        match &self.failure {
            Some(error) => Err(error.clone()),
            None => Ok(true),
        }
    }
}

struct ScriptedEndUserModelBudget {
    log: SharedLog,
    failure: Option<ErrorClass>,
}

#[async_trait]
impl EndUserModelBudgetLimiter for ScriptedEndUserModelBudget {
    async fn is_end_user_within_model_budget(
        &self,
        end_user_id: &str,
        _end_user_model_max_budget: &BTreeMap<String, JsonData>,
        model: &str,
    ) -> Result<bool, ErrorClass> {
        record(&self.log, format!("end_user_model:{end_user_id}:{model}"));
        match &self.failure {
            Some(error) => Err(error.clone()),
            None => Ok(true),
        }
    }
}

struct ScriptedProjects {
    log: SharedLog,
    row: Option<(Option<Payload>, Option<String>)>,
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

struct ScriptedHook {
    log: SharedLog,
    result: Result<JsonData, HookFailure>,
    deadlines: Arc<Mutex<Vec<Duration>>>,
}

impl ScriptedHook {
    fn answering(answer: JsonData) -> Self {
        Self {
            log: shared(),
            result: Ok(answer),
            deadlines: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn failing(failure: HookFailure) -> Self {
        Self {
            log: shared(),
            result: Err(failure),
            deadlines: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn deadlines(&self) -> Vec<Duration> {
        self.deadlines.lock().unwrap().clone()
    }
}

#[async_trait]
impl HookCaller for ScriptedHook {
    async fn call(
        &self,
        deadline: Duration,
        kwargs: HookArguments,
    ) -> Result<JsonData, HookFailure> {
        self.deadlines.lock().unwrap().push(deadline);
        let encoded = serde_json::to_string(&JsonData::Object(kwargs)).unwrap();
        record(&self.log, encoded);
        self.result.clone()
    }
}

async fn authenticate_failure(failure: HookFailure) -> AuthFailure {
    let caller = ScriptedHook::failing(failure);
    let headers = BTreeMap::new();
    let body = JsonObject::new();
    let request = HookRequest {
        headers: &headers,
        route: CHAT_ROUTE,
        body: &body,
        api_key: None,
    };
    hook::authenticate(&caller, &request).await.unwrap_err()
}

#[tokio::test]
async fn structured_hook_result_and_string401() {
    let log = shared();
    let caller = ScriptedHook {
        log: Arc::clone(&log),
        result: Ok(JsonData::Object(BTreeMap::from([(
            "user_id".to_owned(),
            JsonData::String("u1".to_owned()),
        )]))),
        deadlines: Arc::new(Mutex::new(Vec::new())),
    };
    let headers = BTreeMap::from([("x-api-key".to_owned(), "secret".to_owned())]);
    let body = JsonObject::new();
    let api_key = key("sk-request");
    let request = HookRequest {
        headers: &headers,
        route: CHAT_ROUTE,
        body: &body,
        api_key: Some(&api_key),
    };
    let answer = hook::authenticate(&caller, &request).await.unwrap();
    assert_eq!(
        answer,
        JsonData::Object(BTreeMap::from([(
            "user_id".to_owned(),
            JsonData::String("u1".to_owned()),
        )]))
    );
    let calls = seen(&log);
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0],
        r#"{"api_key":"sk-request","request":{"body":{},"headers":{"x-api-key":"secret"},"route":"/v1/chat/completions"}}"#
    );
    assert_eq!(
        caller.deadlines(),
        vec![Duration::from_secs(DEADLINE_SECONDS)]
    );

    let string = ScriptedHook::answering(JsonData::String("sk-string".to_owned()));
    let failure = hook::authenticate(&string, &request).await.unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param.as_deref(), Some("None"));
    assert_eq!(exception.code, "401");
    assert_eq!(
        exception.message,
        "Authentication Error, the custom auth hook must return a UserAPIKeyAuth object"
    );
}

#[tokio::test]
async fn hook_exception_causes() {
    let proxy = Raised::Proxy {
        message: "custom denied".to_owned(),
        error_type: "custom_error".to_owned(),
        param: Some("key".to_owned()),
        code: Some("403".to_owned()),
        headers: BTreeMap::new(),
        openai_code: Some("custom_code".to_owned()),
    };
    let exception = wire(&authenticate_failure(HookFailure::Raised(proxy)).await);
    assert_eq!(exception.message, "custom denied");
    assert_eq!(exception.error_type, "custom_error");
    assert_eq!(exception.code, "403");
    assert_eq!(exception.param.as_deref(), Some("key"));
    assert_eq!(exception.openai_code.as_deref(), Some("custom_code"));

    let without_code = Raised::Proxy {
        message: "no code".to_owned(),
        error_type: "custom_error".to_owned(),
        param: None,
        code: None,
        headers: BTreeMap::new(),
        openai_code: None,
    };
    let exception = wire(&authenticate_failure(HookFailure::Raised(without_code)).await);
    assert_eq!(exception.code, "None");
    assert_eq!(exception.param, None);

    let budget = Raised::Budget {
        message: "over budget".to_owned(),
        status_code: Some(422),
    };
    let exception = wire(&authenticate_failure(HookFailure::Raised(budget)).await);
    assert_eq!(exception.error_type, "budget_exceeded");
    assert_eq!(exception.code, "422");
    assert_eq!(exception.message, "over budget");

    let budget_without_status = Raised::Budget {
        message: "over budget".to_owned(),
        status_code: None,
    };
    let exception = wire(&authenticate_failure(HookFailure::Raised(budget_without_status)).await);
    assert_eq!(exception.code, "429");

    let http = Raised::Http {
        detail: "not allowed".to_owned(),
        param: None,
        status_code: Some(403),
    };
    let exception = wire(&authenticate_failure(HookFailure::Raised(http)).await);
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.code, "403");
    assert_eq!(exception.param.as_deref(), Some("None"));
    assert_eq!(exception.message, "not allowed");

    let http_without_status = Raised::Http {
        detail: "not allowed".to_owned(),
        param: Some("token".to_owned()),
        status_code: None,
    };
    let exception = wire(&authenticate_failure(HookFailure::Raised(http_without_status)).await);
    assert_eq!(exception.code, "401");
    assert_eq!(exception.param.as_deref(), Some("token"));

    let other = Raised::Other {
        message: "bad principal".to_owned(),
        param: Some("token".to_owned()),
    };
    let exception = wire(&authenticate_failure(HookFailure::Raised(other)).await);
    assert_eq!(exception.code, "401");
    assert_eq!(exception.message, "Authentication Error, bad principal");
    assert_eq!(exception.param.as_deref(), Some("token"));

    let transport = HookFailure::Transport {
        message: "callable crashed".to_owned(),
    };
    let exception = wire(&authenticate_failure(transport).await);
    assert_eq!(exception.code, "401");
    assert_eq!(exception.message, "Authentication Error, callable crashed");
}

#[test]
fn hook_absent_not_example() {
    use betterlite_config::loader::ConfigLoader;

    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  custom_auth_run_common_checks: true")
    .unwrap();
    assert_eq!(config.sections.custom_auth.callable, None);
    assert!(config.sections.custom_auth.run_common_checks);
    let example = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  custom_auth: custom_auth_example.user_api_key_auth")
    .unwrap();
    assert_eq!(
        example.sections.custom_auth.callable.as_deref(),
        Some("custom_auth_example.user_api_key_auth")
    );
}

#[test]
fn warning_conditions_exact_message_and_once_flag() {
    assert_eq!(
        custom_auth_common_checks_warning(true, false),
        Some(CUSTOM_AUTH_COMMON_CHECKS_WARNING)
    );
    assert_eq!(custom_auth_common_checks_warning(true, true), None);
    assert_eq!(custom_auth_common_checks_warning(false, false), None);
    assert_eq!(custom_auth_common_checks_warning(false, true), None);
    assert!(CUSTOM_AUTH_COMMON_CHECKS_WARNING.contains("custom_auth_run_common_checks"));
    assert!(
        CUSTOM_AUTH_COMMON_CHECKS_WARNING
            .contains("https://docs.litellm.ai/docs/proxy/custom_auth")
    );

    let flags = LogFlags::default();
    assert_eq!(
        flags.warn_once_if_custom_auth_skips_common_checks(true, false),
        Some(CUSTOM_AUTH_COMMON_CHECKS_WARNING)
    );
    assert_eq!(
        flags.warn_once_if_custom_auth_skips_common_checks(true, false),
        None
    );
    assert_eq!(
        flags.warn_once_if_custom_auth_skips_common_checks(true, true),
        None
    );
}

#[test]
fn no_warning_does_not_set_flag() {
    let flags = LogFlags::default();
    assert_eq!(
        flags.warn_once_if_custom_auth_skips_common_checks(false, false),
        None
    );
    assert_eq!(
        flags.warn_once_if_custom_auth_skips_common_checks(true, true),
        None
    );
    assert_eq!(
        flags.warn_once_if_custom_auth_skips_common_checks(true, false),
        Some(CUSTOM_AUTH_COMMON_CHECKS_WARNING)
    );
}

#[test]
fn reservation_info_disabled_and_once() {
    let flags = LogFlags::default();
    assert_eq!(flags.log_once_if_budget_reservation_disabled(false), None);
    assert_eq!(
        flags.log_once_if_budget_reservation_disabled(true),
        Some(BUDGET_RESERVATION_DISABLED_INFO)
    );
    assert_eq!(flags.log_once_if_budget_reservation_disabled(true), None);
    assert!(BUDGET_RESERVATION_DISABLED_INFO.contains("disable_budget_reservation is enabled"));
    assert!(BUDGET_RESERVATION_DISABLED_INFO.contains("disable_budget_reservation to False"));
}

#[tokio::test]
async fn post_and_common_flags_four_combinations() {
    for (post_enabled, run_common_checks) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let rig = Rig::new();
        let mut data = JsonObject::new();
        let token = token(r#"{"api_key":"sk-test-key-1234567890","user_id":"u1"}"#);
        let outcome = if post_enabled {
            run_post_custom_checks(
                token,
                &mut data,
                CHAT_ROUTE,
                &checks(run_common_checks),
                &rig.ports(),
            )
            .await
        } else {
            Ok(token)
        };
        outcome.unwrap();
        let logs = seen(&rig.log);
        let access_called = logs.iter().any(|entry| entry.starts_with("access:"));
        assert_eq!(
            access_called,
            post_enabled && run_common_checks,
            "post={post_enabled} common={run_common_checks} logs={logs:?}"
        );
        let post_called = logs.iter().any(|entry| entry.starts_with("user_budget:"));
        assert_eq!(post_called, post_enabled);
    }
}

#[tokio::test]
async fn end_user_hard_before_expiry_even_zero_cost() {
    let mut rig = Rig::new();
    rig.end_users.row = Some(end_user_row());
    rig.end_user_budget.failure = Some(budget_failure(422));
    rig.zero.zero = true;
    rig.reply(Some("gpt-4"));
    let token = token(
        r#"{"api_key":"sk-test-key-1234567890","end_user_id":"eu-1","expires":"2020-01-01T00:00:00+00:00"}"#,
    );
    let failure = run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.error_type, "budget_exceeded");
    assert_eq!(exception.code, "422");
    assert_eq!(
        seen(&rig.log),
        vec![
            "end_user:eu-1".to_owned(),
            "end_user_budget:eu-1:/v1/chat/completions".to_owned()
        ]
    );

    let mut budget_lookup = Rig::new();
    budget_lookup.end_users.fault = Some(LookupFault::Budget);
    let token = token(r#"{"api_key":"sk-test-key-1234567890","end_user_id":"eu-1"}"#);
    let failure = run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &budget_lookup.ports(),
    )
    .await
    .unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.error_type, "budget_exceeded");
    assert_eq!(exception.code, "422");

    let mut other_lookup = Rig::new();
    other_lookup.end_users.fault = Some(LookupFault::Other);
    other_lookup.reply(Some("gpt-4"));
    let token = token(r#"{"api_key":"sk-test-key-1234567890","end_user_id":"eu-1"}"#);
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &other_lookup.ports(),
    )
    .await
    .unwrap();
    assert!(
        seen(&other_lookup.log)
            .iter()
            .any(|entry| entry == "user_budget:none")
    );
}

#[test]
fn expiry_iso_datetime_naive_equal_and_masked_or_empty_param() {
    let past = Expiry::DateTime(at("2026-05-01T00:00:00+00:00"));
    let long_key = key("sk-abcdefghijklmnopqrstuvwx");
    let failure = check_expiry(Some(&past), Some(&long_key), 16, now()).unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.error_type, "expired_key");
    assert_eq!(exception.code, "401");
    assert_eq!(exception.param.as_deref(), Some("sk-...uvwx"));
    assert_eq!(
        exception.message,
        "Authentication Error - Expired Key. Key Expiry time 2026-05-01 00:00:00+00:00 and current time 2026-06-01 12:00:00+00:00"
    );

    let offset = Expiry::Text("2026-05-01T00:00:00+05:30".to_owned());
    let failure = check_expiry(Some(&offset), None, 16, now()).unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.param.as_deref(), Some(""));
    assert_eq!(
        exception.message,
        "Authentication Error - Expired Key. Key Expiry time 2026-05-01 00:00:00+05:30 and current time 2026-06-01 12:00:00+00:00"
    );

    let naive = Expiry::Text("2026-05-01T00:00:00".to_owned());
    let failure = check_expiry(Some(&naive), None, 16, now()).unwrap_err();
    let exception = wire(&failure);
    assert_eq!(
        exception.message,
        "Authentication Error - Expired Key. Key Expiry time 2026-05-01 00:00:00+00:00 and current time 2026-06-01 12:00:00+00:00"
    );

    let equal = Expiry::Text("2026-06-01T12:00:00+00:00".to_owned());
    check_expiry(Some(&equal), None, 16, now()).unwrap();

    let invalid = Expiry::Text("not-a-date".to_owned());
    let failure = check_expiry(Some(&invalid), None, 16, now()).unwrap_err();
    let exception = wire(&failure);
    assert_eq!(
        exception.message,
        "Authentication Error, Invalid isoformat string: 'not-a-date'"
    );
}

#[tokio::test]
async fn common_flag_controls_access_only() {
    let common = Rig::new();
    let token = token(r#"{"api_key":"sk-test-key-1234567890","user_id":"u1"}"#);
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(true),
        &common.ports(),
    )
    .await
    .unwrap();
    assert!(
        seen(&common.log)
            .iter()
            .any(|entry| entry == "access:/v1/chat/completions")
    );

    let mut without = Rig::new();
    without.access.failure = Some(AuthFailure::Http {
        detail: "model not allowed".to_owned(),
        param: None,
        status_code: 403,
        invalid_virtual_key: false,
    });
    let token = token(r#"{"api_key":"sk-test-key-1234567890","user_id":"u1"}"#);
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &without.ports(),
    )
    .await
    .unwrap();
    assert!(
        !seen(&without.log)
            .iter()
            .any(|entry| entry.starts_with("access:"))
    );

    let mut failing = Rig::new();
    failing.access.failure = Some(AuthFailure::Http {
        detail: "model not allowed".to_owned(),
        param: None,
        status_code: 403,
        invalid_virtual_key: false,
    });
    let token = token(r#"{"api_key":"sk-test-key-1234567890","user_id":"u1"}"#);
    let failure = run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(true),
        &failing.ports(),
    )
    .await
    .unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.code, "403");
    assert_eq!(exception.message, "model not allowed");
}

#[tokio::test]
async fn key_model_budget_without_database() {
    let rig = Rig::new();
    rig.reply(Some("gpt-4"));
    let token = token(
        r#"{"api_key":"sk-test-key-1234567890","token":"sk-token-value","model_max_budget":{"gpt-4":5.0}}"#,
    );
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap();
    let logs = seen(&rig.log);
    assert!(
        logs.iter().any(|entry| entry == "key_budget:gpt-4"),
        "{logs:?}"
    );

    let without_token = Rig::new();
    without_token.reply(Some("gpt-4"));
    let token = token(r#"{"api_key":"sk-test-key-1234567890","model_max_budget":{"gpt-4":5.0}}"#);
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &without_token.ports(),
    )
    .await
    .unwrap();
    assert!(
        !seen(&without_token.log)
            .iter()
            .any(|entry| entry.starts_with("key_budget:"))
    );
}

#[tokio::test]
async fn fallback_recomputed_for_later_checks() {
    let rig = Rig::new();
    rig.reply(Some("cheap"));
    rig.reply(Some("expensive"));
    let token = token(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","token":"sk-token-value","model_max_budget":{"cheap":5.0}}"#,
    );
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap();
    assert_eq!(
        seen(&rig.log),
        vec![
            "model".to_owned(),
            "key_budget:cheap".to_owned(),
            "model".to_owned(),
            "user_budget:u1".to_owned(),
            "user_model:u1:expensive".to_owned(),
        ]
    );
}

#[tokio::test]
async fn free_model_still_attaches_user_budget() {
    let mut rig = Rig::new();
    rig.zero.zero = true;
    rig.reply(Some("free-model"));
    rig.user_budget.answer = Some(model_budget(&[("free-model", 2)]));
    let token = token(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","token":"sk-token-value","user_model_max_budget":{"free-model":1}}"#,
    );
    let checked = run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap();
    let logs = seen(&rig.log);
    assert!(
        logs.iter().any(|entry| entry == "user_budget:u1"),
        "{logs:?}"
    );
    assert!(!logs.iter().any(|entry| entry.starts_with("user_model:")));
    assert!(logs.iter().any(|entry| entry == "zero_cost"), "{logs:?}");
    let rebuilt = PostToken::new(&checked).unwrap();
    let attached = rebuilt.view().user_model_max_budget.as_ref().unwrap();
    assert_eq!(attached.0.len(), 1);
    assert_eq!(
        serde_json::to_string(attached.0.get("free-model").unwrap()).unwrap(),
        "2"
    );
}

#[tokio::test]
async fn failed_user_lookup_overwrites_custom_budget_null() {
    let rig = Rig::new();
    rig.reply(Some("gpt-4"));
    let token = token(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","token":"sk-token-value","user_model_max_budget":{"gpt-4":5}}"#,
    );
    let checked = run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap();
    assert!(seen(&rig.log).iter().any(|entry| entry == "user_budget:u1"));
    let rebuilt = PostToken::new(&checked).unwrap();
    assert_eq!(rebuilt.view().user_model_max_budget, None);
}

#[tokio::test]
async fn user_then_end_user_model_checks() {
    let rig = Rig::new();
    rig.reply(Some("gpt-4"));
    let token = token(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","end_user_id":"eu-1","token":"sk-token-value","end_user_model_max_budget":{"gpt-4":3}}"#,
    );
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap();
    assert_eq!(
        seen(&rig.log),
        vec![
            "end_user:eu-1".to_owned(),
            "model".to_owned(),
            "user_budget:u1".to_owned(),
            "user_model:u1:gpt-4".to_owned(),
            "end_user_model:eu-1:gpt-4".to_owned(),
        ]
    );

    let mut failing = Rig::new();
    failing.reply(Some("gpt-4"));
    failing.end_user_model.failure =
        Some(ErrorClass::BudgetExceeded(Box::new(exceeded_details(422))));
    let token = token(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","end_user_id":"eu-1","token":"sk-token-value","end_user_model_max_budget":{"gpt-4":3}}"#,
    );
    let failure = run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &failing.ports(),
    )
    .await
    .unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.error_type, "budget_exceeded");
    assert_eq!(exception.code, "422");
}

#[tokio::test]
async fn project_metadata_refresh_missing_row_unchanged() {
    let rig = Rig::new();
    let token = token(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","project_id":"p1","project_metadata":{"who":"keep"},"project_alias":"old"}"#,
    );
    let checked = run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap();
    assert!(seen(&rig.log).iter().any(|entry| entry == "project:p1"));
    let rebuilt = PostToken::new(&checked).unwrap();
    let kept = rebuilt.view().project_metadata.as_ref().unwrap();
    assert_eq!(
        kept.0.get("who"),
        Some(&JsonData::String("keep".to_owned()))
    );
    assert_eq!(rebuilt.view().project_alias.as_deref(), Some("old"));

    let mut found = Rig::new();
    found.projects.row = Some((
        Some(Payload(BTreeMap::from([(
            "team".to_owned(),
            JsonData::String("t1".to_owned()),
        )]))),
        Some("new".to_owned()),
    ));
    let token = token(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","project_id":"p1","project_metadata":{"who":"keep"},"project_alias":"old"}"#,
    );
    let checked = run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &found.ports(),
    )
    .await
    .unwrap();
    let rebuilt = PostToken::new(&checked).unwrap();
    let replaced = rebuilt.view().project_metadata.as_ref().unwrap();
    assert_eq!(
        replaced.0.get("team"),
        Some(&JsonData::String("t1".to_owned()))
    );
    assert_eq!(rebuilt.view().project_alias.as_deref(), Some("new"));
}

#[tokio::test]
async fn no_common_gate_or_reservation_here() {
    let rig = Rig::new();
    rig.reply(Some("gpt-4"));
    let token = token(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","token":"sk-token-value","model_max_budget":{"gpt-4":5.0}}"#,
    );
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap();
    assert_eq!(
        seen(&rig.log),
        vec![
            "model".to_owned(),
            "key_budget:gpt-4".to_owned(),
            "model".to_owned(),
            "user_budget:u1".to_owned(),
        ]
    );
}

#[tokio::test]
async fn native_python_auth_deadline_30_seconds_returns_504_timeout_error() {
    let caller = ScriptedHook::failing(HookFailure::TimedOut);
    let headers = BTreeMap::new();
    let body = JsonObject::new();
    let request = HookRequest {
        headers: &headers,
        route: CHAT_ROUTE,
        body: &body,
        api_key: None,
    };
    let failure = hook::authenticate(&caller, &request).await.unwrap_err();
    assert_eq!(
        caller.deadlines(),
        vec![Duration::from_secs(DEADLINE_SECONDS)]
    );
    let exception = wire(&failure);
    assert_eq!(exception.error_type, "timeout_error");
    assert_eq!(exception.code, "504");
    assert!(exception.message.contains("30 seconds"));
}
