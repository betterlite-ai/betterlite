#![cfg(test)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_error::error::details::ApiDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::fallback_attempts::hops::{
    FallbackAccessCheck, FallbackBudgetCheck, HopCheck,
};
use betterlite_router::fallback_observations::error_info::fallback_errors_from_headers;
use betterlite_router_ports::call_ports::fallbacks::GenericFallbacksAdapter;
use betterlite_router_ports::completion_ports::fallbacks::FallbacksAdapter;
use betterlite_router_ports::router_source::RouterSource;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::ports::FallbackRuns as _;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError, SyncAnswer, SyncAttempt,
};
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks as _};
use rstest::rstest;

use super::{
    CONTENT_FILTER_RESPONSE, FALLBACK_CONFIG, assembled, environment, hidden_model_id,
    object_fields, response_body, response_headers, stand_in, state_from,
};
use super::{Inputs, chat_request, fallback_state, install_router, json, model_of, proxy_seam};
use crate::state::ServerState;

struct Script {
    primary: u16,
    backup: u16,
    seen: Mutex<Vec<String>>,
}

impl Script {
    fn direct(&self, request: &RequestMap) -> Result<Box<Json>, RouterError> {
        self.answer(request).map(Box::new).map_err(|class| {
            let delay = if class.metadata().status_code == 429 {
                "7"
            } else {
                "19"
            };
            let mut error = RouterError::from(class);
            let headers = [(String::from("Retry-After"), delay.to_owned())];
            error.response_headers = Some(Box::new(headers.into_iter().collect()));
            error
        })
    }

    fn answer(&self, request: &RequestMap) -> Result<Json, ErrorClass> {
        let model = model_of(request);
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(model.clone());
        let status = match model.as_str() {
            "chat" => self.primary,
            "backup" => self.backup,
            "late" => 503_u16,
            "good" => return Ok(json(r#"{"model":"good"}"#)),
            other => return Err(plain_error(&format!("unexpected fallback model {other}"))),
        };
        let context = ErrorContext {
            message: String::from("upstream failed"),
            model: Some(model),
            provider: Some(String::from("openai")),
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        };
        Err(ErrorClass::Api(Box::new(ApiDetails { context, status })))
    }
}

#[async_trait]
impl AsyncAttempt for Script {
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        self.direct(&request).map(AsyncAnswer::Response)
    }
}

#[async_trait]
impl SyncAttempt for Script {
    async fn call(&self, request: RequestMap) -> Result<SyncAnswer, RouterError> {
        self.direct(&request).map(SyncAnswer::Response)
    }
}

#[async_trait]
impl GenericAttempt for Script {
    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        self.answer(&request)
            .map(GenericOutcome::Json)
            .map_err(GenericError::from)
    }
}

fn adapter(state: &Arc<ServerState>) -> FallbacksAdapter {
    assert!(install_router(state, false));
    let seam = proxy_seam(state).unwrap();
    let inputs = Inputs::load(state, &seam).unwrap();
    let source: Arc<dyn RouterSource> = seam.router;
    FallbacksAdapter {
        source,
        config: Arc::new(inputs.fallbacks_config(state, seam.config)),
    }
}

fn run(fallbacks: &str, include_errors: bool) -> Box<FallbackRun> {
    let mut request = chat_request();
    request.insert(String::from("max_fallbacks"), json("2"));
    request.insert(
        String::from("include_fallback_errors"),
        Json::Bool(include_errors),
    );
    Box::new(FallbackRun {
        request,
        fallbacks: json(fallbacks),
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: include_errors,
        caller: None,
    })
}

#[rstest]
#[case::asynchronous(false)]
#[case::synchronous(true)]
#[tokio::test]
async fn direct_fallbacks_keep_the_primary_status(#[case] blocking: bool) {
    let state = fallback_state();
    let adapter = adapter(&state);
    let script = Arc::new(Script {
        primary: 429_u16,
        backup: 503_u16,
        seen: Mutex::default(),
    });
    let request = run(r#"[{"chat":["backup"]}]"#, false);
    let error = if blocking {
        adapter
            .run_sync(request, Arc::<Script>::clone(&script))
            .await
            .err()
            .unwrap()
    } else {
        adapter
            .run(request, Arc::<Script>::clone(&script))
            .await
            .err()
            .unwrap()
    };
    assert_eq!(error.class.metadata().status_code, 429_u16);
    assert_eq!(
        error.response_headers.unwrap().get("retry-after"),
        Some("7")
    );
    assert_eq!(*script.seen.lock().unwrap(), ["chat", "backup"]);
}

#[tokio::test]
async fn successful_sibling_reports_the_failed_backup_status() {
    let state = fallback_state();
    let direct = adapter(&state);
    let generic = GenericFallbacksAdapter {
        source: direct.source,
        config: direct.config,
    };
    let script = Arc::new(Script {
        primary: 500_u16,
        backup: 429_u16,
        seen: Mutex::default(),
    });
    let request = run(r#"[{"chat":["backup","good"]},{"backup":["late"]}]"#, true);
    let answer = generic
        .run(request, Arc::<Script>::clone(&script))
        .await
        .unwrap();
    let GenericOutcome::Json(body) = answer else {
        panic!("expected a buffered response");
    };
    let codes: Vec<_> = fallback_errors_from_headers(response_headers(&body))
        .into_iter()
        .map(|mut row: JsonObject| row.shift_remove("code").unwrap())
        .collect();
    assert_eq!(
        codes,
        [Json::Text("500".to_owned()), Json::Text("429".to_owned())]
    );
    assert_eq!(
        *script.seen.lock().unwrap(),
        ["chat", "backup", "late", "good"]
    );
}

const POLICY: &str = r#"[{"*": [{"model": "backup", "temperature": 0}]}]"#;

async fn filtered_completion(
    state: &Arc<ServerState>,
    request: RequestMap,
) -> Result<AsyncAnswer, RouterError> {
    assert!(install_router(state, false));
    let mut target = stand_in(None);
    Arc::get_mut(&mut target).unwrap().answer = json(CONTENT_FILTER_RESPONSE);
    let completion = assembled(state, &target);
    let result = completion.acompletion(request, None, None).await;
    assert_eq!(
        target.seen_models(),
        ["openai/gpt-4o", "openai/gpt-4o-mini"]
    );
    let requests = target.seen_requests();
    assert_eq!(
        requests.last().unwrap().get("temperature"),
        Some(&json("0"))
    );
    result
}

#[tokio::test]
async fn filtered_backup_is_delivered() {
    let config = format!("{FALLBACK_CONFIG}  content_policy_fallbacks: {POLICY}\n");
    let state = state_from(&config, &environment());
    let body = response_body(filtered_completion(&state, chat_request()).await.unwrap());
    assert_eq!(hidden_model_id(&body), Some("dep-backup"));
    assert_eq!(
        object_fields(&body).get("choices"),
        object_fields(&json(CONTENT_FILTER_RESPONSE)).get("choices")
    );
}

#[tokio::test]
async fn request_policy_returns_400() {
    let mut request = chat_request();
    request.insert(String::from("content_policy_fallbacks"), json(POLICY));
    let result = filtered_completion(&fallback_state(), request).await;
    let error = result.err().unwrap();
    assert_eq!(error.class.metadata().status_code, 400_u16);
    assert!(matches!(error.class, ErrorClass::ContentPolicyViolation(_)));
}

struct RecordedChecks {
    access: Arc<dyn FallbackAccessCheck>,
    budget: Arc<dyn FallbackBudgetCheck>,
    access_calls: AtomicUsize,
    budget_calls: AtomicUsize,
}

#[async_trait]
impl FallbackAccessCheck for RecordedChecks {
    async fn authorized(&self, model_group: &str, hop: &HopCheck<'_>) -> bool {
        self.access_calls.fetch_add(1, Ordering::Relaxed);
        self.access.authorized(model_group, hop).await
    }
}

#[async_trait]
impl FallbackBudgetCheck for RecordedChecks {
    async fn within_budget(&self, model_group: &str, hop: &HopCheck<'_>) -> bool {
        self.budget_calls.fetch_add(1, Ordering::Relaxed);
        self.budget.within_budget(model_group, hop).await
    }
}

#[tokio::test]
async fn repeated_group_skips_both_checks() {
    let state = fallback_state();
    let mut direct = adapter(&state);
    let config = Arc::get_mut(&mut direct.config).unwrap();
    let checks = Arc::new(RecordedChecks {
        access: config.access.take().unwrap(),
        budget: config.budget.take().unwrap(),
        access_calls: AtomicUsize::new(0),
        budget_calls: AtomicUsize::new(0),
    });
    config.access = Some(Arc::<RecordedChecks>::clone(&checks));
    config.budget = Some(Arc::<RecordedChecks>::clone(&checks));
    let script = Arc::new(Script {
        primary: 429_u16,
        backup: 503_u16,
        seen: Mutex::default(),
    });
    let mut request = run("null", false);
    request.fallbacks = Json::List(vec![json(r#"{"model":"chat"}"#); 512]);
    request
        .request
        .insert(String::from("fallbacks"), request.fallbacks.clone());
    request
        .request
        .insert(String::from("max_fallbacks"), json("1"));
    let error = direct
        .run(request, Arc::<Script>::clone(&script))
        .await
        .err()
        .unwrap();
    assert_eq!(error.class.metadata().status_code, 429_u16);
    assert_eq!(*script.seen.lock().unwrap(), ["chat"]);
    assert_eq!(checks.access_calls.load(Ordering::Relaxed), 0_usize);
    assert_eq!(checks.budget_calls.load(Ordering::Relaxed), 0_usize);
}
