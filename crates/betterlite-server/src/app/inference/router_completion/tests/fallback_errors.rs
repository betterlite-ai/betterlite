#![cfg(test)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_error::error::details::ApiDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::fallback_observations::error_info::fallback_errors_from_headers;
use betterlite_router_ports::call_ports::fallbacks::GenericFallbacksAdapter;
use betterlite_router_ports::completion_ports::fallbacks::FallbacksAdapter;
use betterlite_router_ports::router_source::RouterSource;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::ports::FallbackRuns as _;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError, SyncAnswer, SyncAttempt,
};
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks as _};
use rstest::rstest;

use super::response_headers;
use super::{Inputs, chat_request, fallback_state, install_router, json, model_of, proxy_seam};
use crate::state::ServerState;

struct Script {
    primary: u16,
    backup: u16,
    seen: Mutex<Vec<String>>,
}

impl Script {
    fn answer(&self, request: &RequestMap) -> Result<Json, ErrorClass> {
        let model = model_of(request);
        self.seen.lock().unwrap().push(model.clone());
        let status = match model.as_str() {
            "chat" => self.primary,
            "backup" => self.backup,
            "late" => 503_u16,
            "good" => return Ok(json(r#"{"model":"good"}"#)),
            other => panic!("unexpected fallback model {other}"),
        };
        let context = ErrorContext {
            message: format!("{model} failed"),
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
        let body = self.answer(&request).map_err(RouterError::from)?;
        Ok(AsyncAnswer::Response(Box::new(body)))
    }
}

#[async_trait]
impl SyncAttempt for Script {
    async fn call(&self, request: RequestMap) -> Result<SyncAnswer, RouterError> {
        let body = self.answer(&request).map_err(RouterError::from)?;
        Ok(SyncAnswer::Response(Box::new(body)))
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
