use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::Expiry;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset};
use secrecy::SecretString;

use super::expiry::check_expiry;
use super::flags::{
    BUDGET_RESERVATION_DISABLED_INFO, CUSTOM_AUTH_COMMON_CHECKS_WARNING, CommonChecks, LogFlags,
    custom_auth_common_checks_warning,
};
use super::hook::{self, HookArguments, HookCaller, HookFailure, HookRequest, Raised};

mod post;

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

fn common(custom_auth_configured: bool, run_common_checks: bool) -> CommonChecks {
    CommonChecks {
        custom_auth_configured,
        run_common_checks,
    }
}

fn wire(failure: &AuthFailure) -> ProxyException {
    as_proxy_exception(failure).exception().clone()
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
    let proxy = Raised::Proxy(ProxyExceptionInit {
        message: "custom denied".to_owned(),
        error_type: "custom_error".to_owned(),
        param: Some("key".to_owned()),
        code: ExceptionCode::Text("403".to_owned()),
        headers: BTreeMap::new(),
        openai_code: Some("custom_code".to_owned()),
        provider_specific_fields: BTreeMap::new(),
    });
    let exception = wire(&authenticate_failure(HookFailure::Raised(proxy)).await);
    assert_eq!(exception.message, "custom denied");
    assert_eq!(exception.error_type, "custom_error");
    assert_eq!(exception.code, "403");
    assert_eq!(exception.param.as_deref(), Some("key"));
    assert_eq!(exception.openai_code.as_deref(), Some("custom_code"));

    let without_code = Raised::Proxy(ProxyExceptionInit {
        message: "no code".to_owned(),
        error_type: "custom_error".to_owned(),
        param: None,
        code: ExceptionCode::Absent,
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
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
        custom_auth_common_checks_warning(common(true, false)),
        Some(CUSTOM_AUTH_COMMON_CHECKS_WARNING)
    );
    assert_eq!(custom_auth_common_checks_warning(common(true, true)), None);
    assert_eq!(
        custom_auth_common_checks_warning(common(false, false)),
        None
    );
    assert_eq!(custom_auth_common_checks_warning(common(false, true)), None);
    assert!(CUSTOM_AUTH_COMMON_CHECKS_WARNING.contains("custom_auth_run_common_checks"));
    assert!(
        CUSTOM_AUTH_COMMON_CHECKS_WARNING
            .contains("https://docs.litellm.ai/docs/proxy/custom_auth")
    );

    let flags = LogFlags::default();
    assert_eq!(
        flags.warn_once_if_custom_auth_skips_common_checks(common(true, false)),
        Some(CUSTOM_AUTH_COMMON_CHECKS_WARNING)
    );
    assert_eq!(
        flags.warn_once_if_custom_auth_skips_common_checks(common(true, false)),
        None
    );
    assert_eq!(
        flags.warn_once_if_custom_auth_skips_common_checks(common(true, true)),
        None
    );
}

#[test]
fn no_warning_does_not_set_flag() {
    let flags = LogFlags::default();
    assert_eq!(
        flags.warn_once_if_custom_auth_skips_common_checks(common(false, false)),
        None
    );
    assert_eq!(
        flags.warn_once_if_custom_auth_skips_common_checks(common(true, true)),
        None
    );
    assert_eq!(
        flags.warn_once_if_custom_auth_skips_common_checks(common(true, false)),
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
