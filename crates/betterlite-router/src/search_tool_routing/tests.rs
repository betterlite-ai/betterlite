#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::convert::Infallible;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::Settings;
use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_error::error::{ErrorClass, ErrorContext, class_message};
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use rand::{Rng, TryRng};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::Level;
use tracing::subscriber::DefaultGuard;
use tracing::subscriber::set_default;

use crate::fallback_attempts::engine::{
    FailedHop, FallbackRun, FallbackSuccessors, RetrySettings, Walk,
};
use crate::fallback_attempts::error::FallbackError;
use crate::fallback_attempts::hops::HopSource;
use crate::fallback_plans::chains::ProviderNames;
use crate::model_catalog_lookup::alias::AliasMap;
use crate::retry_policy::backoff::BackoffSettings;
use crate::retry_policy::policy::RetryPolicies;
use crate::router_core::headers::Response;
use crate::router_predicates::JsonMap;
use crate::routing_timeouts::plan::TimeoutPlan;
use crate::routing_timeouts::seconds::Seconds;
use crate::search_tool_routing::attempt::{
    SearchAttempt, SearchCall, SearchSource, select_attempt,
};
use crate::search_tool_routing::entry::{
    SearchToolEntry, SearchToolList, SearchToolParams, search_tools_from_value,
};
use crate::search_tool_routing::error::{SearchRunError, SearchToolRoutingError};
use crate::search_tool_routing::run::{SearchRoute, run_search_with_fallbacks};

mod secrets;

const CATALOG: &str = r#"{"gpt-4": {"litellm_provider": "openai"}}"#;
const API_KEY: &str = "tool-key-0123456789";
const BACKOFF: BackoffSettings = BackoffSettings {
    initial_retry_delay: 0.5,
    max_retry_delay: 8.0,
    jitter: 0.75,
    min_timeout: 0.0,
};

// one wire-shaped JSON value, parsed the way the configuration crates see it
fn json(source: &str) -> Json {
    serde_json::from_str(source).unwrap()
}

fn fields(pairs: &[(&str, Json)]) -> JsonMap {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

fn entry(name: &str, provider: &str, extra: &[(&str, Json)]) -> SearchToolEntry {
    SearchToolEntry {
        search_tool_id: None,
        search_tool_name: Some(name.to_owned()),
        litellm_params: SearchToolParams {
            search_provider: Some(provider.to_owned()),
            api_key: None,
            api_base: None,
            extra: fields(extra),
        },
        search_tool_info: None,
    }
}

// _async_get_healthy_deployments has no deployment list for a search tool name: no fallbacks either
struct NoFallbacks;

#[async_trait]
impl FallbackSuccessors for NoFallbacks {
    async fn fallback_after_failure<S, R>(
        &mut self,
        _source: &mut S,
        _walk: &mut Walk<'_, '_>,
        failed: FailedHop<'_>,
        _random: &mut R,
    ) -> Result<Response, FallbackError>
    where
        S: HopSource + Send,
        R: Rng + Send,
    {
        Err(failed.error)
    }
}

fn answer() -> Response {
    Response::Object(JsonObject::new())
}

fn failure(message: &str) -> ErrorClass {
    ErrorClass::InternalServer(Box::new(ErrorContext {
        message: message.to_owned(),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }))
}

// one search call's scripted answer, and the credentials and parameters it was handed
#[derive(Debug, Clone)]
struct Recorded {
    provider: String,
    api_key: Option<String>,
    api_base: Option<String>,
    params: JsonMap,
}

struct FakeSearch {
    answers: Mutex<VecDeque<Result<Response, ErrorClass>>>,
    calls: Mutex<Vec<Recorded>>,
}

impl FakeSearch {
    fn answering(answers: Vec<Result<Response, ErrorClass>>) -> Self {
        Self {
            answers: Mutex::new(VecDeque::from(answers)),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn recorded(&self) -> Vec<Recorded> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl SearchCall for FakeSearch {
    async fn call(&self, attempt: SearchAttempt) -> Result<Response, ErrorClass> {
        self.calls.lock().unwrap().push(Recorded {
            provider: attempt.search_provider,
            api_key: attempt.api_key.map(|key| key.expose_secret().to_owned()),
            api_base: attempt.api_base,
            params: attempt.params,
        });
        self.answers
            .lock()
            .unwrap()
            .pop_front()
            .expect("every search call is scripted")
    }
}

// every draw returns the value the test picked, so the selection is reproducible
struct Fixed {
    value: u32,
}

impl TryRng for Fixed {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        Ok(self.value)
    }

    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        Ok(u64::from(self.value))
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Infallible> {
        dst.fill(0);
        Ok(())
    }
}

// one draw per attempt, in the order the test scripts them
struct Draws {
    values: VecDeque<u32>,
}

impl TryRng for Draws {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        Ok(self
            .values
            .pop_front()
            .expect("the test scripts every draw"))
    }

    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        Ok(u64::from(
            self.values
                .pop_front()
                .expect("the test scripts every draw"),
        ))
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Infallible> {
        dst.fill(0);
        Ok(())
    }
}

struct Tables {
    catalog: ModelCatalog,
    names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    environment: BTreeMap<String, String>,
    registry: JSONProviderRegistry,
}

impl Tables {
    fn load() -> Self {
        Self {
            catalog: ModelCatalog::parse(CATALOG.as_bytes(), UnknownFields::Reject).unwrap(),
            names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            environment: BTreeMap::new(),
            registry: JSONProviderRegistry::load(),
        }
    }

    fn provider_names(&self) -> ProviderNames<'_> {
        ProviderNames {
            catalog: &self.catalog,
            known_model_names: &self.names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: &self.registry,
        }
    }
}

struct Harness {
    tables: Tables,
    settings: Settings,
    plan: TimeoutPlan,
    policies: RetryPolicies,
    router_num_retries: i64,
}

impl Harness {
    fn new(router_num_retries: i64) -> Self {
        let started = Instant::now();
        Self {
            tables: Tables::load(),
            settings: Settings {
                fallbacks: Vec::new(),
                context_window_fallbacks: Vec::new(),
                content_policy_fallbacks: Vec::new(),
                max_fallbacks: 5,
                expose_router_debug_in_errors: false,
            },
            plan: TimeoutPlan {
                deadline: started
                    .into_std()
                    .checked_add(Duration::from_secs(600))
                    .unwrap(),
                attempt: Seconds(600.0_f64),
                stream: None,
                cancellation: CancellationToken::new(),
            },
            policies: RetryPolicies::default(),
            router_num_retries,
        }
    }

    async fn run<F, D, R>(
        &self,
        route: SearchRoute<'_, F>,
        call_params: JsonMap,
        successors: &mut D,
        random: &mut R,
    ) -> Result<Response, SearchRunError>
    where
        F: SearchCall + Send + Sync + ?Sized,
        D: FallbackSuccessors,
        R: Rng + Send,
    {
        let names = self.tables.provider_names();
        let retry = RetrySettings {
            router_num_retries: self.router_num_retries,
            policies: &self.policies,
            backoff: BACKOFF,
            plan: &self.plan,
        };
        let run = FallbackRun {
            settings: &self.settings,
            names: &names,
            retry,
            access: None,
            budget: None,
            caller: None,
            observers: &[],
            cooldown: None,
        };
        run_search_with_fallbacks(route, call_params, &run, successors, random).await
    }
}

fn route<'route>(
    list: &'route SearchToolList,
    search: &'route FakeSearch,
    aliases: &'route AliasMap,
) -> SearchRoute<'route, FakeSearch> {
    SearchRoute {
        list,
        search,
        aliases,
    }
}

#[derive(Clone)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn messages(&self) -> String {
        let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = text
            .lines()
            .map(|line| line.split_once(": ").map_or(line, |(_, message)| message))
            .collect();
        lines.join("|")
    }
}

fn capture_logs() -> (Captured, DefaultGuard) {
    let captured = Captured(Arc::new(Mutex::new(Vec::new())));
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .with_max_level(Level::DEBUG)
        .finish();
    (captured, set_default(subscriber))
}

#[test]
fn selection_matching_returns_every_entry_in_list_order() {
    let mut first = entry("web", "perplexity", &[]);
    first.search_tool_id = Some(String::from("1"));
    let mut other = entry("other", "tavily", &[]);
    other.search_tool_id = Some(String::from("2"));
    let mut third = entry("web", "tavily", &[]);
    third.search_tool_id = Some(String::from("3"));
    let list = SearchToolList::new(vec![first, other, third]);
    let matching = list.matching("web").unwrap();
    let ids: Vec<Option<&str>> = matching
        .iter()
        .map(|tool| tool.search_tool_id.as_deref())
        .collect();
    assert_eq!(ids, vec![Some("1"), Some("3")]);
}

#[test]
fn selection_matching_missing_name_carries_litellm_text() {
    let list = SearchToolList::new(Vec::new());
    let error = list.matching("web").unwrap_err();
    assert_eq!(
        error.to_string(),
        "Search tool 'web' not found in router.search_tools"
    );
}

#[test]
fn selection_replace_swaps_the_whole_list() {
    let list = SearchToolList::new(vec![entry("old", "perplexity", &[])]);
    list.replace(vec![entry("new", "tavily", &[])]);
    assert_eq!(list.matching("new").unwrap().len(), 1);
    let error = list.matching("old").unwrap_err();
    assert_eq!(
        error.to_string(),
        "Search tool 'old' not found in router.search_tools"
    );
}

#[test]
fn selection_replace_keeps_the_four_fields() {
    let mut tool = entry(
        "web",
        "perplexity",
        &[("timeout", json("3")), ("max_retries", json("2"))],
    );
    tool.search_tool_id = Some(String::from("42"));
    tool.search_tool_info = Some(json(r#"{"description": "primary"}"#));
    let list = SearchToolList::new(Vec::new());
    list.replace(vec![tool]);
    let matching = list.matching("web").unwrap();
    let kept = &matching[0];
    assert_eq!(kept.search_tool_id.as_deref(), Some("42"));
    assert_eq!(
        kept.litellm_params.search_provider.as_deref(),
        Some("perplexity")
    );
    assert_eq!(kept.litellm_params.extra.get("timeout"), Some(&json("3")));
    assert_eq!(
        kept.litellm_params.extra.get("max_retries"),
        Some(&json("2"))
    );
    assert_eq!(
        kept.search_tool_info,
        Some(json(r#"{"description": "primary"}"#))
    );
}

#[test]
fn selection_replace_leaves_an_old_snapshot_unchanged() {
    let list = SearchToolList::new(vec![entry("old", "perplexity", &[])]);
    let before = list.entries();
    list.replace(vec![entry("new", "tavily", &[])]);
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].search_tool_name.as_deref(), Some("old"));
    assert_eq!(list.matching("new").unwrap().len(), 1);
}

#[test]
fn selection_pick_follows_the_injected_draw() {
    let list = SearchToolList::new(vec![
        entry("web", "first", &[]),
        entry("web", "second", &[]),
        entry("web", "third", &[]),
    ]);
    let call_params = JsonMap::new();
    let first = select_attempt(&list, "web", &call_params, &mut Fixed { value: 0 }).unwrap();
    assert_eq!(first.search_provider, "first");
    let end = select_attempt(&list, "web", &call_params, &mut Fixed { value: u32::MAX }).unwrap();
    assert_eq!(end.search_provider, "third");
}

#[test]
fn selection_source_model_group_size_counts_the_matching_tools() {
    let list = SearchToolList::new(vec![
        entry("web", "first", &[]),
        entry("other", "second", &[]),
        entry("web", "third", &[]),
    ]);
    let search = FakeSearch::answering(Vec::new());
    let source = SearchSource {
        list: &list,
        search: &search,
    };
    assert_eq!(source.model_group_size("web"), 2);
    assert_eq!(source.model_group_size("missing"), 0);
}

#[test]
fn selection_logs_the_picked_provider() {
    let (logs, _guard) = capture_logs();
    let list = SearchToolList::new(vec![entry("web", "perplexity", &[])]);
    let picked = select_attempt(&list, "web", &JsonMap::new(), &mut Fixed { value: 0 }).unwrap();
    assert_eq!(picked.search_provider, "perplexity");
    assert!(
        logs.messages()
            .contains("Selected search tool with provider: perplexity")
    );
}

#[test]
fn selection_helper_error_is_logged_with_the_tool_name() {
    let (logs, _guard) = capture_logs();
    let list = SearchToolList::new(Vec::new());
    let error = select_attempt(&list, "web", &JsonMap::new(), &mut Fixed { value: 0 }).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Search tool 'web' not found in router.search_tools"
    );
    assert!(logs.messages().contains(
        "Error in SearchAPIRouter.async_search_with_fallbacks_helper for web: Search tool 'web' not found in router.search_tools"
    ));
}

#[test]
fn selection_replace_logs_both_counts() {
    let (logs, _guard) = capture_logs();
    let list = SearchToolList::new(Vec::new());
    list.replace(vec![entry("web", "perplexity", &[])]);
    let messages = logs.messages();
    assert!(messages.contains("Adding 1 search tools to router"));
    assert!(messages.contains("Successfully updated router with 1 search tool(s)"));
}

#[test]
fn params_credentials_come_from_the_picked_tool_only() {
    let mut tool = entry("web", "perplexity", &[]);
    tool.litellm_params.api_key = Some(SecretString::from(API_KEY));
    tool.litellm_params.api_base = Some(String::from("https://tool.example"));
    let list = SearchToolList::new(vec![tool]);
    let call_params = fields(&[
        ("api_key", Json::Text(String::from("caller-key"))),
        (
            "api_base",
            Json::Text(String::from("https://caller.example")),
        ),
    ]);
    let attempt = select_attempt(&list, "web", &call_params, &mut Fixed { value: 0 }).unwrap();
    assert_eq!(
        attempt
            .api_key
            .as_ref()
            .map(secrecy::ExposeSecret::expose_secret),
        Some(API_KEY)
    );
    assert_eq!(attempt.api_base.as_deref(), Some("https://tool.example"));
    assert!(!attempt.params.contains_key("api_key"));
    assert!(!attempt.params.contains_key("api_base"));
}

#[tokio::test(start_paused = true)]
async fn params_search_function_receives_tool_credentials() {
    let harness = Harness::new(0);
    let mut tool = entry("web", "perplexity", &[]);
    tool.litellm_params.api_key = Some(SecretString::from(API_KEY));
    tool.litellm_params.api_base = Some(String::from("https://tool.example"));
    let list = SearchToolList::new(vec![tool]);
    let search = FakeSearch::answering(vec![Ok(answer())]);
    let aliases = AliasMap::new();
    let call_params = fields(&[
        ("search_tool_name", Json::Text(String::from("web"))),
        ("api_key", Json::Text(String::from("caller-key"))),
        (
            "api_base",
            Json::Text(String::from("https://caller.example")),
        ),
    ]);
    let response = harness
        .run(
            route(&list, &search, &aliases),
            call_params,
            &mut NoFallbacks,
            &mut Fixed { value: 0 },
        )
        .await;
    assert!(matches!(response, Ok(Response::Object(_))));
    let recorded = search.recorded();
    assert_eq!(recorded[0].api_key.as_deref(), Some(API_KEY));
    assert_eq!(
        recorded[0].api_base.as_deref(),
        Some("https://tool.example")
    );
    assert!(!recorded[0].params.contains_key("api_key"));
    assert!(!recorded[0].params.contains_key("api_base"));
}

#[test]
fn params_caller_parameters_override_tool_extras() {
    let tool = entry(
        "web",
        "perplexity",
        &[("timeout", json("3")), ("search_depth", json(r#""basic""#))],
    );
    let list = SearchToolList::new(vec![tool]);
    let call_params = fields(&[("timeout", json("9")), ("query", json(r#""rust""#))]);
    let attempt = select_attempt(&list, "web", &call_params, &mut Fixed { value: 0 }).unwrap();
    assert_eq!(attempt.params.get("timeout"), Some(&json("9")));
    assert_eq!(
        attempt.params.get("search_depth"),
        Some(&json(r#""basic""#))
    );
    assert_eq!(attempt.params.get("query"), Some(&json(r#""rust""#)));
}

#[test]
fn params_protected_keys_never_reach_the_provider() {
    let tool = entry("web", "perplexity", &[("custom_flag", json("true"))]);
    let list = SearchToolList::new(vec![tool]);
    let call_params = fields(&[
        (
            "search_provider",
            Json::Text(String::from("caller-provider")),
        ),
        ("api_key", Json::Text(String::from("caller-key"))),
        (
            "api_base",
            Json::Text(String::from("https://caller.example")),
        ),
    ]);
    let attempt = select_attempt(&list, "web", &call_params, &mut Fixed { value: 0 }).unwrap();
    assert_eq!(attempt.search_provider, "perplexity");
    assert!(!attempt.params.contains_key("search_provider"));
    assert!(!attempt.params.contains_key("api_key"));
    assert!(!attempt.params.contains_key("api_base"));
    assert_eq!(attempt.params.get("custom_flag"), Some(&json("true")));
}

#[test]
fn params_null_values_are_skipped() {
    let tool = entry(
        "web",
        "perplexity",
        &[("tool_null", Json::Null), ("timeout", json("3"))],
    );
    let list = SearchToolList::new(vec![tool]);
    let call_params = fields(&[("query", Json::Null), ("depth", json("2"))]);
    let attempt = select_attempt(&list, "web", &call_params, &mut Fixed { value: 0 }).unwrap();
    assert!(!attempt.params.contains_key("tool_null"));
    assert!(!attempt.params.contains_key("query"));
    assert_eq!(attempt.params.get("timeout"), Some(&json("3")));
    assert_eq!(attempt.params.get("depth"), Some(&json("2")));
}

#[test]
fn params_first_seen_key_order_is_kept() {
    let tool = entry(
        "web",
        "perplexity",
        &[("alpha", json("1")), ("beta", json("2"))],
    );
    let list = SearchToolList::new(vec![tool]);
    let call_params = fields(&[("beta", json("3")), ("gamma", json("4"))]);
    let attempt = select_attempt(&list, "web", &call_params, &mut Fixed { value: 0 }).unwrap();
    let keys: Vec<&str> = attempt.params.keys().map(String::as_str).collect();
    assert_eq!(keys, vec!["alpha", "beta", "gamma"]);
    assert_eq!(attempt.params.get("beta"), Some(&json("3")));
}

#[test]
fn params_missing_provider_names_the_tool() {
    let mut tool = entry("web", "perplexity", &[]);
    tool.litellm_params.search_provider = None;
    let list = SearchToolList::new(vec![tool]);
    let error = select_attempt(&list, "web", &JsonMap::new(), &mut Fixed { value: 0 }).unwrap_err();
    assert_eq!(
        error.to_string(),
        "search_provider not found in litellm_params for search tool 'web'"
    );
}

#[test]
fn params_empty_provider_is_missing() {
    let mut tool = entry("web", "perplexity", &[]);
    tool.litellm_params.search_provider = Some(String::new());
    let list = SearchToolList::new(vec![tool]);
    let error = select_attempt(&list, "web", &JsonMap::new(), &mut Fixed { value: 0 }).unwrap_err();
    assert_eq!(
        error.to_string(),
        "search_provider not found in litellm_params for search tool 'web'"
    );
}

#[test]
fn params_provider_error_is_logged() {
    let (logs, _guard) = capture_logs();
    let mut tool = entry("web", "perplexity", &[]);
    tool.litellm_params.search_provider = None;
    let list = SearchToolList::new(vec![tool]);
    let error = select_attempt(&list, "web", &JsonMap::new(), &mut Fixed { value: 0 }).unwrap_err();
    assert_eq!(
        error.to_string(),
        "search_provider not found in litellm_params for search tool 'web'"
    );
    assert!(logs.messages().contains(
        "Error in SearchAPIRouter.async_search_with_fallbacks_helper for web: search_provider not found in litellm_params for search tool 'web'"
    ));
}

#[tokio::test(start_paused = true)]
async fn fallbacks_model_is_the_selected_name_when_the_engine_runs() {
    let (logs, _guard) = capture_logs();
    let harness = Harness::new(0);
    let list = SearchToolList::new(vec![entry("web", "perplexity", &[])]);
    let search = FakeSearch::answering(vec![Ok(answer())]);
    let aliases = AliasMap::new();
    let call_params = fields(&[
        ("search_tool_name", Json::Text(String::from("web"))),
        ("model", Json::Text(String::from("ignored"))),
        ("query", Json::Text(String::from("rust"))),
    ]);
    let response = harness
        .run(
            route(&list, &search, &aliases),
            call_params,
            &mut NoFallbacks,
            &mut Fixed { value: 0 },
        )
        .await;
    assert!(matches!(response, Ok(Response::Object(_))));
    let recorded = search.recorded();
    assert_eq!(recorded.len(), 1);
    // the engine routed to web, not to the caller's model, and the helper consumed model as its argument
    assert_eq!(recorded[0].provider, "perplexity");
    assert!(!recorded[0].params.contains_key("model"));
    assert_eq!(
        recorded[0].params.get("search_tool_name"),
        Some(&Json::Text(String::from("web")))
    );
    assert_eq!(
        recorded[0].params.get("query"),
        Some(&Json::Text(String::from("rust")))
    );
    assert!(logs.messages().contains(
        "Inside SearchAPIRouter.async_search_with_fallbacks() - search_tool_name: web, Available Search Tools: [Some(\"web\")]"
    ));
}

#[tokio::test(start_paused = true)]
async fn fallbacks_model_is_read_only_when_the_name_key_is_absent() {
    let harness = Harness::new(0);
    let list = SearchToolList::new(vec![entry("web", "perplexity", &[])]);
    let search = FakeSearch::answering(vec![Ok(answer())]);
    let aliases = AliasMap::new();
    let call_params = fields(&[("model", Json::Text(String::from("web")))]);
    let response = harness
        .run(
            route(&list, &search, &aliases),
            call_params,
            &mut NoFallbacks,
            &mut Fixed { value: 0 },
        )
        .await;
    assert!(matches!(response, Ok(Response::Object(_))));
    let recorded = search.recorded();
    // the name came from model, and model itself is the helper's argument rather than a search param
    assert_eq!(recorded[0].provider, "perplexity");
    assert!(!recorded[0].params.contains_key("model"));
    assert!(!recorded[0].params.contains_key("search_tool_name"));
}

#[tokio::test(start_paused = true)]
async fn fallbacks_null_name_does_not_fall_back_to_model() {
    let harness = Harness::new(0);
    let list = SearchToolList::new(vec![entry("web", "perplexity", &[])]);
    let search = FakeSearch::answering(Vec::new());
    let aliases = AliasMap::new();
    let call_params = fields(&[
        ("search_tool_name", Json::Null),
        ("model", Json::Text(String::from("web"))),
    ]);
    let error = harness
        .run(
            route(&list, &search, &aliases),
            call_params,
            &mut NoFallbacks,
            &mut Fixed { value: 0 },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        SearchRunError::Selection(SearchToolRoutingError::NameRequired)
    ));
    assert!(search.recorded().is_empty());
}

#[tokio::test(start_paused = true)]
async fn fallbacks_empty_name_is_required() {
    let harness = Harness::new(0);
    let list = SearchToolList::new(vec![entry("web", "perplexity", &[])]);
    let search = FakeSearch::answering(Vec::new());
    let aliases = AliasMap::new();
    let call_params = fields(&[
        ("search_tool_name", Json::Text(String::new())),
        ("model", Json::Text(String::from("web"))),
    ]);
    let error = harness
        .run(
            route(&list, &search, &aliases),
            call_params,
            &mut NoFallbacks,
            &mut Fixed { value: 0 },
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "search_tool_name or model parameter is required for search"
    );
    assert!(search.recorded().is_empty());
}

#[tokio::test(start_paused = true)]
async fn fallbacks_metadata_bucket_is_litellm_metadata() {
    let harness = Harness::new(0);
    let list = SearchToolList::new(vec![entry("web", "perplexity", &[])]);
    let search = FakeSearch::answering(vec![Ok(answer())]);
    let aliases = AliasMap::new();
    let call_params = fields(&[("search_tool_name", Json::Text(String::from("web")))]);
    let response = harness
        .run(
            route(&list, &search, &aliases),
            call_params,
            &mut NoFallbacks,
            &mut Fixed { value: 0 },
        )
        .await;
    assert!(matches!(response, Ok(Response::Object(_))));
    let recorded = search.recorded();
    let params = &recorded[0].params;
    let Some(Json::Object(metadata)) = params.get("litellm_metadata") else {
        panic!("litellm_metadata must be an object");
    };
    assert_eq!(
        metadata.get("model_group"),
        Some(&Json::Text(String::from("web")))
    );
    assert_eq!(metadata.get("model_group_alias"), Some(&Json::Null));
    assert!(!params.contains_key("metadata"));
    let Some(Json::Text(trace_id)) = params.get("litellm_trace_id") else {
        panic!("litellm_trace_id must be text");
    };
    assert!(!trace_id.is_empty());
}

#[tokio::test(start_paused = true)]
async fn fallbacks_retry_picks_another_tool_with_the_same_name() {
    let harness = Harness::new(1);
    let list = SearchToolList::new(vec![
        entry("web", "first", &[]),
        entry("web", "second", &[]),
    ]);
    let search = FakeSearch::answering(vec![Err(failure("first tool failed")), Ok(answer())]);
    let aliases = AliasMap::new();
    let call_params = fields(&[("search_tool_name", Json::Text(String::from("web")))]);
    let mut draws = Draws {
        values: VecDeque::from([0_u32, u32::MAX]),
    };
    let response = harness
        .run(
            route(&list, &search, &aliases),
            call_params,
            &mut NoFallbacks,
            &mut draws,
        )
        .await;
    assert!(matches!(response, Ok(Response::Object(_))));
    let recorded = search.recorded();
    let providers: Vec<&str> = recorded.iter().map(|call| call.provider.as_str()).collect();
    assert_eq!(providers, vec!["first", "second"]);
}

#[tokio::test(start_paused = true)]
async fn fallbacks_error_passes_through_unchanged() {
    let harness = Harness::new(0);
    let list = SearchToolList::new(vec![entry("web", "perplexity", &[])]);
    let expected = failure("search failed");
    let search = FakeSearch::answering(vec![Err(expected.clone())]);
    let aliases = AliasMap::new();
    let call_params = fields(&[("search_tool_name", Json::Text(String::from("web")))]);
    let error = harness
        .run(
            route(&list, &search, &aliases),
            call_params,
            &mut NoFallbacks,
            &mut Fixed { value: 0 },
        )
        .await
        .unwrap_err();
    let SearchRunError::Fallback(FallbackError::Provider(provider)) = error else {
        panic!("the engine must hand the search error back");
    };
    assert_eq!(provider.error, expected);
}

#[tokio::test(start_paused = true)]
async fn fallbacks_missing_tool_is_reported_through_the_engine() {
    let harness = Harness::new(0);
    let list = SearchToolList::new(Vec::new());
    let search = FakeSearch::answering(Vec::new());
    let aliases = AliasMap::new();
    let call_params = fields(&[("search_tool_name", Json::Text(String::from("web")))]);
    let error = harness
        .run(
            route(&list, &search, &aliases),
            call_params,
            &mut NoFallbacks,
            &mut Fixed { value: 0 },
        )
        .await
        .unwrap_err();
    let SearchRunError::Fallback(FallbackError::Provider(provider)) = error else {
        panic!("the engine must hand the helper's failure back");
    };
    assert_eq!(
        class_message(&provider.error),
        "Search tool 'web' not found in router.search_tools"
    );
    assert!(search.recorded().is_empty());
}

#[tokio::test(start_paused = true)]
async fn fallbacks_mock_rate_limit_fails_before_the_search_runs() {
    let harness = Harness::new(0);
    let list = SearchToolList::new(vec![entry("web", "perplexity", &[])]);
    let search = FakeSearch::answering(vec![Ok(answer())]);
    let aliases = AliasMap::new();
    let call_params = fields(&[
        ("search_tool_name", Json::Text(String::from("web"))),
        ("mock_testing_rate_limit_error", Json::Bool(true)),
    ]);
    let error = harness
        .run(
            route(&list, &search, &aliases),
            call_params,
            &mut NoFallbacks,
            &mut Fixed { value: 0 },
        )
        .await
        .unwrap_err();
    let SearchRunError::Fallback(FallbackError::Provider(provider)) = error else {
        panic!("the mock switch must fail the search hop");
    };
    assert_eq!(
        class_message(&provider.error),
        "This is a mock exception for model=web, to trigger a rate limit error."
    );
    assert!(search.recorded().is_empty());
}

#[test]
fn from_value_keeps_tool_fields_and_all_parameters() {
    let tools = search_tools_from_value(json(r#"[{
        "search_tool_id":"id-1","search_tool_name":"web",
        "litellm_params":{"search_provider":"serper","api_key":"user-key","api_base":"https://search.example",
            "max_results":0,"options":{"sources":["docs"]},"empty":null},
        "search_tool_info":{"description":"first"}
    },{"search_tool_name":"web"}]"#)).unwrap();
    let [first, second] = tools.as_slice() else {
        panic!("both tools with the same name must survive");
    };
    assert_eq!(first.search_tool_id.as_deref(), Some("id-1"));
    assert_eq!(first.search_tool_name.as_deref(), Some("web"));
    let info = json(r#"{"description":"first"}"#);
    assert_eq!(first.search_tool_info, Some(info));
    let params = &first.litellm_params;
    assert_eq!(params.search_provider.as_deref(), Some("serper"));
    assert_eq!(params.api_key.as_ref().unwrap().expose_secret(), "user-key");
    assert_eq!(params.api_base.as_deref(), Some("https://search.example"));
    assert_eq!(
        Json::Object(params.extra.clone()),
        json(r#"{"max_results":0,"options":{"sources":["docs"]},"empty":null}"#)
    );
    assert_eq!(second.search_tool_name.as_deref(), Some("web"));
    assert!(second.litellm_params.search_provider.is_none());
}

#[test]
fn from_value_defers_missing_provider_until_selection() {
    let tools = search_tools_from_value(json(
        r#"[{},{"search_tool_name":"web","litellm_params":{"country":"US"}}]"#,
    ))
    .unwrap();
    assert!(tools.first().unwrap().search_tool_name.is_none());
    let list = SearchToolList::new(tools);
    let error = select_attempt(&list, "web", &JsonMap::new(), &mut Fixed { value: 0 }).unwrap_err();
    assert!(matches!(
        error,
        SearchToolRoutingError::ProviderMissing { .. }
    ));
}

#[rstest::rstest]
#[case::object("{}", "search_tools")]
#[case::non_object_item("[{},1]", "[1]")]
#[case::sequence_item("[[]]", "[0]")]
#[case::wrong_info(r#"[{"search_tool_info":true}]"#, "search_tool_info")]
#[case::wrong_params(r#"[{"litellm_params":false}]"#, "litellm_params")]
#[case::wrong_key(r#"[{"litellm_params":{"api_key":7}}]"#, "api_key")]
#[case::misplaced(r#"[{"api_key":"sk-hidden","litellm_params":{}}]"#, "api_key")]
#[case::unknown(r#"[{"typo":null}]"#, "typo")]
fn from_value_refuses_bad_shapes(#[case] source: &str, #[case] field: &str) {
    let error = search_tools_from_value(json(source)).unwrap_err();
    let UserConfigRefusal::Invalid { message, param } = error else {
        panic!("an invalid search tool must fail admission");
    };
    assert_eq!(param.as_deref(), Some("search_tools"));
    assert!(message.contains(field), "{message}");
    assert!(!message.contains("sk-hidden"));
}

#[test]
fn from_value_null_defaults_to_empty() {
    assert!(search_tools_from_value(Json::Null).unwrap().is_empty());
}
