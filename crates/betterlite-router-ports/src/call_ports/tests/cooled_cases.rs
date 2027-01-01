use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::events::{LoggingEvent, has_run_logging};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError};
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks};
use chrono::{DateTime, Utc};
use rstest::rstest;

use super::support::{chat_request, entry, fallback_run, lock, parts, server_error};
use crate::call_ports::cooled::{CooledFallbacks, GenericCooldowns, Handoff};
use crate::call_ports::fallbacks::GenericFallbacksAdapter;
use crate::completion_ports::fallback_cooldown::LoggedFallbacks;
use crate::completion_ports::tests::support::fallbacks_adapter;
use crate::proxy_router::router::ProxyRouter;
use crate::router_caches::RouterCaches;

const CHAIN: &str = r#"[{"chat":["backup"]}]"#;
const PRIMARY: &str = "dep-primary";
const BACKUP: &str = "dep-backup";

// two groups over a real cooldown service that cools at the first failure
fn logged_walks() -> LoggedFallbacks {
    let entries = vec![
        entry("chat", PRIMARY, "openai/gpt-4o"),
        entry("backup", BACKUP, "openai/gpt-4o-mini"),
    ];
    let router = ProxyRouter::build(parts(entries)).unwrap();
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader
        .load("router_settings:\n  cooldown_time: 30\n  num_retries: 0\n")
        .unwrap();
    let caches = RouterCaches::new(&config, None, Arc::new(|| 0.0_f64)).unwrap();
    let mut walk = fallbacks_adapter(Arc::new(router));
    Arc::get_mut(&mut walk.config).unwrap().num_retries = 0;
    LoggedFallbacks {
        walk,
        service: caches.cooldowns,
        clock: || {
            let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:10Z").unwrap();
            now.with_timezone(&Utc)
        },
    }
}

// a logging object that already ran the given event's handlers
fn handle(event: LoggingEvent, stream: bool) -> LoggingHandle {
    let source = r#"{"model":"chat","call_type":"acompletion","start_time":"2026-01-01T00:00:00Z","litellm_call_id":"walk","function_id":"walk"}"#;
    let mut init: LoggingInit = serde_json::from_str(source).unwrap();
    init.stream = Some(stream);
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let trace = || "trace".to_owned();
    let mut state = LoggingState::new(init, setup, &redactor, trace, || Duration::ZERO).unwrap();
    has_run_logging(&mut state, event);
    LoggingHandle {
        state: Arc::new(Mutex::new(state)),
        correlation: Arc::new(Mutex::new(correlation)),
        deferred: Arc::default(),
    }
}

struct Handled {
    outcomes: Mutex<VecDeque<Result<GenericOutcome, GenericError>>>,
    seen: Mutex<Vec<RequestMap>>,
    handle: Option<LoggingHandle>,
}

#[async_trait]
impl GenericAttempt for Handled {
    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        lock(&self.seen).push(request);
        lock(&self.outcomes).pop_front().unwrap()
    }

    fn logging(&self) -> Option<&LoggingHandle> {
        self.handle.as_ref()
    }
}

fn failed_at(id: &str) -> Result<GenericOutcome, GenericError> {
    Err(GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Class(server_error("the target is down")),
        failed_deployment_id: Some(id.to_owned()),
        retry_skip_deployment_id: None,
        response_headers: None,
    })))
}

fn cooled_over(walks: &LoggedFallbacks, cooling: bool) -> CooledFallbacks {
    CooledFallbacks {
        adapter: GenericFallbacksAdapter {
            source: Arc::clone(&walks.walk.source),
            config: Arc::clone(&walks.walk.config),
        },
        cooldowns: cooling.then(|| GenericCooldowns {
            service: Arc::clone(&walks.service),
            clock: walks.clock,
        }),
        handoff: None,
    }
}

async fn walk_both_targets(cooled: &CooledFallbacks, logging: Option<LoggingHandle>) {
    let attempt = Arc::new(Handled {
        outcomes: Mutex::new(VecDeque::from([failed_at(PRIMARY), failed_at(BACKUP)])),
        seen: Mutex::new(Vec::new()),
        handle: logging,
    });
    let run = Box::new(fallback_run(chat_request("chat"), CHAIN));
    let targets = Arc::clone(&attempt);
    cooled.walk(run, targets, None).await.err().unwrap();
    assert_eq!(lock(&attempt.seen).len(), 2);
}

#[rstest]
#[case::cools_the_failed_fallback_target(Some(handle(LoggingEvent::AsyncFailure, false)), true, 1)]
#[case::no_handle(None, true, 0)]
#[case::failure_not_logged(Some(handle(LoggingEvent::SyncFailure, false)), true, 0)]
#[case::no_cooldown_service(Some(handle(LoggingEvent::AsyncFailure, false)), false, 0)]
#[tokio::test]
async fn generic_cooldown_cools_only_a_logged_fallback_failure(
    #[case] logging: Option<LoggingHandle>,
    #[case] cooling: bool,
    #[case] failures: i64,
) {
    let walks = logged_walks();
    let cooled = cooled_over(&walks, cooling);
    walk_both_targets(&cooled, logging).await;
    let service = &walks.service;
    assert_eq!(service.counters.failures_for_minute(BACKUP), failures);
    assert_eq!(service.counters.failures_for_minute(PRIMARY), 0);
    let ids = [BACKUP.to_owned(), PRIMARY.to_owned()];
    let cooling_now = service.local_cooling_ids(&ids).unwrap();
    assert_eq!(cooling_now.len(), usize::try_from(failures).unwrap());
}

struct Marker(AtomicUsize);

#[async_trait]
impl GenericFallbacks for Marker {
    fn update(&self, _: &str, _: &mut RequestMap, _: &str) -> Result<(), RouterError> {
        Ok(())
    }

    async fn run(
        &self,
        _: Box<FallbackRun>,
        _: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        failed_at("handed-off")
    }
}

#[rstest]
#[case::owned_walk(true, 1, 0)]
#[case::ordinary_walk(false, 0, 2)]
#[tokio::test]
async fn generic_cooldown_hands_an_owned_walk_off_unchanged(
    #[case] owned: bool,
    #[case] handed: usize,
    #[case] attempted: usize,
) {
    let walks = logged_walks();
    let marker = Arc::new(Marker(AtomicUsize::new(0)));
    let mut cooled = cooled_over(&walks, true);
    cooled.handoff = Some(Handoff {
        call_type: "owned_walk",
        walks: Arc::<Marker>::clone(&marker),
    });
    let attempt = Arc::new(Handled {
        outcomes: Mutex::new(VecDeque::from([failed_at(PRIMARY), failed_at(BACKUP)])),
        seen: Mutex::new(Vec::new()),
        handle: Some(handle(LoggingEvent::AsyncFailure, false)),
    });
    let mut request = chat_request("chat");
    if owned {
        let call = Json::Text("owned_walk".to_owned());
        request.insert("original_generic_function".to_owned(), call);
    }
    let run = Box::new(fallback_run(request, CHAIN));
    let targets = Arc::clone(&attempt);
    cooled.run(run, targets).await.err().unwrap();
    assert_eq!(marker.0.load(Ordering::SeqCst), handed);
    assert_eq!(lock(&attempt.seen).len(), attempted);
}

#[test]
fn generic_cooldown_update_is_the_adapters_update() {
    let walks = logged_walks();
    let cooled = cooled_over(&walks, true);
    let mut request = chat_request("chat");
    cooled.update("chat", &mut request, "metadata").unwrap();
    let Some(Json::Object(metadata)) = request.get("metadata") else {
        panic!("the update writes the metadata bucket");
    };
    assert_eq!(
        metadata.get("model_group"),
        Some(&Json::Text("chat".to_owned()))
    );
}
