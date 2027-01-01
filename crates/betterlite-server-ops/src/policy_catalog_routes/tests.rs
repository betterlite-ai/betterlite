#![cfg(test)]
use std::collections::BTreeMap;
use std::fs;
use std::future::{Future, ready};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::catalog::{
    CATALOG_DEADLINE, POLICY_TEMPLATES_GITHUB_URL, PolicyCatalogFetcher, PolicyCatalogSettings,
};
use super::sdk::SdkSuggestModel;
use super::{
    PolicySuggestModel, SUGGEST_TEMPERATURE, SuggestModelError, SuggestModelReply,
    SuggestModelRequest, decode_suggest_request, production_routes, routes,
};
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router, serve};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_policy::policy_suggester::{build_system_prompt, suggest_tool};
use betterlite_policy::published_fixture::published_fixture;
use betterlite_policy::template_catalog::{TemplateCatalogError, TemplateRecord, local_templates};
use betterlite_test_ports::refused_port::RefusedPort;
use rstest::rstest;
use tempfile::NamedTempFile;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::sleep;
use tower::ServiceExt as _;
use tracing::{
    Level,
    subscriber::{DefaultGuard, set_default},
};
use tracing_subscriber::fmt;

fn fixture(input: &str) -> TemplateRecord {
    serde_json::from_str(input).unwrap()
}

fn logs() -> (NamedTempFile, DefaultGuard) {
    let file = NamedTempFile::new().unwrap();
    let subscriber = fmt()
        .with_max_level(Level::DEBUG)
        .without_time()
        .with_target(false)
        .with_ansi(false)
        .with_writer(Arc::new(file.reopen().unwrap()))
        .finish();
    (file, set_default(subscriber))
}

#[rstest]
#[case::absent(None, false)]
#[case::blank(Some(""), false)]
#[case::disabled(Some("false"), false)]
#[case::unrecognized(Some("on"), false)]
#[case::one(Some("1"), true)]
#[case::yes(Some("yes"), true)]
#[case::enabled(Some("true"), true)]
#[case::mixed(Some(" TRUE "), true)]
fn settings_local_switch(#[case] value: Option<&str>, #[case] expected: bool) {
    let settings = PolicyCatalogSettings::from_env(|key| {
        assert_eq!(key, "LITELLM_LOCAL_POLICY_TEMPLATES");
        value.map(str::to_owned)
    });
    assert_eq!(settings.local_only, expected);
}

pub(super) fn client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

pub(super) async fn start(app: Router) -> (String, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        serve(listener, app).await.unwrap();
    });
    (format!("http://{address}"), tasks)
}

async fn catalog(app: Router) -> Vec<u8> {
    let request = Request::get("/policy/templates")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    to_bytes(response.into_body(), 2_000_000)
        .await
        .unwrap()
        .to_vec()
}

#[tokio::test]
async fn fetch_preserves_published_order_then_empty_without_caching() {
    let published = published_fixture().unwrap();
    assert_ne!(published, local_templates().unwrap());
    let bytes = serde_json::to_vec(&published).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let upstream = Router::new().route(
        "/",
        get(move |headers: HeaderMap| async move {
            assert!(!headers.contains_key(header::AUTHORIZATION));
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                Json(published)
            } else {
                Json(Vec::new())
            }
        }),
    );
    let (url, mut server) = start(upstream).await;
    let fetcher = PolicyCatalogFetcher::new(client(), &url, CATALOG_DEADLINE).unwrap();
    let app = routes(
        PolicyCatalogSettings { local_only: false },
        fetcher.clone(),
        Fake::default(),
    );
    assert_eq!(catalog(app.clone()).await, bytes);
    assert_eq!(catalog(app).await, b"[]");
    let local = routes(
        PolicyCatalogSettings { local_only: true },
        fetcher,
        Fake::default(),
    );
    assert_eq!(
        catalog(local).await,
        serde_json::to_vec(&local_templates().unwrap()).unwrap()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    server.shutdown().await;
}

#[tokio::test]
async fn fetch_preserves_remote_object_keys() {
    let source = r#"[{"z":{"b":1,"a":2},"a":true}]"#;
    let upstream = Router::new().route("/", get(move || async move { source }));
    let (url, mut server) = start(upstream).await;
    let fetcher = PolicyCatalogFetcher::new(client(), &url, CATALOG_DEADLINE).unwrap();
    let app = routes(
        PolicyCatalogSettings { local_only: false },
        fetcher,
        Fake::default(),
    );
    assert_eq!(catalog(app).await, source.as_bytes());
    server.shutdown().await;
}

#[rstest]
#[case::missing(404, "[]", false)]
#[case::server(500, "[]", false)]
#[case::created(201, "[]", false)]
#[case::redirect(302, "[]", false)]
#[case::object(200, "{}", false)]
#[case::invalid(200, "bad", true)]
#[case::over_limit(200, "[12345678]", true)]
#[tokio::test]
async fn fetch_fallback(#[case] status: u16, #[case] body: &'static str, #[case] logged: bool) {
    let (file, _guard) = logs();
    let upstream = Router::new()
        .route(
            "/",
            get(move || async move {
                (
                    StatusCode::from_u16(status).unwrap(),
                    [(header::LOCATION, "/follow")],
                    body,
                )
            }),
        )
        .route("/follow", get(|| async { "[]" }));
    let (url, mut server) = start(upstream).await;
    let mut http = client();
    http.limits.body_bytes = 9;
    let fetcher = PolicyCatalogFetcher::new(http, &url, CATALOG_DEADLINE).unwrap();
    assert_local(fetcher).await;
    let text = fs::read_to_string(file.path()).unwrap();
    assert_eq!(
        text.contains("DEBUG Failed to fetch policy templates from GitHub, using local backup: "),
        logged,
        "{text}"
    );
    server.shutdown().await;
}

async fn assert_local(fetcher: PolicyCatalogFetcher) {
    let app = routes(
        PolicyCatalogSettings { local_only: false },
        fetcher,
        Fake::default(),
    );
    let local = local_templates().unwrap();
    assert_eq!(local.len(), 18);
    assert_eq!(catalog(app).await, serde_json::to_vec(&local).unwrap());
}

#[tokio::test]
async fn fetch_deadline_and_refused_connection() {
    let (file, _guard) = logs();
    let upstream = Router::new().route(
        "/",
        get(|| async {
            sleep(Duration::from_secs(2)).await;
            "[]"
        }),
    );
    let (url, mut server) = start(upstream).await;
    let fetcher = PolicyCatalogFetcher::new(client(), &url, Duration::from_millis(40)).unwrap();
    assert_local(fetcher).await;
    server.shutdown().await;
    let refused = RefusedPort::bind().unwrap();
    let endpoint = format!("http://{}", refused.address);
    assert_local(PolicyCatalogFetcher::new(client(), &endpoint, CATALOG_DEADLINE).unwrap()).await;
    let text = fs::read_to_string(file.path()).unwrap();
    assert_eq!(
        text.matches("Failed to fetch policy templates from GitHub, using local backup: ")
            .count(),
        2
    );
}

#[tokio::test]
async fn fetch_failing_local_source() {
    let mut fetcher =
        PolicyCatalogFetcher::new(client(), POLICY_TEMPLATES_GITHUB_URL, CATALOG_DEADLINE).unwrap();
    assert_eq!(
        fetcher.url.as_str(),
        "https://raw.githubusercontent.com/BerriAI/litellm/main/policy_templates.json"
    );
    assert_eq!(fetcher.deadline, Duration::from_secs(10));
    fetcher.local = || {
        Err(TemplateCatalogError::Fragment {
            name: "bad",
            source: serde_json::from_str::<String>("!").unwrap_err(),
        })
    };
    let app = routes(
        PolicyCatalogSettings { local_only: true },
        fetcher,
        Fake::default(),
    );
    let request = Request::get("/policy/templates")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_internal(response).await;
}

#[test]
fn decode_defaults_and_explicit_null_model() {
    let request = decode_suggest_request(br#"{"model":null,"ignored":1}"#).unwrap();
    assert!(request.attack_examples.is_empty());
    assert!(request.description.is_empty());
    assert_eq!(request.model, None);
}

#[rstest]
#[case::invalid("{")]
#[case::null("null")]
#[case::empty_list("[]")]
#[case::sequence(r#"[[],"a","b"]"#)]
#[case::numeric_description(r#"{"description":2}"#)]
#[case::description(r#"{"description":null}"#)]
#[case::examples(r#"{"attack_examples":null}"#)]
#[case::element(r#"{"attack_examples":["ok",1]}"#)]
#[case::model(r#"{"model":false}"#)]
#[tokio::test]
async fn decode_errors_are_422(#[case] text: &'static str) {
    decode_suggest_request(text.as_bytes()).unwrap_err();
    let response = suggest(Fake::default(), text).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = read_json(response).await;
    assert_eq!(body["detail"][0]["loc"][0], "body");
}

#[rstest]
fn replays_the_suggest_request_corpus(#[files("fuzz/corpus/suggest_request/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    decode_suggest_request(&bytes).unwrap_err();
}

#[derive(Default, Clone)]
struct Fake {
    supported: Option<Vec<String>>,
    arguments: Option<&'static str>,
    calls: Arc<AtomicUsize>,
    model: Option<(&'static str, &'static str)>,
}

impl PolicySuggestModel for Fake {
    fn supported_params(&self, model: &str, provider: Option<&str>) -> Option<Vec<String>> {
        assert_eq!(model, self.model.map_or("gpt-4o-mini", |(name, _)| name));
        assert_eq!(provider, self.model.map(|(_, prefix)| prefix));
        self.supported.clone()
    }
    fn select_templates(
        &self,
        request: &SuggestModelRequest,
    ) -> impl Future<Output = Result<SuggestModelReply, SuggestModelError>> + Send {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(
            request.model,
            self.model.map_or("gpt-4o-mini", |(name, _)| name)
        );
        assert_eq!(request.temperature.to_string(), "0.2");
        assert_eq!(request.tool, suggest_tool());
        assert_eq!(
            request.system_prompt,
            build_system_prompt(&local_templates().unwrap()).unwrap()
        );
        if self.arguments == Some("fail") {
            return ready(Err(SuggestModelError {
                message: String::from("provider unavailable"),
            }));
        }
        if self.model.is_some() {
            assert_eq!(
                request.user_prompt,
                "Example attack prompts I want to block:\n  1. a\n\nDescription of what I want to block: b"
            );
        } else {
            assert!(request.user_prompt.is_empty());
        }
        ready(Ok(SuggestModelReply {
            tool_arguments: self.arguments.map(str::to_owned),
        }))
    }
}
async fn suggest(fake: Fake, text: &'static str) -> Response {
    let refused = RefusedPort::bind().unwrap();
    let endpoint = format!("http://{}", refused.address);
    let app = routes(
        PolicyCatalogSettings { local_only: false },
        PolicyCatalogFetcher::new(client(), &endpoint, CATALOG_DEADLINE).unwrap(),
        fake,
    );
    let request = Request::post("/policy/templates/suggest")
        .body(Body::from(text))
        .unwrap();
    app.oneshot(request).await.unwrap()
}
async fn read_json(response: Response) -> TemplateRecord {
    let bytes = to_bytes(response.into_body(), 10000).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}
async fn assert_internal(response: Response) {
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        to_bytes(response.into_body(), 128).await.unwrap(),
        "Internal Server Error"
    );
}

#[tokio::test]
async fn suggest_unknown_model_filters_against_local() {
    let fake = Fake {
        model: Some(("openai/sub/model", "openai")),
        supported: None,
        calls: Arc::default(),
        arguments: Some(
            r#"{"selected_templates":[{"template_id":"topic-filtering"},{"template_id":"canadian-pii-protection"}],"extra":true}"#,
        ),
    };
    let calls = Arc::clone(&fake.calls);
    let response = suggest(
        fake,
        r#"{"model":"openai/sub/model","attack_examples":["a"],"description":"b"}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(response.into_body(), 10000).await.unwrap(),
        r#"{"selected_templates":[{"template_id":"topic-filtering"}],"extra":true}"#
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[rstest]
#[case::empty(r#"{"model":""}"#)]
#[case::missing("{}")]
#[tokio::test]
async fn suggest_no_tool_call(#[case] body: &'static str) {
    let fake = Fake {
        model: None,
        arguments: None,
        calls: Arc::default(),
        supported: Some(vec![String::from("tools")]),
    };
    let response = suggest(fake, body).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(response.into_body(), 10000).await.unwrap(),
        r#"{"selected_templates":[],"explanation":"No templates could be matched to your requirements."}"#
    );
}

#[tokio::test]
async fn suggest_unsupported_tools_is_unlogged() {
    let (file, _guard) = logs();
    let fake = Fake {
        model: None,
        arguments: None,
        calls: Arc::default(),
        supported: Some(vec![String::from("temperature")]),
    };
    let calls = Arc::clone(&fake.calls);
    let response = suggest(fake, "{}").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        read_json(response).await,
        fixture(
            r#"{"error":{"type":"validation_error","code":"400","param":"model","message":"AI policy suggestion requires tool calling; model 'gpt-4o-mini' does not support it"}}"#
        )
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(
        !fs::read_to_string(file.path())
            .unwrap()
            .contains("AI policy suggestion failed")
    );
}

#[rstest]
#[case::model("fail")]
#[case::invalid("{")]
#[case::array("[]")]
#[case::wrong_selection(r#"{"selected_templates":1}"#)]
#[tokio::test]
async fn suggest_failure_logs_once(#[case] arguments: &'static str) {
    let (file, _guard) = logs();
    let fake = Fake {
        model: None,
        arguments: Some(arguments),
        calls: Arc::default(),
        supported: None,
    };
    let calls = Arc::clone(&fake.calls);
    assert_internal(suggest(fake, "{}").await).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let text = fs::read_to_string(file.path()).unwrap();
    assert_eq!(
        text.matches("ERROR AI policy suggestion failed: ").count(),
        1,
        "{text}"
    );
}

pub(super) fn environment(base: String) -> BTreeMap<String, String> {
    BTreeMap::from([
        (String::from("OPENAI_API_KEY"), String::from("fixture-key")),
        (String::from("OPENAI_API_BASE"), base),
    ])
}

#[test]
fn sdk_model_parameter_lookup() {
    let model = SdkSuggestModel::new(
        client(),
        BTreeMap::new(),
        &Arc::new(CatalogStore::bundled()),
    );
    let params = model.supported_params("gpt-4o-mini", None).unwrap();
    assert!(params.iter().any(|name| name == "tools"));
    assert!(params.iter().any(|name| name == "user"));
    assert!(!params.iter().any(|name| name == "reasoning_effort"));
    let search = model
        .supported_params("openai/gpt-5-search-api", Some("openai"))
        .unwrap();
    assert!(!search.iter().any(|name| name == "tools"));
    assert_eq!(model.supported_params("other/test", Some("other")), None);
    assert_eq!(model.supported_params("made-up-model", None), None);
    assert_eq!(
        model.supported_params("anthropic/test", Some("anthropic")),
        None
    );
    assert_eq!(
        model.supported_params("aleph_alpha/luminous", Some("aleph_alpha")),
        None
    );
    assert_eq!(
        model.supported_params("anyscale/test", Some("anyscale")),
        None
    );
    let reasoning = model.supported_params("openai/o3", Some("openai")).unwrap();
    assert!(reasoning.iter().any(|name| name == "tools"));
    assert!(!reasoning.iter().any(|name| name == "top_p"));
}

const CHAT_MAP: &str = r#"{"my-chat": {"litellm_provider": "openai", "mode": "chat"}}"#;

#[test]
fn policy_catalog_routes_follows_a_swapped_cost_map() {
    let store = Arc::new(CatalogStore::default());
    let model = SdkSuggestModel::new(client(), BTreeMap::new(), &store);
    let unlisted = model.supported_params("my-chat", Some("openai")).unwrap();
    assert_eq!(model.supported_params("my-chat", None), None);
    assert!(!unlisted.iter().any(|name| name == "user"));
    assert!(unlisted.iter().any(|name| name == "reasoning_effort"));
    let parsed = ModelCatalog::parse(CHAT_MAP.as_bytes(), UnknownFields::Reject).unwrap();
    store.store(Arc::new(CatalogSnapshot::from(Arc::new(parsed))));
    let listed = model.supported_params("my-chat", Some("openai")).unwrap();
    assert!(listed.iter().any(|name| name == "user"));
    assert!(!listed.iter().any(|name| name == "reasoning_effort"));
    // add_known_models only adds, so a map that drops the model keeps it in the chat set
    store.store(Arc::default());
    let dropped = model.supported_params("my-chat", Some("openai")).unwrap();
    assert!(dropped.iter().any(|name| name == "user"));
    assert!(!dropped.iter().any(|name| name == "reasoning_effort"));
    assert_eq!(model.supported_params("my-chat", None), Some(dropped));
}

#[test]
fn suggestion_reads_a_map_adopted_before_its_first_lookup() {
    let store = Arc::new(CatalogStore::default());
    let data = br#"{
        "ft:base": {"litellm_provider":"openai"},
        "ft:base:custom": {"litellm_provider":"openai"},
        "old-text": {"litellm_provider":"text-completion-openai"},
        "azure-only": {"litellm_provider":"azure_text"}
    }"#;
    let catalog = ModelCatalog::parse(data, UnknownFields::Reject).unwrap();
    store.store(Arc::new(CatalogSnapshot::from(Arc::new(catalog))));
    store.store(Arc::default());
    let model = SdkSuggestModel::new(client(), BTreeMap::new(), &store);
    let has_user = |name| {
        model
            .supported_params(name, Some("openai"))
            .unwrap()
            .iter()
            .any(|param| param == "user")
    };
    assert!(!has_user("ft:base"));
    assert!(has_user("ft:base:custom"));
    assert!(has_user("old-text"));
    assert!(!has_user("azure-only"));
}

fn sdk_request() -> SuggestModelRequest {
    SuggestModelRequest {
        model: String::from("openai/gpt-suggest-upstream"),
        user_prompt: String::from("user text"),
        system_prompt: String::from("system text"),
        tool: suggest_tool(),
        temperature: SUGGEST_TEMPERATURE,
    }
}

#[tokio::test]
async fn sdk_model_forces_one_tool_and_reads_first_call() {
    let seen = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&seen);
    let handler = move |headers: HeaderMap, Json(body): Json<TemplateRecord>| async move {
        calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(headers[header::AUTHORIZATION], "Bearer fixture-key");
        assert_eq!(body["model"], "gpt-suggest-upstream");
        assert_eq!(body["temperature"].to_string(), "0.2");
        assert_eq!(
            body["messages"],
            fixture(
                r#"[{"role":"system","content":"system text"},{"role":"user","content":"user text"}]"#
            )
        );
        assert_eq!(body["tools"], TemplateRecord::from([suggest_tool()]));
        assert_eq!(
            body["tool_choice"],
            fixture(r#"{"type":"function","function":{"name":"select_policy_templates"}}"#)
        );
        assert_ne!(body["stream"], true);
        assert!(body.get("drop_params").is_none());
        Json(fixture(
            r#"{"id":"chatcmpl-test","object":"chat.completion","created":1,"model":"gpt-suggest-upstream","choices":[
                {"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[
                    {"id":"first","type":"function","function":{"name":"select_policy_templates","arguments":"{}"}},
                    {"id":"second","type":"function","function":{"name":"select_policy_templates","arguments":"bad"}}
                ]}},
                {"index":1,"finish_reason":"stop","message":{"role":"assistant","content":"ignore"}}
            ]}"#,
        ))
    };
    let app = Router::new().route("/chat/completions", post(handler));
    let (url, mut server) = start(app).await;
    let model_cost = Arc::new(CatalogStore::bundled());
    let model = SdkSuggestModel::new(client(), environment(url), &model_cost);
    let request = sdk_request();
    let answer = Box::pin(model.select_templates(&request)).await.unwrap();
    assert_eq!(answer.tool_arguments.as_deref(), Some("{}"));
    assert_eq!(seen.load(Ordering::SeqCst), 1);
    server.shutdown().await;
}

#[tokio::test]
async fn sdk_model_no_tools_then_provider_failure() {
    let response = fixture(
        r#"{"id":"chatcmpl-1","object":"chat.completion","created":10,"model":"gpt-suggest-upstream",
        "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"ok"}}]}"#,
    );
    let upstream = Router::new().route(
        "/chat/completions",
        post(move || async move { Json(response) }),
    );
    let (url, mut server) = start(upstream).await;
    let model = SdkSuggestModel::new(
        client(),
        environment(url),
        &Arc::new(CatalogStore::bundled()),
    );
    let request = sdk_request();
    let answer = Box::pin(model.select_templates(&request)).await.unwrap();
    assert_eq!(answer.tool_arguments, None);
    server.shutdown().await;
    let refused = RefusedPort::bind().unwrap();
    let offline = SdkSuggestModel::new(
        client(),
        environment(format!("http://{}", refused.address)),
        &Arc::new(CatalogStore::bundled()),
    );
    let failure = Box::pin(offline.select_templates(&request))
        .await
        .unwrap_err();
    assert!(!failure.message.is_empty());
    assert!(!failure.message.contains("fixture-key"));
}

#[tokio::test]
async fn production_settings_and_model() {
    let (file, _guard) = logs();
    let http = client();
    // A closed client makes any attempted GitHub fetch fail locally and log the fallback.
    http.tracker.close();
    let settings = BTreeMap::from([(
        String::from("LITELLM_LOCAL_POLICY_TEMPLATES"),
        String::from(" YeS "),
    )]);
    let store = Arc::new(CatalogStore::bundled());
    let model = SdkSuggestModel::new(http.clone(), settings.clone(), &store);
    let app = production_routes(http.clone(), &settings, model).unwrap();
    let local = serde_json::to_vec(&local_templates().unwrap()).unwrap();
    let failure = "Failed to fetch policy templates from GitHub";
    assert_eq!(catalog(app.clone()).await, local);
    assert!(!fs::read_to_string(file.path()).unwrap().contains(failure));
    let offline = SdkSuggestModel::new(http.clone(), BTreeMap::new(), &store);
    let remote = production_routes(http, &BTreeMap::new(), offline).unwrap();
    assert_eq!(catalog(remote).await, local);
    assert!(fs::read_to_string(file.path()).unwrap().contains(failure));
    let request = Request::post("/policy/templates/suggest")
        .body(Body::from(r#"{"model":"openai/gpt-5-search-api"}"#))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(read_json(response).await["error"]["param"], "model");
}

#[test]
fn decode_accepts_only_named_fields() {
    decode_suggest_request(br#"[["x"], "text", "model"]"#).unwrap_err();
    let request = decode_suggest_request(
        br#"{"attack_examples":["x"],"description":"text","model":"model"}"#,
    )
    .unwrap();
    assert_eq!(request.attack_examples, ["x"]);
    assert_eq!(request.description, "text");
    assert_eq!(request.model.as_deref(), Some("model"));
}

#[test]
fn settings_excludes_on_even_though_flag_accepts_it() {
    assert!(!PolicyCatalogSettings::from_env(|_| Some(String::from(" On "))).local_only);
    assert!(PolicyCatalogSettings::from_env(|_| Some(String::from(" YeS "))).local_only);
}
