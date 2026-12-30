use std::collections::BTreeMap;
use std::error::Error as _;
use std::iter;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::fallback_attempts::hops::HopSource as _;
use betterlite_router::fallback_attempts::targets::{apply_target, target_model_group};
use betterlite_router::fallback_observations::error_info::fallback_errors_from_headers;
use betterlite_router::fallback_plans::attempts::{AttemptedTargets, attempt_key};
use betterlite_router::fallback_plans::chains::{
    Candidate, InvalidList, SearchChains, View, bind_target, resolve_for_lookup_groups,
};
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::router_predicates::mock_testing;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::routing_timeouts::error::TimeoutError;
use betterlite_router::routing_timeouts::seconds::Seconds;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use betterlite_sdk::router_completion::ports::FallbackRuns as _;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError,
};
use opentelemetry::{Context, context::FutureExt as _};
use rstest::rstest;
use tokio::time::{Instant, advance};

use self::Mode::{Generic, Specific};
use super::applied::install_applied;
use super::support::{
    Cooling, Services, chat_request, cooled_walk, entry, lock, parts, server_error, text,
    two_deployments, with_backup,
};
use super::{fallback_run, json_number, ordered};
use crate::completion_ports::chains::{
    ChainState, Cursor, NestedChains, OrderCache, Ordered, ParsedChains, resolve,
};
use crate::completion_ports::error_classes;
use crate::completion_ports::errors::{EXCLUDED_IDS, integer, list as values, object};
use crate::completion_ports::fallback_helpers::{AttemptKind, Source};
use crate::completion_ports::fallback_support::NameTables;
use crate::proxy_router::router::ProxyRouter;

fn json(source: &str) -> Json {
    serde_json::from_str(source).unwrap()
}

fn rate_limited() -> ErrorClass {
    let mut args = RequestMap::new();
    args.insert("mock_testing_rate_limit_error".to_owned(), Json::Bool(true));
    mock_testing::raise_mock_rate_limit(&mut args, None, &[]).unwrap_err()
}

fn dedicated(kind: &str) -> ErrorClass {
    let key = format!("mock_testing_{kind}_fallbacks");
    let mut args = RequestMap::from([(key, Json::Bool(true))]);
    mock_testing::raise_mock_fallback_error(&mut args, None, None, None, None).unwrap_err()
}

type Failure = fn(&RequestMap) -> Option<ErrorClass>;
enum Script {
    Ordinary(Failure),
    Weighted(Option<i64>),
}
struct Scripted {
    seen: Mutex<Vec<RequestMap>>,
    script: Script,
}
#[async_trait]
impl AsyncAttempt for Scripted {
    fn delegate_nested_fallbacks(&self) -> bool {
        true
    }

    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let answer = match self.script {
            Script::Ordinary(failure) => ordinary_reply(&request, failure),
            Script::Weighted(recover_at) => weighted_reply(&request, recover_at),
        };
        lock(&self.seen).push(request);
        answer
    }
}

fn ordinary_reply(request: &RequestMap, failure: Failure) -> Result<AsyncAnswer, RouterError> {
    if let Some(class) = failure(request) {
        let mut error = RouterError::from(class);
        error.failed_deployment_id = request.get("_target_order").map(|_| "dep-b".to_owned());
        return Err(error);
    }
    let body = JsonObject::from([("model".to_owned(), request.get("model").unwrap().clone())]);
    Ok(AsyncAnswer::Response(Box::new(Json::Object(body))))
}

struct Walked {
    models: Vec<Json>,
    seen: Vec<RequestMap>,
    answer: Result<Json, RouterError>,
}
fn run_of(request: RequestMap, [fallbacks, window, policy]: [&str; 3]) -> FallbackRun {
    let mut run = fallback_run(request, json(fallbacks));
    run.context_window_fallbacks = json(window);
    run.content_policy_fallbacks = json(policy);
    run
}

async fn walk(
    router: Arc<ProxyRouter>,
    services: Arc<dyn RouteServices>,
    run: FallbackRun,
    script: Script,
) -> Walked {
    let seen = Mutex::new(Vec::new());
    let attempt = Arc::new(Scripted { seen, script });
    let handed: Arc<dyn AsyncAttempt> = Arc::<Scripted>::clone(&attempt);
    let adapter = cooled_walk(router, services);
    let response = adapter.run(Box::new(run), handed).await;
    let answer = response.map(|reply| match reply {
        AsyncAnswer::Response(body) => *body,
        AsyncAnswer::Stream(_) => panic!("expected a JSON response"),
    });
    let calls = lock(&attempt.seen).clone();
    let names = calls.iter().map(|hop| hop.get("model").unwrap().clone());
    Walked {
        models: names.collect(),
        seen: calls,
        answer,
    }
}
async fn ordinary(run: FallbackRun, failure: Failure) -> Walked {
    let script = Script::Ordinary(failure);
    walk(with_backup(), Arc::new(Services), run, script).await
}

fn models(names: &[&str]) -> Vec<Json> {
    names.iter().map(|name| text(name)).collect()
}

const IS_CHAT: fn(&RequestMap) -> bool = |hop| hop.get("model") == Some(&text("chat"));
const TOO_LONG: Failure = |hop| IS_CHAT(hop).then(|| dedicated("context"));
const FILTERED: Failure = |hop| IS_CHAT(hop).then(|| dedicated("content_policy"));
const DOWN: Failure = |hop| IS_CHAT(hop).then(server_error);
const OTHER: &str = r#"[{"other":["backup"]}]"#;
const CHAT_TO_BACKUP: &str = r#"[{"chat":["backup"]}]"#;

fn weighted_reply(request: &RequestMap, at: Option<i64>) -> Result<AsyncAnswer, RouterError> {
    let excluded = request.get(EXCLUDED_IDS);
    let (class, id) = if request.get("model") == Some(&text("backup")) {
        if excluded.is_some() {
            return Ok(AsyncAnswer::Response(Box::new(text("dep-b"))));
        }
        let depth = request.get("fallback_depth").and_then(integer).unwrap();
        if at == Some(depth) {
            return Ok(AsyncAnswer::Response(Box::new(text("recovered"))));
        }
        (server_error(), "dep-c")
    } else if excluded == Some(&json(r#"["dep-a","dep-b"]"#)) {
        (server_error(), "dep-c")
    } else if excluded.is_some() {
        let details = error_classes::context("retry failed".to_owned(), None, None);
        let error = ErrorClass::BadGateway(Box::new(details));
        (error, "dep-b")
    } else {
        (rate_limited(), "dep-a")
    };
    let mut failure = RouterError::from(class);
    failure.failed_deployment_id = Some(id.to_owned());
    Err(failure)
}

async fn weighted(router: Arc<ProxyRouter>, request: RequestMap, depth: Option<i64>) -> Walked {
    let flags = [("num_retries", "0"), ("enable_weighted_failover", "true")];
    install_applied(&router, &flags);
    let run = run_of(request, [CHAT_TO_BACKUP, "null", "null"]);
    walk(router, Arc::new(Services), run, Script::Weighted(depth)).await
}

#[tokio::test]
async fn applied_flags_failed_backup_returns_the_primary_rate_limit() {
    let request = serde_json::from_str(r#"{"model":"chat","max_fallbacks":1}"#).unwrap();
    let walked = weighted(with_backup(), request, None).await;
    assert_eq!(walked.models, models(&["chat", "chat", "backup"]));
    let error = walked.answer.err().unwrap();
    assert_eq!(error.failed_deployment_id.as_deref(), Some("dep-a"));
    assert_eq!(error.class.metadata().status_code, 429);
    assert!(matches!(error.class, ErrorClass::RateLimit(_)));
}

#[tokio::test]
async fn applied_flags_fresh_walk_retries_the_backup_at_original_depth() {
    let request = serde_json::from_str(r#"{"model":"chat","max_fallbacks":2}"#).unwrap();
    let walked = weighted(with_backup(), request, Some(1)).await;
    assert_eq!(walked.models, models(&["chat", "chat", "backup", "backup"]));
    let [_, _, nested, resumed]: [_; 4] = walked.seen.try_into().unwrap();
    assert_eq!(nested.get("fallback_depth"), Some(&json("2")));
    assert_eq!(resumed.get("fallback_depth"), Some(&json("1")));
    assert_eq!(resumed.get(ATTEMPTED_TARGETS), Some(&json(r#"["chat"]"#)));
    assert_eq!(walked.answer.unwrap(), text("recovered"));
}

#[rstest]
#[case::metadata("metadata", None)]
#[case::litellm_metadata("litellm_metadata", Some("_ageneric_api_call_with_fallbacks"))]
#[case::litellm_metadata_hop_deviation("litellm_metadata", Some("_acompletion"))]
#[tokio::test]
async fn applied_flags_alias_retries_b(#[case] bucket: &str, #[case] handler: Option<&str>) {
    let entries = vec![
        entry("chat", "dep-a", "openai/gpt-4o"),
        entry("chat", "dep-b", "openai/gpt-4o-mini"),
        entry("chat", "dep-c", "openai/gpt-4.1"),
    ];
    let router = super::with_alias(parts(entries), "backup", "chat");
    let mut request = chat_request("chat");
    request.insert(bucket.to_owned(), json("{}"));
    if let Some(name) = handler {
        request.insert(String::from("original_function"), text(name));
        request.insert(String::from("metadata"), json("{}"));
    }
    request.insert(String::from("max_fallbacks"), json("2"));
    let walked = weighted(router, request, None).await;
    let [_, _, third, _, alias, retry]: [_; 6] = walked.seen.try_into().unwrap();
    assert_eq!(third.get(EXCLUDED_IDS), Some(&json(r#"["dep-a","dep-b"]"#)));
    assert_eq!(alias.get("fallback_depth"), Some(&json("1")));
    let metadata = object(&alias, bucket);
    let excluded = metadata.get("_failover_excluded_ids");
    assert_eq!(excluded, Some(&json(r#"["dep-a"]"#)));
    assert_eq!(retry.get("model"), Some(&text("backup")));
    assert_eq!(retry.get(EXCLUDED_IDS), Some(&json(r#"["dep-a","dep-c"]"#)));
    assert_eq!(walked.answer.unwrap(), text("dep-b"));
}

#[tokio::test]
async fn applied_flags_nested_walk_shares_the_carried_targets() {
    let wire = r#"{"model":"chat","max_fallbacks":3,"fallback_depth":1}"#;
    let mut request: RequestMap = serde_json::from_str(wire).unwrap();
    request.insert(ATTEMPTED_TARGETS.to_owned(), json(r#"["earlier"]"#));
    let walked = weighted(with_backup(), request, Some(2)).await;
    assert_eq!(walked.models, models(&["chat", "chat", "backup"]));
    let backup = walked.seen.last().unwrap();
    assert_eq!(backup.get("fallback_depth"), Some(&json("3")));
    assert!(values(backup, ATTEMPTED_TARGETS).contains(&text("earlier")));
    let error = walked.answer.err().unwrap();
    assert_eq!(error.failed_deployment_id.as_deref(), Some("dep-a"));
}

#[tokio::test]
async fn policy_receives_backup_target() {
    let router = ordered_router("chat", false);
    let request = serde_json::from_str(r#"{"model":"chat","_target_order":2}"#).unwrap();
    let run = run_of(request, [CHAT_TO_BACKUP, "null", "null"]);
    let walked = walk(router, Arc::new(Services), run, Script::Ordinary(DOWN)).await;
    walked.answer.unwrap();
    let target = walked.seen.last().unwrap();
    assert_eq!(target.get("model"), Some(&text("backup")));
    assert!(!target.contains_key("_target_order"));
    assert!(!target.contains_key(EXCLUDED_IDS));
}

fn walk_source(run: &FallbackRun) -> Source {
    let router = with_backup();
    Source {
        kind: AttemptKind::Async(Arc::new(Scripted {
            seen: Mutex::new(Vec::new()),
            script: Script::Ordinary(DOWN),
        })),
        snapshot: router.catalog_snapshot(),
        stash: Mutex::new(None),
        pending: Arc::default(),
        router,
        services: Arc::new(Services),
        chains: Arc::new(ParsedChains::new(run).unwrap()),
    }
}

#[test]
fn hop_counts_keep_the_snapshot() {
    let run = run_of(chat_request("chat"), [CHAT_TO_BACKUP, "null", "null"]);
    let source = walk_source(&run);
    *source.router.catalog.write().unwrap() = two_deployments().catalog_snapshot();
    assert_eq!(source.model_group_size("chat"), 2);
    assert_eq!(source.model_group_size("backup"), 1);
    assert_eq!(source.model_group_size("missing"), 0);
}

fn paused(id: &str, model: &str, blocked: bool) -> ModelEntry {
    let mut deployment = entry("chat", id, model);
    let flag = Json::Bool(blocked);
    deployment.model_info.insert(String::from("blocked"), flag);
    deployment
}

// should_retry_this_error: a rate limit with no healthy deployment and a fallback chain stops retrying; a paused deployment is not healthy.
#[rstest]
#[case::cooled(true, false, &["chat", "backup"])]
#[case::healthy(false, false, &["chat", "chat", "backup"])]
#[case::blocked(false, true, &["chat", "backup"])]
#[tokio::test]
async fn availability_counts_cooling_deployments(
    #[case] cooled: bool,
    #[case] blocked: bool,
    #[case] expected: &[&str],
) {
    let services: Arc<dyn RouteServices> = if cooled {
        Arc::new(Cooling(Vec::new()))
    } else {
        Arc::new(Services)
    };
    let entries = vec![
        paused("dep-a", "openai/gpt-4o", blocked),
        paused("dep-b", "openai/gpt-4o-mini", blocked),
        entry("backup", "dep-c", "openai/gpt-4.1"),
    ];
    let router = Arc::new(ProxyRouter::build(parts(entries)).unwrap());
    let run = run_of(chat_request("chat"), [CHAT_TO_BACKUP, "null", "null"]);
    let script = Script::Ordinary(|hop| IS_CHAT(hop).then(rate_limited));
    let walked = walk(router, services, run, script).await;
    assert_eq!(walked.models, models(expected));
    walked.answer.unwrap();
}

#[rstest]
#[case::window_chain(TOO_LONG, ["null", CHAT_TO_BACKUP, "null"], &["chat", "backup"], true)]
#[case::window_falls_through(TOO_LONG, [CHAT_TO_BACKUP, "null", "null"], &["chat", "backup"], true)]
#[case::window_unresolved(TOO_LONG, [CHAT_TO_BACKUP, OTHER, "null"], &["chat"], false)]
#[case::policy_chain(FILTERED, ["null", "null", CHAT_TO_BACKUP], &["chat", "backup"], true)]
#[case::policy_unresolved(FILTERED, [CHAT_TO_BACKUP, "null", OTHER], &["chat"], false)]
#[case::client_fallbacks(DOWN, [r#"["backup"]"#, "null", "null"], &["chat", "chat", "backup"], true)]
#[case::window_empty(TOO_LONG, [CHAT_TO_BACKUP, "[]", "null"], &["chat"], false)]
#[case::no_chain(DOWN, ["null", "null", "null"], &["chat", "chat"], false)]
#[tokio::test]
async fn successors_follow_the_failure(
    #[case] failure: Failure,
    #[case] chains: [&str; 3],
    #[case] expected: &[&str],
    #[case] answered: bool,
) {
    let run = run_of(chat_request("chat"), chains);
    let walked = ordinary(run, failure).await;
    assert_eq!(walked.models, models(expected));
    assert_eq!(walked.answer.is_ok(), answered);
}

const UNTIL_WEB: Failure = |hop| (hop.get("model") != Some(&text("web"))).then(server_error);
const RETRY: &str = r#"[{"*":[{"timeout":2}]}]"#;
#[tokio::test]
async fn user_config_search_keeps_nested_messages_in_attempt_identity() {
    let request = r#"{"model":"primary","search_tool_name":"primary","query":"q","num_retries":0}"#;
    let list = r#"[{"model":"web","fallbacks":[{"other":[],"messages":[{"role":"user","content":"q"}]}],"context_window_fallbacks":[{}],"content_policy_fallbacks":[{}]}]"#;
    let args = serde_json::from_str(request).unwrap();
    let run = run_of(args, [list, "null", "null"]);
    let targets: Vec<FallbackTarget> = serde_json::from_str(list).unwrap();
    let key = text(&attempt_key(targets.first().unwrap()));
    let walked = ordinary(run, UNTIL_WEB).await;
    assert_eq!(walked.models, models(&["primary", "web"]));
    walked.answer.unwrap();
    let web = walked.seen.last().unwrap();
    assert_eq!(web.get("query"), Some(&text("q")));
    assert!(matches!(web.get(ATTEMPTED_TARGETS), Some(Json::List(keys)) if keys.contains(&key)));
}

const UNTIL_TIMEOUT: Failure = |request| (!request.contains_key("timeout")).then(server_error);
const PLAIN: &str = r#"[{"model":"backup","fallbacks":[{}]},{"model":"backup"}]"#;
const SECOND: Failure = |hop| (hop.get("fallback_depth") != Some(&json("2"))).then(server_error);
const OVERFLOW_CHAT: Failure = |request| TOO_LONG(request).or_else(|| UNTIL_TIMEOUT(request));
#[rstest]
#[case::skipped([r#"[{"model":"backup"},{"model":"chat"},{"timeout":2}]"#, "null", "null"], UNTIL_TIMEOUT)]
#[case::nested([r#"[{"model":"backup","fallbacks":[{"backup":[{"timeout":2}],"a":[]}]}]"#, "null", "null"], UNTIL_TIMEOUT)]
#[case::siblings([r#"[{"model":"backup","fallbacks":[]},{"model":"chat"},{"timeout":2}]"#, "null", "null"], UNTIL_TIMEOUT)]
#[case::window_wildcard([CHAT_TO_BACKUP, RETRY, "null"], |hop: &RequestMap| DOWN(hop).or_else(|| (!hop.contains_key("timeout")).then(|| dedicated("context"))))]
#[case::ordinary_wildcard([RETRY, CHAT_TO_BACKUP, "null"], OVERFLOW_CHAT)]
#[case::distinct_identity([r#"[{"model":"backup","timeout":2},{"timeout":2}]"#, "null", "null"], SECOND)]
#[case::nested_search([r#"[{"a":[],"backup":[{"timeout":2}]}]"#, r#"[{"chat":[{"model":"backup","fallbacks":[{"backup":[{"timeout":2}],"a":[]}]}]}]"#, "null"], OVERFLOW_CHAT)]
#[case::empty_then_sibling([r#"[{"model":"backup","fallbacks":[{},{"backup":["other"]}]},{"model":"backup","timeout":2}]"#, "null", "null"], UNTIL_TIMEOUT)]
#[case::plain_sibling([PLAIN, "null", "null"], SECOND)]
#[tokio::test]
async fn inherits_attempted_model(#[case] lists: [&str; 3], #[case] failure: Failure) {
    let request = serde_json::from_str(r#"{"model":"chat","num_retries":0}"#).unwrap();
    let run = run_of(request, lists);
    let fields = JsonObject::from([(REGULAR.to_owned(), run.fallbacks.clone())]);
    let scope = Context::current_with_value(SearchChains(fields));
    let walked = ordinary(run, failure).with_context(scope).await;
    walked.answer.unwrap();
    assert_eq!(walked.models, models(&["chat", "backup", "backup"]));
    let timeout = (lists.first() != Some(&PLAIN)).then(|| json("2"));
    assert_eq!(walked.seen.last().unwrap().get("timeout"), timeout.as_ref());
}

#[rstest]
#[case::bad_target(r#"[{"chat":["backup",42]}]"#, &["chat"])]
#[case::bad_list(r#"[{"chat":"backup"}]"#, &["chat"])]
#[case::bad_nested(r#"[{"model":"backup","fallbacks":[{"backup":[42]}]}]"#, &["chat","backup"])]
#[case::successful_sibling(r#"[{"model":"backup","fallbacks":[{"backup":[42]}]},{"model":"b","timeout":2}]"#, &["chat","backup"])]
#[case::invalid_nested_field(r#"[{"model":"backup","fallbacks":false},{"model":"b","timeout":2}]"#, &["chat","backup"])]
#[tokio::test]
async fn selected_invalid_list(#[case] list: &str, #[case] expected: &[&str]) {
    let request = serde_json::from_str(r#"{"model":"chat","num_retries":0}"#).unwrap();
    let run = run_of(request, [list, "null", "null"]);
    let walked = ordinary(run, UNTIL_TIMEOUT).await;
    assert_eq!(walked.models, models(expected));
    let error = walked.answer.err().unwrap();
    assert_eq!(error.class.metadata().status_code, 400);
    assert!(error.to_string().contains("fallbacks"));
}

#[rstest]
#[case::empty_before_match(r#"[{},{"primary":["web"]}]"#, "{}")]
#[case::later_group_reaches_empty(r#"[{"tier":["web"]},{}]"#, r#"{"model_group":"tier"}"#)]
#[tokio::test]
async fn empty_lookup_preserves_failure(#[case] list: &str, #[case] metadata: &str) {
    let mut request = chat_request("primary");
    request.insert("num_retries".to_owned(), json("0"));
    request.insert("metadata".to_owned(), json(metadata));
    let run = run_of(request, [list, "null", "null"]);
    let walked = ordinary(run, |_| Some(rate_limited())).await;
    assert_eq!(walked.models, models(&["primary"]));
    let error = walked.answer.err().unwrap();
    assert_eq!(error.class.metadata().status_code, 429);
}

#[tokio::test]
async fn mock_fallback_hides_api_key() {
    let args = r#"{"model":"chat","mock_testing_fallbacks":true,"disable_fallbacks":true}"#;
    let list = json(r#"[{"model":"backup","api_key":"private-override"}]"#);
    let run = fallback_run(serde_json::from_str(args).unwrap(), list);
    let message = ordinary(run, DOWN).await.answer.unwrap_err().to_string();
    assert!(message.contains("Fallbacks="));
    assert!(!message.contains("private-override"));
}

fn assert_attempt_metadata(attempt: &RequestMap, bucket: Option<&str>) {
    assert!(!attempt.contains_key("disable_fallbacks"));
    if let Some(key) = bucket {
        let fields = object(attempt, key);
        assert_eq!(fields.get("_disable_fallbacks"), Some(&Json::Bool(true)));
    } else {
        assert!(!attempt.contains_key("metadata"));
        assert!(!attempt.contains_key("litellm_metadata"));
    }
}
#[rstest]
#[case::no_metadata(None)]
#[case::metadata(Some("metadata"))]
#[case::litellm_metadata(Some("litellm_metadata"))]
#[tokio::test]
async fn disabled_fallbacks_raise_the_failure(#[case] bucket: Option<&str>) {
    let mut request = chat_request("chat");
    if let Some(key) = bucket {
        request.insert(key.to_owned(), Json::Object(JsonObject::new()));
    }
    request.insert(String::from("disable_fallbacks"), Json::Bool(true));
    let run = run_of(request, [CHAT_TO_BACKUP, "null", "null"]);
    let walked = ordinary(run, DOWN).await;
    assert_eq!(walked.models, models(&["chat", "chat"]));
    assert_attempt_metadata(walked.seen.first().unwrap(), bucket);
    assert_attempt_metadata(walked.seen.last().unwrap(), bucket);
    let error = walked.answer.err().unwrap();
    assert_eq!(error.to_string(), "the deployment is down");
    assert!(matches!(error.class, ErrorClass::InternalServer(_)));
}

#[rstest]
#[case::enabled(Json::Bool(false))]
#[case::defaulted(Json::Null)]
#[tokio::test]
async fn stale_flags_allow_fallbacks(#[case] control: Json) {
    let mut request = chat_request("chat");
    request.insert(String::from("disable_fallbacks"), control);
    let stale = json(r#"{"_disable_fallbacks":true}"#);
    request.insert("metadata".to_owned(), stale);
    let run = run_of(request, [CHAT_TO_BACKUP, "null", "null"]);
    let walked = ordinary(run, DOWN).await;
    assert_eq!(walked.models, models(&["chat", "chat", "backup"]));
    walked.answer.unwrap();
}

// the hop a fallback starts carries every key the walk already tried, so the next content-policy gate can read it
#[tokio::test]
async fn fallback_hops_carry_attempted_targets() {
    let run = run_of(chat_request("chat"), [CHAT_TO_BACKUP, "null", "null"]);
    let walked = ordinary(run, DOWN).await;
    assert_eq!(walked.models, models(&["chat", "chat", "backup"]));
    let first = walked.seen.first().unwrap();
    assert!(!first.contains_key(ATTEMPTED_TARGETS));
    let hop = walked.seen.last().unwrap();
    assert_eq!(hop.get(ATTEMPTED_TARGETS), Some(&json(r#"["chat"]"#)));
}

const BACKUP_DOWN: Failure =
    |request| (request.get("model") == Some(&text("backup"))).then(server_error);
// a mid-stream fallback re-enters the walk with its hop's request: the tried groups stay tried and chat's chain still resolves
#[tokio::test]
async fn reentered_hops_keep_the_walk() {
    let entries = vec![
        entry("chat", "dep-a", "openai/gpt-4o"),
        entry("chat", "dep-b", "openai/gpt-4o-mini"),
        entry("backup", "dep-c", "openai/gpt-4.1"),
        entry("backup", "dep-d", "openai/gpt-4.1-mini"),
        entry("third", "dep-e", "openai/gpt-4.1-nano"),
    ];
    let router = Arc::new(ProxyRouter::build(parts(entries)).unwrap());
    let chains = [r#"[{"chat":["backup","third"]}]"#, "null", "null"];
    let first_run = run_of(chat_request("chat"), chains);
    let down = Script::Ordinary(DOWN);
    let first = walk(Arc::clone(&router), Arc::new(Services), first_run, down).await;
    assert_eq!(first.models, models(&["chat", "chat", "backup"]));
    let hop = first.seen.last().unwrap().clone();
    let fail = Script::Ordinary(BACKUP_DOWN);
    let walked = walk(router, Arc::new(Services), run_of(hop, chains), fail).await;
    assert_eq!(walked.models, models(&["backup", "backup", "third"]));
    let third = walked.seen.last().unwrap();
    let attempts = json(r#"["backup","chat"]"#);
    assert_eq!(third.get(ATTEMPTED_TARGETS), Some(&attempts));
    walked.answer.unwrap();
}

fn ordered_router(group: &str, in_model_info: bool) -> Arc<ProxyRouter> {
    let deployment = |id, level| {
        let mut model = entry(group, id, "openai/gpt-4o");
        if !in_model_info {
            return ordered(model, level);
        }
        let info = &mut model.model_info;
        info.insert("order".to_owned(), json_number(level));
        model
    };
    let entries = vec![deployment("dep-a", 1), deployment("dep-b", 2)];
    Arc::new(ProxyRouter::build(parts(entries)).unwrap())
}

fn nested(inner: &str) -> Json {
    let wire = format!(r#"[{{"model":"backup","fallbacks":{inner}}},{{"model":"web"}}]"#);
    json(&wire)
}

const HIGHER: &str = r#"[{"primary":["backup","web"]},{}]"#;
const ORDER: Option<&str> = Some("_target_order");
const AT_LAST: &str = r#"[{"primary":[{"model":"backup","_target_order":2},"web"]},{}]"#;
const ELIGIBLE: &str =
    r#"[{"primary":[{"model":"backup","_target_order":2,"fallbacks":[]},"web"]}]"#;

#[rstest]
#[case::empty_object((nested("[{}]"), 5), None)]
#[case::miss((nested(OTHER), 5), ORDER)]
#[case::empty_match((nested(r#"[{"backup":[]},{"primary":[]}]"#), 5), ORDER)]
#[case::exact_before_empty((nested(r#"[{"backup":[]},{"primary":[]},{}]"#), 5), ORDER)]
#[case::higher((json(HIGHER), 5), None)]
#[case::exhausted((json(AT_LAST), 5), None)]
#[case::eligible((json(ELIGIBLE), 5), Some(EXCLUDED_IDS))]
#[case::depth_limit((json(HIGHER), 1), None)]
#[tokio::test]
async fn nested_lookup_before_orders(#[case] plan: (Json, u8), #[case] retry: Option<&str>) {
    let (list, depth) = plan;
    let router = ordered_router("backup", false);
    install_applied(&router, &[("enable_weighted_failover", "true")]);
    let wire = r#"{"model":"primary","num_retries":0,"include_fallback_errors":true}"#;
    let mut args: RequestMap = serde_json::from_str(wire).unwrap();
    args.insert("max_fallbacks".to_owned(), json_number(depth));
    let run = fallback_run(args, list);
    let walked = walk(router, Arc::new(Services), run, Script::Ordinary(SECOND)).await;
    let Json::Object(body) = walked.answer.unwrap() else {
        panic!("missing response");
    };
    if let Some(key) = retry {
        assert_eq!(walked.models, models(&["primary", "backup", "backup"]));
        assert!(walked.seen.last().unwrap().contains_key(key));
        return;
    }
    assert_eq!(walked.models, models(&["primary", "backup", "web"]));
    let headers = object(&object(&body, "_hidden_params"), "additional_headers");
    let [_, error]: [_; 2] = fallback_errors_from_headers(&headers).try_into().unwrap();
    let message = text("generator raised StopIteration");
    assert_eq!(error.get("message"), Some(&message));
    assert_eq!(error.get("type"), Some(&text("RuntimeError")));
    assert_eq!(error.get("param"), Some(&Json::Null));
    assert_eq!(error.get("code"), Some(&Json::Null));
}

#[rstest]
#[tokio::test]
async fn order_levels_run_before_the_chain(#[values(false, true)] in_model_info: bool) {
    let router = ordered_router("chat", in_model_info);
    let run = run_of(chat_request("chat"), [CHAT_TO_BACKUP, "null", "null"]);
    let script = Script::Ordinary(|hop| (!hop.contains_key("_target_order")).then(server_error));
    let walked = walk(router, Arc::new(Services), run, script).await;
    assert_eq!(walked.models, models(&["chat", "chat", "chat"]));
    let level = walked.seen.last().unwrap().get("_target_order");
    assert_eq!(level, Some(&json("2")));
    walked.answer.unwrap();
}

#[rstest]
#[case::fallbacks([r#"{"chat":"backup"}"#, "null", "null"], "fallbacks")]
#[case::window(["null", r#""backup""#, "null"], "context_window_fallbacks")]
#[case::policy(["null", "null", "3"], "content_policy_fallbacks")]
#[case::direct_model([r#"[{"model":42}]"#, "null", "null"], "fallbacks")]
#[tokio::test]
async fn malformed_chains_are_bad_requests(#[case] chains: [&str; 3], #[case] field: &str) {
    let run = run_of(chat_request("chat"), chains);
    let walked = ordinary(run, BACKUP_DOWN).await;
    assert!(walked.models.is_empty());
    let error = walked.answer.err().unwrap();
    assert_eq!(error.class.metadata().status_code, 400);
    let message = format!("{field} is not a valid fallback list");
    assert!(error.to_string().starts_with(&message));
}

#[tokio::test(start_paused = true)]
async fn deadline_uses_injected_start() {
    let mut adapter = cooled_walk(two_deployments(), Arc::new(Services));
    let start = Instant::now();
    Arc::get_mut(&mut adapter.config).unwrap().calls.clock = Box::new(move || start);
    advance(Duration::from_secs(30)).await;
    let plan = adapter.timeout_plan(&AppliedSettings::default()).unwrap();
    let remaining = plan.remaining(Instant::now().into_std()).unwrap();
    assert_eq!(remaining, Duration::from_secs(570));
}

#[tokio::test(start_paused = true)]
async fn fallback_deadline_uses_the_retry_clock() {
    let adapter = cooled_walk(two_deployments(), Arc::new(Services));
    advance(Duration::from_secs(3600)).await;
    let plan = adapter.timeout_plan(&AppliedSettings::default()).unwrap();
    let remaining = plan.remaining(Instant::now().into_std()).unwrap();
    assert_eq!(remaining, Duration::from_secs(600));
}

#[test]
fn fallback_deadline_preserves_the_typed_timeout_cause() {
    let mut adapter = cooled_walk(two_deployments(), Arc::new(Services));
    Arc::get_mut(&mut adapter.config).unwrap().timeouts.timeout = Seconds(f64::MAX);
    let settings = AppliedSettings::default();
    let error = adapter.timeout_plan(&settings).unwrap_err();
    assert!(error.source().is_some());
    let cause = error.routing_timeout.as_deref();
    assert!(matches!(cause, Some(TimeoutError::OutOfRange { .. })));
}

#[test]
fn descending_overrides_reuse_all_orders() {
    let mut cache = OrderCache::default();
    let deployments = [Some(3), Some(1), Some(2), Some(2), None];
    let orders = ["3", "2", "1"].map(|value| integer(&json(value)));
    let [last, middle, first] = orders.map(|order| cache.remaining("chat", &deployments, order));
    assert!(Arc::ptr_eq(&last.levels, &middle.levels));
    assert!(Arc::ptr_eq(&middle.levels, &first.levels));
    assert_eq!(last.levels.len(), 3);
    assert_eq!([last.offset, middle.offset, first.offset], [3, 2, 1]);
    assert!(matches_suffix(&first, "chat", [2, 3]));
}

#[test]
fn ordered_hops_share_storage() {
    let mut cache = OrderCache::default();
    let levels = [Some(2), Some(4), Some(7)];
    let first = cache.remaining("web", &levels, Some(1));
    let second = cache.remaining("web", &levels, None);
    assert!(Arc::ptr_eq(&first.levels, &second.levels));
    assert_eq!(first.levels.len(), 3);
    assert_eq!(first.offset, 0);
    assert_eq!(second.offset, 1);
    assert!(matches_suffix(&second, "web", [4, 7]));
    let third = cache.remaining("web", &levels, Some(4));
    assert!(Arc::ptr_eq(&first.levels, &third.levels));
    assert_eq!(third.offset, 2);
}

#[test]
fn changed_order_levels_keep_the_previous_hops_intact() {
    let mut cache = OrderCache::default();
    let original = cache.remaining("web", &[Some(2), Some(5)], Some(1));
    let updated = cache.remaining("web", &[Some(2), Some(6)], Some(1));
    assert_eq!(updated.offset, 0);
    assert!(matches_suffix(&original, "web", [2, 5]));
    assert!(matches_suffix(&updated, "web", [2, 6]));
}

#[test]
fn wildcard_groups_share_the_same_target_storage() {
    let list = r#"[{"*":[{"model":"a","messages":["hello"]},"b","c"]}]"#;
    let source = walk_source(&run_of(chat_request("chat"), [list, "null", "null"]));
    let tables = NameTables::new(&source.snapshot);
    let entries = source.chains.fallbacks.as_deref();
    let attempts = AttemptedTargets::default();
    let targets = |group: &str| resolve(entries, &[group], &tables.names(), &attempts).targets();
    let initial = targets("chat");
    assert_eq!(initial.len(), 3);
    assert!(Arc::ptr_eq(&initial, &targets("a")));
    let View::Present(_, rows, ..) = entries else {
        panic!("missing wildcard");
    };
    assert!(Arc::ptr_eq(&initial, rows[0].1.get().unwrap()));
    assert_eq!(initial[0].as_ref().unwrap().1, json("{}"));
}

const LEVELS: i64 = 64;

fn matches_suffix<I>(hop: &Ordered, model: &str, orders: I) -> bool
where
    I: IntoIterator<Item = i64>,
{
    let actual = hop
        .targets()
        .map(|target| serde_json::to_string(&target).unwrap());
    let expected = orders
        .into_iter()
        .map(|level| format!(r#"{{"model":"{model}","_target_order":{level}}}"#));
    actual.eq(expected)
}

fn assert_storage(cache: &OrderCache, held: &[Ordered]) {
    // Destructure all storage so a new backing store cannot escape the count.
    let OrderCache { groups } = cache;
    let mut allocations = BTreeMap::new();
    for array in groups.keys().chain(groups.values()) {
        allocations.insert(array.as_ptr(), array.len());
    }
    for Ordered {
        levels,
        model,
        offset,
    } in held
    {
        assert!(!model.is_empty());
        assert!(*offset <= levels.len());
        allocations.insert(levels.as_ptr(), levels.len());
    }
    assert_eq!(allocations.len(), 1);
    let slots: usize = allocations.values().sum();
    let limit = 8_usize.saturating_mul(usize::try_from(LEVELS).unwrap());
    assert!(slots.saturating_add(held.len()) <= limit);
}

#[test]
fn order_cache_bound() {
    let mut cache = OrderCache::default();
    let mut deployments: Vec<_> = (1..=LEVELS)
        .rev()
        .flat_map(|level| [Some(level), None, Some(level)])
        .collect();
    deployments.rotate_left(17);
    let aliases: Vec<_> = (1..=LEVELS).map(|id| format!("alias-{id}")).collect();
    let mut held: Vec<_> = aliases
        .iter()
        .map(|alias| cache.remaining(alias, &deployments, Some(LEVELS)))
        .collect();
    assert_eq!(held.iter().flat_map(Ordered::targets).count(), 0);
    assert_storage(&cache, &held);
    let previous = LEVELS.saturating_sub(1);
    let alias = aliases.first().unwrap();
    let retries = aliases
        .iter()
        .map(|name| (name, previous))
        .chain((1..=LEVELS).rev().map(|current| (alias, current)));
    let start = held.len();
    held.extend(
        retries
            .clone()
            .map(|(name, current)| cache.remaining(name, &deployments, Some(current))),
    );
    assert_eq!(held.len(), aliases.len().saturating_mul(3));
    assert_storage(&cache, &held);
    let mut results = held.iter().skip(start).zip(retries);
    assert!(results.all(|(hop, (name, current))| {
        let start_order = current.saturating_add(1);
        matches_suffix(hop, name, start_order..=LEVELS)
    }));
}

#[rstest]
#[case::none(&[None])]
#[case::one(&[Some(2), None, Some(2)])]
fn single_level_has_no_retry(#[case] deployments: &[Option<i64>]) {
    let mut cache = OrderCache::default();
    let hop = cache.remaining("web", deployments, Some(0));
    assert_eq!(hop.targets().count(), 0);
}

const FIRST: &str = r#"["missing",{"tags":["web"],"model":"web"}]"#;
const LATER: &str = r#"["missing",{"model":"web","tags":["web"]}]"#;
const OVERRIDES: &str = r#"[{"tags":["web"],"model":"other"},{"model":"b","messages":[{"role":"user","content":"q"}]}]"#;

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Absent,
    Unresolved,
    LookupFailed,
    Direct,
    Specific,
    Generic,
}

fn bound<'list, I>(targets: I, model: &str) -> Json
where
    I: Iterator<Item = &'list Candidate>,
{
    let mut current = model.to_owned();
    let items = targets.map(|item| {
        let candidate = item.as_ref().unwrap();
        let target = bind_target(&candidate.0, &current);
        target_model_group(&target).clone_into(&mut current);
        if matches!(candidate.1, Json::Text(_)) {
            return text(&current);
        }
        let mut fields = RequestMap::new();
        apply_target(&mut fields, &target).unwrap();
        Json::Object(fields)
    });
    Json::List(items.collect())
}

fn selected(lists: &ParsedChains, key: &str, groups: &[&str], tables: &NameTables) -> (Mode, Json) {
    let model = *groups.last().unwrap();
    if lists.client_format {
        let view = lists.fallbacks.as_deref();
        assert!(matches!(view, View::Present(_, raw, ..) if raw.iter().all(|row| row.0.is_none())));
        let direct = ParsedChains::client_targets(view);
        return (Mode::Direct, bound(direct.iter(), model));
    }
    let chain = match key {
        WINDOW => &lists.context_window,
        POLICY => &lists.content_policy,
        _ => &lists.fallbacks,
    };
    let names = tables.names();
    let attempts = AttemptedTargets::default();
    let state = resolve(chain.as_deref(), groups, &names, &attempts);
    let found = match state.attempted_by(Some(&attempts)) {
        ChainState::Absent => return (Mode::Absent, Json::Null),
        ChainState::Unresolved => return (Mode::Unresolved, Json::Null),
        ChainState::Resolved(found) => found,
    };
    if matches!(found.targets.as_ref(), [Err(InvalidList(None))]) {
        return (Mode::LookupFailed, Json::Null);
    }
    let entries = chain.as_deref().unwrap_or_default();
    let matched = resolve_for_lookup_groups(entries, groups, &names).unwrap();
    let mode = if matched.generic { Generic } else { Specific };
    (mode, bound(found.targets.iter(), model))
}

const MESSAGES: &str = r#"["web",{"messages":[{"role":"user","content":"q"}],"model":"other"}]"#;
const FIRST_EXACT: &str = r#"["a",{"primary":["b"]},{"primary":["c"]},"d"]"#;
const LAST_NAME: &str = r#"["a","b",{"gpt-4":["c"]},{"*":["d"]}]"#;
const STRIPPED: &str = r#"[{"gpt-4":["a"]},{"gpt-4":["b"]},{"*":["c"]}]"#;
const WEB: (Mode, &str) = (Specific, r#"["web"]"#);
const BACKUP: (Mode, &str) = (Specific, r#"["b"]"#);
const UNRESOLVED: (Mode, &str) = (Mode::Unresolved, "null");
const NAMES: &str = r#"["a","b"]"#;
const REGULAR: &str = "fallbacks";
const WINDOW: &str = "context_window_fallbacks";
const POLICY: &str = "content_policy_fallbacks";
const GROUP_MAP: &str =
    r#"[{"primary":["a",{"model":"b","messages":[{"role":"user","content":"q"}]}]}]"#;
const GROUP_TARGETS: &str = r#"["a",{"model":"b","messages":[{"role":"user","content":"q"}]}]"#;
#[rstest]
#[case::absent("primary", REGULAR, "null", (Mode::Absent, "null"))]
#[case::empty_list("primary", REGULAR, "[]", UNRESOLVED)]
#[case::names("primary", REGULAR, NAMES, (Mode::Direct, NAMES))]
#[case::overrides("tags", REGULAR, OVERRIDES, (Mode::Direct, OVERRIDES))]
#[case::timeout_only("primary", REGULAR, r#"[{"timeout":2}]"#, (Mode::Direct, r#"[{"model":"primary","timeout":2}]"#))]
#[case::one_override("primary", REGULAR, r#"[{"model":"a"},{"tags":["web"]}]"#, (Mode::Direct, r#"[{"model":"a"},{"model":"a","tags":["web"]}]"#))]
#[case::list_param("model", REGULAR, r#"[{"model":["web"]}]"#, WEB)]
#[case::group_map("primary", REGULAR, GROUP_MAP, (Specific, GROUP_TARGETS))]
#[case::no_match("primary", REGULAR, r#"[{"other":["a"]}]"#, UNRESOLVED)]
#[case::first_key("tags", REGULAR, FIRST, WEB)]
#[case::later_key("tags", REGULAR, LATER, (Specific, r#"["missing"]"#))]
#[case::unmatched_object("primary", REGULAR, r#"["web",{"model":"missing"}]"#, WEB)]
#[case::unmatched_messages("primary", REGULAR, MESSAGES, WEB)]
#[case::two_groups("primary", REGULAR, r#"[{"z":["a"],"primary":["b"]}]"#, UNRESOLVED)]
#[case::first_exact("primary", REGULAR, FIRST_EXACT, BACKUP)]
#[case::empty_after_exact("primary", REGULAR, r#"[{"primary":["web"]},{}]"#, WEB)]
#[case::exact_empty("primary", REGULAR, r#"["a",{"primary":[]},{"*":["b"]}]"#, (Specific, "[]"))]
#[case::last_name("openai/gpt-4", REGULAR, LAST_NAME, BACKUP)]
#[case::stripped("openai/gpt-4", REGULAR, STRIPPED, BACKUP)]
#[case::prefixed("gpt-4", REGULAR, r#"[{"*":["a"]},{"openai/gpt-4":["b"]}]"#, BACKUP)]
#[case::wildcard("primary", REGULAR, r#"[{"*":["a"]},{"*":["b"]}]"#, (Generic, r#"["b"]"#))]
#[case::later_group("tier primary", REGULAR, r#"[{"*":["a"]},{"primary":["b"]}]"#, BACKUP)]
#[case::early_name("tier primary", REGULAR, r#"["a",{"primary":["b"]}]"#, (Specific, r#"["a"]"#))]
#[case::window("tags", WINDOW, r#"[{"tags":["web"],"model":"other"}]"#, WEB)]
#[case::policy("primary", POLICY, NAMES, BACKUP)]
#[case::late_parameter("a", REGULAR, r#"[{"tags":["a"]},{"timeout":0}]"#, (Mode::Direct, r#"[{"model":"a","tags":["a"]},{"model":"a","timeout":0}]"#))]
#[case::empty_other_group("tier primary", REGULAR, r#"[{"tier":["web"]},{}]"#, (Mode::LookupFailed, "null"))]
#[case::window_first("tags", WINDOW, FIRST, WEB)]
#[case::window_later("tags", WINDOW, LATER, (Specific, r#"["missing"]"#))]
#[case::policy_first("tags", POLICY, FIRST, WEB)]
#[case::policy_later("tags", POLICY, LATER, (Specific, r#"["missing"]"#))]
fn request_fallbacks(
    #[case] lookup: &str,
    #[case] field: &str,
    #[case] wire: &str,
    #[case] result: (Mode, &str),
) {
    let groups: Vec<_> = lookup.split_whitespace().collect();
    let model = *groups.last().unwrap();
    let fields = [REGULAR, WINDOW, POLICY].map(|key| if key == field { wire } else { "null" });
    let source = walk_source(&run_of(chat_request(model), fields));
    let tables = NameTables::new(&source.snapshot);
    let expected = (result.0, json(result.1));
    let inspect = |chains: &ParsedChains| selected(chains, field, &groups, &tables);
    assert_eq!(inspect(&source.chains), expected);
    let original = format!(r#"{{"router_settings_override":{{"{field}":{wire}}}}}"#);
    let scope = SearchChains(serde_json::from_str(&original).unwrap());
    let _guard = Context::current_with_value(scope).attach();
    let merged = fields.map(|value| if value == FIRST { LATER } else { value });
    let routed = ParsedChains::new(&run_of(chat_request(model), merged)).unwrap();
    assert_eq!(inspect(&routed), expected);
    let mut nested = NestedChains::default();
    let mut chains = ParsedChains::new(&run_of(chat_request(model), ["null"; 3])).unwrap();
    let mut targets = Arc::default();
    let mut request = chat_request(model);
    let reverse = match wire {
        FIRST => Some((LATER, "missing")),
        LATER => Some((FIRST, "web")),
        _ => None,
    };
    if let Some((other, answer)) = reverse {
        request.insert(field.to_owned(), json(other));
        nested.apply(&mut chains, &mut targets, &request).unwrap();
        let prior = (Specific, Json::List(models(&[answer])));
        assert_eq!(inspect(&chains), prior);
    }
    request.insert(field.to_owned(), json(wire));
    nested.apply(&mut chains, &mut targets, &request).unwrap();
    assert_eq!(inspect(&chains), expected);
    if chains.client_format {
        assert_eq!(bound(targets.iter(), model), expected.1);
    }
}

#[test]
fn nested_list_shared_by_models() {
    let names = Json::List((0..64_u8).map(|id| text(&format!("model-{id}"))).collect());
    let mut cache = NestedChains::default();
    let mut request = chat_request("chat");
    request.insert(REGULAR.to_owned(), names);
    let mut chains = ParsedChains::new(&run_of(request.clone(), ["null"; 3])).unwrap();
    let held: Vec<_> = (0..64_u8)
        .map(|id| {
            request.insert("model".to_owned(), text(&format!("model-{id}")));
            let mut targets = Arc::default();
            cache.apply(&mut chains, &mut targets, &request).unwrap();
            targets
        })
        .collect();
    let first = held.first().unwrap();
    assert_eq!(first.len(), 64);
    assert!(held.iter().all(|list| Arc::ptr_eq(first, list)));
}

#[test]
fn inherited_models_share_storage() {
    let long = "m".repeat(8192);
    let mut run = run_of(chat_request("chat"), ["null"; 3]);
    let first = json(&format!(r#"{{"model":"{long}"}}"#));
    let rest = (1..=64_u8).map(|id| json(&format!(r#"{{"timeout":{id}}}"#)));
    run.fallbacks = Json::List(iter::once(first).chain(rest).collect());
    let parsed = ParsedChains::new(&run).unwrap();
    assert!(parsed.client_format);
    let view = parsed.fallbacks.as_deref();
    let View::Present(keys, entries, ..) = view else {
        panic!("missing list");
    };
    let targets = ParsedChains::client_targets(view);
    assert_eq!(targets.len(), 65);
    let names = keys.iter().map(|key| match key {
        FallbackChainEntry::Target(target) => target_model_group(target).len(),
        FallbackChainEntry::Group(_) => panic!("expected direct target"),
    });
    assert_eq!(names.sum::<usize>(), long.len());
    let stored = entries
        .iter()
        .flat_map(|(_, cell)| cell.get().unwrap().iter());
    let models = stored
        .chain(targets.iter())
        .map(|item| target_model_group(&item.as_ref().unwrap().0).len());
    assert_eq!(models.sum::<usize>(), long.len().saturating_mul(2));
    assert_cursor_storage(&targets, &long);
}

fn assert_cursor_storage(targets: &[Candidate], model: &str) {
    let mut held = vec![Arc::<Mutex<Cursor>>::default()];
    for item in targets {
        let parent = held.last().unwrap();
        let target = bind_target(&item.as_ref().unwrap().0, &lock(parent).0);
        let mut request = RequestMap::new();
        apply_target(&mut request, &target).unwrap();
        let next = Cursor::advance(parent, &mut request);
        held.push(next);
    }
    let root = Arc::clone(&lock(held.first().unwrap()).0);
    assert_eq!(root.as_ref(), model);
    assert!(held.iter().all(|hop| Arc::ptr_eq(&lock(hop).0, &root)));
}
