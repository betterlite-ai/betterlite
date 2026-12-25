use std::io;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_anthropic::native_compaction::anthropic::ModelInfoLookup as _;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::compaction_executor::{CompactionExecutorError, native_compaction_call};
use betterlite_router::compaction_history::contracts::ModelLimits;
use betterlite_router::compaction_history::error::{CompactionError, ErrorKind};
use betterlite_router::router_compaction::armings::Armings;
use betterlite_router::router_compaction::error::{RouterCompactionError, SummaryError};
use betterlite_router::router_compaction::port::CompactionPort as _;
use betterlite_router::static_eligibility::tokens::{
    ContextWindowExceeded, TokenCountError, TokenCounter,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::Compaction as _;
use betterlite_sdk::router_completion::types::{Deployment, RouterError};
use betterlite_tokenizer::count::request::Message;
use rstest::rstest;
use serde_json::Number;

use crate::completion_ports::compaction::error::{CompactionPortError, router_error};
use crate::completion_ports::compaction::summary::RouterSummary;
use crate::completion_ports::compaction::{CompactionAdapter, RouterFlags, RouterPort};
use crate::completion_ports::tests::support::{
    Absent, cache, chat_request, compaction_adapter, entry, parts, text, two_deployments,
};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;

const CLAUDE: &str = "anthropic/claude-opus-4-6";
const INCOMPATIBLE: &str = "Context compaction: The selected compactor's effective request is incompatible or exceeds its input budget";

// a fixed count, or one token per message the count was given
struct Counted(Option<usize>);

#[async_trait]
impl TokenCounter for Counted {
    async fn count_messages(
        &self,
        messages: &[Message],
        _tools: &[Json],
    ) -> Result<usize, TokenCountError> {
        Ok(self.0.unwrap_or(messages.len()))
    }
}

fn adapter(source: Arc<dyn RouterSource>, tokens: Option<usize>) -> CompactionAdapter {
    let summary = Arc::new(RouterSummary::default());
    compaction_adapter(
        source,
        Arc::new(Counted(tokens)),
        Armings::default(),
        summary,
    )
}

fn number(value: i64) -> Json {
    Json::Number(Number::from(value))
}

fn deployment(model: &str, window: i64, output: i64) -> Deployment {
    Deployment {
        model_name: String::from("compactor"),
        litellm_params: JsonObject::from([(String::from("model"), text(model))]),
        model_info: JsonObject::from([
            (String::from("id"), text("compactor-1")),
            (String::from("max_input_tokens"), number(window)),
            (String::from("max_output_tokens"), number(output)),
        ]),
    }
}

// the request as the compactor's own child call reaches the router
async fn child(
    compaction: &CompactionAdapter,
    target: &Deployment,
    request: RequestMap,
) -> Result<RequestMap, RouterError> {
    native_compaction_call(
        None,
        None,
        compaction.begin("chat").compact(target, request),
    )
    .await
}

fn response(error: &RouterError) -> &ResponseDetails<400> {
    let (ErrorClass::BadRequest(found) | ErrorClass::ContextWindowExceeded(found)) = &error.class
    else {
        panic!("not a 400 error: {error:?}");
    };
    found
}

fn assert_bad_request(error: &RouterError, message: &str, model: &str) {
    assert!(
        matches!(error.class, ErrorClass::BadRequest(_)),
        "{error:?}"
    );
    let found = response(error);
    assert_eq!(found.message, message);
    assert_eq!(found.model.as_deref(), Some(model));
    assert_eq!(found.provider.as_deref(), Some(""));
}

#[tokio::test]
async fn compaction_keeps_request() {
    let router = two_deployments();
    let mut request = chat_request(CLAUDE);
    request.insert(String::from("max_tokens"), number(5));
    let target = deployment(CLAUDE, 10, 10);
    let compaction = adapter(Arc::new(router), Some(1_000_000));
    let compacted = compaction
        .begin("chat")
        .compact(&target, request.clone())
        .await
        .unwrap();
    assert_eq!(compacted, request);
    let absent = adapter(Arc::new(Absent), None);
    let error = absent
        .begin("chat")
        .compact(&target, request)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "No models configured on proxy");
}

#[rstest]
#[case::at_the_budget(80, true)]
#[case::one_over(81, false)]
#[tokio::test]
async fn child_request_fits_the_compactor_budget(#[case] tokens: usize, #[case] fits: bool) {
    let compaction = adapter(Arc::new(two_deployments()), Some(tokens));
    let request = chat_request(CLAUDE);
    let outcome = child(&compaction, &deployment(CLAUDE, 100, 10), request.clone()).await;
    if fits {
        assert_eq!(outcome.unwrap(), request);
    } else {
        assert_bad_request(&outcome.unwrap_err(), INCOMPATIBLE, CLAUDE);
    }
}

#[rstest]
#[case::conflicting_default(CLAUDE, true)]
#[case::not_native("openai/gpt-4o", false)]
#[tokio::test]
async fn child_request_needs_a_native_compactor(#[case] model: &str, #[case] tool_choice: bool) {
    let compaction = adapter(Arc::new(two_deployments()), Some(1));
    let mut request = chat_request(model);
    if tool_choice {
        request.insert(String::from("tool_choice"), text("auto"));
    }
    let error = child(&compaction, &deployment(model, 100_000, 10), request)
        .await
        .unwrap_err();
    assert_bad_request(&error, INCOMPATIBLE, model);
}

#[tokio::test]
async fn child_request_without_room_exceeds_the_window() {
    let compaction = adapter(Arc::new(two_deployments()), Some(1));
    let error = child(
        &compaction,
        &deployment(CLAUDE, 10, 10),
        chat_request(CLAUDE),
    )
    .await
    .unwrap_err();
    assert!(matches!(error.class, ErrorClass::ContextWindowExceeded(_)));
    let found = response(&error);
    assert_eq!(
        found.message,
        "Context compaction: A known input window and a smaller output allowance are required"
    );
    assert_eq!(found.model.as_deref(), Some(CLAUDE));
}

#[tokio::test]
async fn child_request_without_model_is_a_plain_error() {
    let compaction = adapter(Arc::new(two_deployments()), Some(1));
    let mut request = chat_request(CLAUDE);
    request.shift_remove("model");
    let error = child(&compaction, &deployment(CLAUDE, 100, 10), request)
        .await
        .unwrap_err();
    assert!(matches!(error.class, ErrorClass::Unclassified(_)));
    assert_eq!(
        error.to_string(),
        "the compaction payload has no text model"
    );
}

fn payload(fields: &[(&str, Json)]) -> RequestMap {
    fields
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

#[rstest]
#[case::messages_and_system(&[("messages", chat_request(CLAUDE)["messages"].clone()), ("system", text("be brief"))], Some(2))]
#[case::input_and_instructions(&[("input", text("hello")), ("instructions", text("be brief"))], Some(2))]
#[case::input(&[("input", text("hello"))], Some(1))]
#[case::null_input(&[("input", Json::Null)], None)]
#[tokio::test]
async fn port_counts_like_the_pre_call_check(
    #[case] fields: &[(&str, Json)],
    #[case] expected: Option<i64>,
) {
    let router = two_deployments();
    let port = RouterPort {
        router: &router,
        flags: RouterFlags { router: &router },
        tokens: &Counted(None),
        tool_calls: cache(),
    };
    let counted = port.count(&payload(fields)).await;
    match expected {
        Some(tokens) => assert_eq!(counted.unwrap(), tokens),
        None => assert!(matches!(
            counted,
            Err(CompactionPortError::Count(TokenCountError::NoInput))
        )),
    }
}

#[test]
fn port_lists_a_group_with_its_windows() {
    let router = two_deployments();
    let port = RouterPort {
        router: &router,
        flags: RouterFlags { router: &router },
        tokens: &Counted(None),
        tool_calls: cache(),
    };
    let listed: Vec<(Option<Json>, ModelLimits)> = port
        .deployments("chat", "chat")
        .into_iter()
        .map(|row| (row.litellm_params.get("model").cloned(), row.limits))
        .collect();
    let limits = ModelLimits {
        max_input_tokens: Some(128_000),
        max_output_tokens: Some(0x4000),
    };
    assert_eq!(
        listed,
        vec![
            (Some(text("openai/gpt-4o")), limits),
            (Some(text("openai/gpt-4o-mini")), limits),
        ]
    );
    assert!(port.deployments("missing", CLAUDE).is_empty());
}

// _budget passes the request model, so a wildcard deployment reads the windows of the model it matched
#[test]
fn wildcard_limits_follow_the_request_model() {
    let entries = vec![
        entry("anthropic/*", "dep-w", "anthropic/*"),
        entry("claude", "dep-c", CLAUDE),
    ];
    let router = Arc::new(ProxyRouter::build(parts(entries)).unwrap());
    let port = RouterPort {
        router: &router,
        flags: RouterFlags { router: &router },
        tokens: &Counted(None),
        tool_calls: cache(),
    };
    let limits = |group: &str, received: &str| {
        port.deployments(group, received)
            .first()
            .map(|row| row.limits)
            .unwrap()
    };
    let concrete = limits("claude", CLAUDE);
    assert!(concrete.max_input_tokens.is_some());
    assert_eq!(limits("anthropic/*", CLAUDE), concrete);
}

#[rstest]
#[case::flagged("claude-opus-4-6", "anthropic", Some(true))]
#[case::unflagged("gpt-4o", "openai", Some(false))]
#[case::unmapped("no-such-model", "anthropic", None)]
#[tokio::test]
async fn flags_read_the_cost_map(
    #[case] model: &str,
    #[case] provider: &str,
    #[case] expected: Option<bool>,
) {
    let router = two_deployments();
    let flags = RouterFlags { router: &router };
    let flag = flags.supports_anthropic_compaction(model, provider).await;
    assert_eq!(flag.unwrap(), expected);
}

fn failure(kind: ErrorKind) -> CompactionError {
    CompactionError {
        kind,
        model: String::from("parent"),
        reason: String::from("no room"),
        source: None,
    }
}

// the LiteLLM class a caller catches
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Raised {
    BadRequest,
    ContextWindow,
    Plain,
}

// the class, message, model and llm_provider of the exception
fn raised(error: &RouterError) -> (Raised, String, Option<String>, Option<String>) {
    let (ErrorClass::BadRequest(found) | ErrorClass::ContextWindowExceeded(found)) = &error.class
    else {
        return (Raised::Plain, error.to_string(), None, None);
    };
    let kind = if matches!(error.class, ErrorClass::BadRequest(_)) {
        Raised::BadRequest
    } else {
        Raised::ContextWindow
    };
    (
        kind,
        found.message.clone(),
        found.model.clone(),
        found.provider.clone(),
    )
}

#[rstest]
#[case::rejected(
    RouterCompactionError::Compaction(failure(ErrorKind::Rejected)),
    Raised::BadRequest,
    "Context compaction: no room",
    Some("parent")
)]
#[case::unavailable(
    RouterCompactionError::Compaction(failure(ErrorKind::Unavailable)),
    Raised::ContextWindow,
    "Context compaction: no room",
    Some("parent")
)]
#[case::conversion(
    RouterCompactionError::Compaction(failure(ErrorKind::Conversion)),
    Raised::Plain,
    "no room",
    None
)]
#[case::admission(
    RouterCompactionError::Admission(ContextWindowExceeded {
        causes: String::from("Model=m, Max Input Tokens=1, Got=2"),
    }),
    Raised::ContextWindow,
    "litellm._pre_call_checks: Context Window exceeded for given call. No models have context window large enough for this call.\nModel=m, Max Input Tokens=1, Got=2",
    Some("request")
)]
#[case::incomplete_summary(
    RouterCompactionError::Summary(Arc::new(SummaryError::Incomplete(failure(
        ErrorKind::Rejected
    )))),
    Raised::BadRequest,
    "Context compaction: no room",
    Some("parent")
)]
#[case::executor(
    RouterCompactionError::Summary(Arc::new(SummaryError::Executor(CompactionExecutorError(
        Box::new(io::Error::other("loopback down"))
    )))),
    Raised::BadRequest,
    "loopback down",
    Some("request")
)]
#[case::count(
    RouterCompactionError::Count(CompactionPortError::Count(TokenCountError::NoInput)),
    Raised::Plain,
    "the compaction token count failed: Either messages or input must be provided to count tokens",
    None
)]
fn service_failures_keep_their_litellm_class(
    #[case] error: RouterCompactionError<CompactionPortError>,
    #[case] class: Raised,
    #[case] message: &str,
    #[case] model: Option<&str>,
) {
    let provider = (class != Raised::Plain).then(String::new);
    assert_eq!(
        raised(&router_error(&error, "request")),
        (
            class,
            message.to_owned(),
            model.map(str::to_owned),
            provider
        )
    );
}
