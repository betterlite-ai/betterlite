use super::blocked_create_body_and_stream::Block;
use crate::api::responses_routes::blocked::{
    CreateGuardrail as _, FailureDispatch as _, FailureReporter,
};
use crate::management_effects::wrapper::default_management_auth;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_openai::openai_base_config::Object;
use betterlite_server_guardrails::{
    failure_hook::{
        alerts::ProxyAlerts,
        hook::FailureHook,
        ports::{
            BudgetAlertKind, CallInfo, Clock, DeploymentCatalog, FailureLogging, FailureService,
            FailureTokenCounter, ListedDeployment, LoggingFactory, RouteCallTypes, ServiceLogging,
            SlackAlert, SlackAlerting, TokenCountError, UsageCache,
        },
    },
    guardrails::callback_caps::{
        errors::ProxyHookError,
        traits::{FailureReply, GuardrailCallback, HookOverrides, ProxyCallback},
    },
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio_util::task::TaskTracker;

// ModifyResponse needs no proxy-only logging, and this fixture installs no alert sinks.
struct Unused;
impl LoggingFactory for Unused {
    fn create_logging(
        &self,
        _: &str,
        _: &str,
        _: &Object,
    ) -> Result<Arc<dyn FailureLogging>, LoggingStateError> {
        Err(LoggingStateError::FieldType {
            field: "ModifyResponse needs no proxy-only logging",
        })
    }
}
impl DeploymentCatalog for Unused {
    fn get_model_list(&self, _: &str, _: Option<&str>) -> Vec<ListedDeployment> {
        panic!("unexpected catalog")
    }
}
impl RouteCallTypes for Unused {
    fn call_types_for(&self, _: &str) -> Option<Vec<CallType>> {
        panic!("unexpected route lookup")
    }
}
impl Clock for Unused {
    fn now(&self) -> chrono::DateTime<chrono::FixedOffset> {
        panic!("unexpected alert clock")
    }
}
#[async_trait]
impl FailureTokenCounter for Unused {
    async fn count_text(&self, _: &str, _: &str) -> Result<i64, TokenCountError> {
        panic!("unexpected counting")
    }
    async fn count_messages(&self, _: &str, _: &[JsonValue]) -> Result<i64, TokenCountError> {
        panic!("unexpected counting")
    }
}
#[async_trait]
impl UsageCache for Unused {
    async fn set_local(&self, _: &str, _: &str, _: Duration) {
        panic!("unexpected alert status")
    }
}
#[async_trait]
impl ServiceLogging for Unused {
    async fn async_service_failure_hook(&self, _: FailureService, _: Duration, _: &str, _: &str) {
        panic!("unexpected service failure")
    }
}
#[async_trait]
impl SlackAlerting for Unused {
    fn alerting_configured(&self) -> bool {
        panic!("unexpected Slack")
    }
    async fn failed_tracking_alert(&self, _: &str, _: &str) {
        panic!("unexpected Slack")
    }
    async fn budget_alerts(&self, _: BudgetAlertKind, _: &CallInfo) {
        panic!("unexpected Slack")
    }
    async fn send_alert(&self, _: SlackAlert<'_>) {
        panic!("unexpected Slack")
    }
    async fn response_taking_too_long(&self, _: Option<Object>) {
        panic!("unexpected Slack")
    }
}
struct Callback {
    calls: AtomicUsize,
    reject: bool,
}
#[async_trait]
impl ProxyCallback for Callback {
    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }
    fn class_name(&self) -> &'static str {
        "B080Failure"
    }
    fn is_base_logger(&self) -> bool {
        false
    }
    fn enforces_request_content(&self) -> bool {
        false
    }
    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }
    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }
    async fn post_call_failure(
        &self,
        data: &mut Object,
        error: &ProxyHookError,
        _: &UserAPIKeyAuth,
        _: Option<&str>,
    ) -> Result<FailureReply, ProxyHookError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(
            data.get("from_exception").and_then(JsonValue::as_str),
            Some("yes")
        );
        let ProxyHookError::ModifyResponse(modified) = error else {
            panic!("lost ModifyResponse exception")
        };
        assert_eq!(modified.message, "blocked");
        assert_eq!(modified.model, "gpt-4o");
        assert!(modified.original_response.is_some());
        if self.reject {
            Err(ProxyHookError::Http {
                status: 429,
                detail: String::from("callback rejected"),
            })
        } else {
            Ok(FailureReply::Original)
        }
    }
}

#[rstest::rstest]
#[case::original(false)]
#[case::replacement(true)]
#[tokio::test]
async fn failure_reporter_calls_b8399_once(#[case] reject: bool) {
    let callback = Arc::new(Callback {
        calls: AtomicUsize::new(0),
        reject,
    });
    let reporter = failure_reporter(Arc::clone(&callback));
    let error = Block.check(&Object::new()).await.unwrap_err();
    let result = reporter
        .report(&error, &default_management_auth(None).unwrap())
        .await;
    match result {
        Ok(()) if !reject => {}
        Ok(()) => panic!("a rejected callback must fail the report"),
        Err(failure) if reject => {
            assert_eq!(failure.status, 429);
            assert_eq!(failure.message, "callback rejected");
        }
        Err(failure) => panic!("{}", failure.message),
    }
    assert_eq!(callback.calls.load(Ordering::SeqCst), 1);
}

fn failure_reporter(callback: Arc<Callback>) -> FailureReporter {
    let alerts = ProxyAlerts {
        alerting: None,
        alert_types: Vec::new(),
        alerting_threshold: Duration::ZERO,
        proxy_base_url: None,
        usage_cache: Arc::new(Unused),
        slack: Arc::new(Unused),
        email: None,
        service_logging: Arc::new(Unused),
        sentry: None,
        redactor: None,
        clock: Arc::new(Unused),
        tasks: TaskTracker::new(),
    };
    FailureReporter {
        hook: Arc::new(FailureHook {
            alerts: Arc::new(alerts),
            logging_factory: Arc::new(Unused),
            token_counter: Arc::new(Unused),
            deployments: Arc::new(Unused),
            route_call_types: Arc::new(Unused),
            new_call_id: Arc::new(|| String::from("failure-a")),
            log_client_error_tracebacks: false,
        }),
        callbacks: vec![callback],
    }
}
