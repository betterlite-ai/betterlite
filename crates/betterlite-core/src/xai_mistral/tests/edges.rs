#![cfg(test)]
use super::*;
use crate::routes::CallType;
use crate::xai_mistral::native::hooks::ocr;
use crate::xai_mistral::native::{Action, OcrTranslations, Reply, Runtime};
use betterlite_config::loader::EnvironmentLookup;
use betterlite_openai::xai_chat;
use betterlite_openai::xai_responses;
use betterlite_openai::xai_tokens::Clock as _;
use betterlite_openai::xai_tokens::XaiOauth;
use betterlite_openai::xai_tokens::error::XaiOauthError;
use betterlite_openai::xai_tokens::files::LocalFiles;
use betterlite_openai::xai_tokens::transport::Transport;
use rust_decimal::Decimal;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::yield_now;

struct Home;
impl EnvironmentLookup for Home {
    fn lookup(&self, _name: &str) -> Option<String> {
        None
    }
    fn system_home(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/home/test-user"))
    }
}

// a standalone lock for the tests that do not exercise sharing
fn account_lock() -> Arc<AsyncMutex<()>> {
    Arc::new(AsyncMutex::new(()))
}
#[test]
fn oauth_resolves_account_home_and_time() {
    let account = oauth::Account::from_env(&Home, account_lock()).unwrap();
    assert_eq!(
        account.oauth.token_dir,
        "/home/test-user/.config/litellm/xai_oauth"
    );
    assert!(SubscriptionClock.now() > Decimal::ZERO);
}

use crate::api::subscription_dispatch::SystemClock as SubscriptionClock;

const STALE_AUTH: &str = r#"{"access_token":"old-access","refresh_token":"old-refresh","token_endpoint":"https://auth.x.ai/oauth2/token","expires_at":1000}"#;
const FRESH_AUTH: &str = r#"{"access_token":"new-access","refresh_token":"new-refresh","id_token":"new-id","expires_in":7200}"#;

#[derive(Clone)]
struct TokenExchange {
    calls: Arc<AtomicUsize>,
}

impl Transport for TokenExchange {
    async fn send(&self, _request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        yield_now().await;
        Ok(UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: FRESH_AUTH.as_bytes().to_vec(),
        })
    }
}

struct AccountTokens(XaiOauth<LocalFiles, SubscriptionClock, TokenExchange>);

impl xai_chat::OauthTokens for AccountTokens {
    fn api_base(&self) -> String {
        self.0.settings.api_base.clone()
    }
    async fn access_token(&mut self) -> Result<SecretString, XaiOauthError> {
        self.0.get_access_token().await
    }
}

impl xai_responses::OauthAccess for AccountTokens {
    async fn access_token(&mut self) -> Result<SecretString, XaiOauthError> {
        self.0.get_access_token().await
    }
}

// the account's one lock reaches both surfaces' token services, as Account::tokens hands it out
fn locked_tokens(account: &oauth::Account, exchange: &TokenExchange) -> AccountTokens {
    AccountTokens(
        XaiOauth::new(
            account.oauth.clone(),
            LocalFiles,
            SubscriptionClock,
            exchange.clone(),
            Duration::from_secs(5),
        )
        .with_refresh_lock(Arc::clone(&account.refresh_lock)),
    )
}

#[tokio::test]
async fn concurrent_chat_and_responses_refreshes_share_one_lock() {
    let dir = tempfile::tempdir().unwrap();
    let env = BTreeMap::from([
        (
            "XAI_OAUTH_TOKEN_DIR".to_owned(),
            dir.path().display().to_string(),
        ),
        (
            "XAI_OAUTH_API_BASE".to_owned(),
            "https://oauth.example/v1".to_owned(),
        ),
    ]);
    let account = oauth::Account::from_env(&env, account_lock()).unwrap();
    fs::write(dir.path().join("auth.json"), STALE_AUTH).unwrap();
    let exchange = TokenExchange {
        calls: Arc::new(AtomicUsize::new(0)),
    };
    let mut chat = locked_tokens(&account, &exchange);
    let mut responses = locked_tokens(&account, &exchange);
    let (chat_headers, response_headers) = tokio::join!(
        xai_chat::validate_environment(xai_chat::Environment {
            headers: Headers::new(),
            api_key: None,
            settings: &account.identity,
            model: "grok",
            use_xai_oauth: true,
            oauth: &mut chat,
        }),
        xai_responses::validate_environment(xai_responses::Environment {
            headers: Headers::new(),
            api_key: None,
            model: "grok",
            use_xai_oauth: true,
            settings: &account.identity,
            oauth: &mut responses,
        }),
    );
    assert_eq!(
        chat_headers
            .unwrap()
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer new-access")
    );
    assert_eq!(
        response_headers
            .unwrap()
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer new-access")
    );
    assert_eq!(exchange.calls.load(Ordering::SeqCst), 1);
}

#[rstest]
#[case::disabled(false, "alias", "xai/up", "id")]
#[case::id(true, "alias", "xai/up", "other")]
#[case::model(true, "alias", "xai/other", "id")]
#[case::group(true, "other", "xai/up", "id")]
#[tokio::test]
async fn oauth_is_scoped_to_the_configured_deployment(
    #[case] enabled: bool,
    #[case] name: &str,
    #[case] model: &str,
    #[case] id: &str,
) {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let env = BTreeMap::from([(
        "XAI_OAUTH_TOKEN_DIR".to_owned(),
        dir.path().display().to_string(),
    )]);
    let yaml = format!(
        "model_list:\n  - model_name: {name}\n    litellm_params: {{model: {model}, use_xai_oauth: {enabled}}}\n    model_info: {{id: {id}}}"
    );
    let config = ConfigLoader {
        lookup: env.clone(),
    }
    .load(&yaml)
    .unwrap();
    let mut target = deployment("id", Duration::from_secs(8));
    target.litellm_model = "xai/up".to_owned();
    target.model_group = "alias".to_owned();
    target.api_key = None;
    let dispatch = Dispatch::new(
        vec![target],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    );
    let answer = xai_chat_target(&dispatch, "id", &config, &client, account_lock())
        .await
        .unwrap();
    assert_eq!(
        answer.endpoint.as_str(),
        "http://127.0.0.1:9/v1/chat/completions"
    );
    assert!(answer.api_key.is_none());
}

#[tokio::test]
async fn oauth_tokens_serve_the_chat_environment_and_base() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("auth.json"),
        br#"{"access_token":"cached","expires_at":4102444800}"#,
    )
    .unwrap();
    let env = BTreeMap::from([
        (
            "XAI_OAUTH_TOKEN_DIR".to_owned(),
            dir.path().display().to_string(),
        ),
        (
            "XAI_OAUTH_API_BASE".to_owned(),
            "https://oauth.example/v1".to_owned(),
        ),
    ]);
    let account = oauth::Account::from_env(&env, account_lock()).unwrap();
    let client = proxied_client();
    let mut tokens = account.tokens(&client, Duration::from_secs(8));
    let base = xai_chat::complete_url(&xai_chat::UrlInput {
        api_base: None,
        api_key: None,
        settings: &account.identity,
        use_xai_oauth: true,
        oauth: &tokens,
    });
    assert_eq!(base, "https://oauth.example/v1/chat/completions");
    let headers = xai_chat::validate_environment(xai_chat::Environment {
        headers: Headers::new(),
        api_key: None,
        settings: &account.identity,
        model: "grok",
        use_xai_oauth: true,
        oauth: &mut tokens,
    })
    .await
    .unwrap();
    let authorization = headers.get("Authorization").map(String::as_str);
    assert_eq!(authorization, Some("Bearer cached"));
}

#[tokio::test]
async fn responses_oauth_serves_the_cached_token_and_base() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("auth.json"),
        br#"{"access_token":"cached","expires_at":4102444800}"#,
    )
    .unwrap();
    let env = BTreeMap::from([
        (
            "XAI_OAUTH_TOKEN_DIR".to_owned(),
            dir.path().display().to_string(),
        ),
        (
            "XAI_OAUTH_API_BASE".to_owned(),
            "https://oauth.example/v1".to_owned(),
        ),
    ]);
    let account = oauth::Account::from_env(&env, account_lock()).unwrap();
    let client = proxied_client();
    let mut params = CreateParams::default();
    params
        .extra
        .insert(String::from("use_xai_oauth"), Json::Bool(true));
    assert_eq!(
        account.responses_url(&params),
        "https://oauth.example/v1/responses"
    );
    let headers = account
        .responses_headers(&client, "grok", Headers::new(), &params)
        .await
        .unwrap();
    let authorization = headers.get("Authorization").map(String::as_str);
    assert_eq!(authorization, Some("Bearer cached"));
}

#[tokio::test]
async fn openai_responses_keep_the_openai_key_and_base() {
    let mut env = BTreeMap::new();
    env.insert("OPENAI_API_KEY".to_owned(), "own".to_owned());
    env.insert(
        "OPENAI_API_BASE".to_owned(),
        "https://openai.example/v1".to_owned(),
    );
    let config = ConfigLoader {
        lookup: env.clone(),
    }
    .load("{}")
    .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let runtime = SubscriptionRuntime::new(&config, &client);
    let lookup = ResponsesConfigs {
        environment: &env,
        subscription: &runtime,
        copilot_native: false,
        normalize: Ok,
    };
    let other = lookup
        .create_config(&ConfigRequest {
            model: "gpt",
            provider: "openai",
            api_base: None,
            model_info: &JsonValue::Null,
        })
        .unwrap();
    let params = CreateParams::default();
    let headers = other
        .validate_environment(Headers::new(), "gpt", &params)
        .await
        .unwrap();
    let authorization = headers.get("Authorization").map(String::as_str);
    assert_eq!(authorization, Some("Bearer own"));
    assert_eq!(
        other.complete_url(&params).await.unwrap(),
        "https://openai.example/v1/responses"
    );
}

const BATCH: &str = r#"{"batch_id":"batch_a"}"#;
const PAGE: &str = r#"{"batches":[{"batch_id":"batch_a"}]}"#;
const CONTENT: &str = r#"{"results":[{"batch_request_id":"b","batch_result":{"error":{"code":400,"message":"invalid"}}}]}"#;
#[rstest]
#[case::create(None, "POST /v1/batches ", BATCH)]
#[case::retrieve(Some(Action::Retrieve("batch_a")), "GET /v1/batches/batch_a ", BATCH)]
#[case::cancel(
    Some(Action::Cancel("batch_a")),
    "POST /v1/batches/batch_a:cancel ",
    BATCH
)]
#[case::list(Some(Action::Batches(None, Some(2))), "GET /v1/batches?limit=2 ", PAGE)]
#[case::results(
    Some(Action::Results("batch_a")),
    "GET /v1/batches/batch_a/results?limit=1000 ",
    CONTENT
)]
#[tokio::test]
async fn typed_xai_batch_actions(
    #[case] choice: Option<Action<'static>>,
    #[case] path: &str,
    #[case] wire: &str,
) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let runtime = Runtime {
        client: &client,
        config: &config,
        limits: WireDecodeLimits {
            max_json_bytes: 1024,
            max_items: 128,
            max_event_bytes: 64,
        },
    };
    let create = serde_json::from_str(r#"{"input_file_id":"file-1"}"#).unwrap();
    let action = choice.unwrap_or(Action::Create(&create));
    let server = serve(reply("200 OK", &[], wire), Duration::ZERO).unwrap();
    let mut target = deployment("id", Duration::from_secs(8));
    target.litellm_model = "xai/up".to_owned();
    target.api_base = format!("http://{}/v1", server.address);
    let dispatch = Dispatch::new(
        vec![target],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    );
    let answer = native(&dispatch, "id", action, &runtime).await.unwrap();
    match answer.body {
        Reply::Batch(job) => assert_eq!(job.id, "batch_a"),
        Reply::Batches(jobs) => assert_eq!(jobs.first_id.as_deref(), Some("batch_a")),
        Reply::Bytes(bytes) => assert!(String::from_utf8(bytes).unwrap().contains("invalid")),
        Reply::File(_) | Reply::List(_) | Reply::Deleted(_) => panic!("wrong operation"),
    }
    let sent = server.finish().unwrap();
    assert!(sent.head.contains("Bearer configured-key"));
    assert!(sent.line.starts_with(path), "{}", sent.line);
    assert!(matches!(
        native(
            &gateway("mistral"),
            "id",
            Action::Cancel("batch_a"),
            &runtime
        )
        .await,
        Err(NativeError::Unsupported)
    ));
}

#[derive(Debug, PartialEq, Eq)]
enum Translation {
    Ocr,
    Aocr,
}
impl OcrTranslations for Translation {
    const HANDLERS: [(CallType, Self); 2] =
        [(CallType::Ocr, Self::Ocr), (CallType::Aocr, Self::Aocr)];
}

// a request URL must equal the configured FIM endpoint, so no alias can redirect the deployment key
#[test]
fn fim_never_sends_deployment_secrets_to_an_untrusted_alias() {
    let settings = Settings {
        global_base: Some("https://codestral.test/fim".to_owned()),
        chat_base: String::new(),
        chat_key: None,
        fim_key: None,
    };
    let request =
        CompletionRequest::parse(br#"{"prompt":"p","base_url":"https://other.test"}"#).unwrap();
    let mut params = options(&request).unwrap();
    let (url, _) = fim_target(None, None, &mut params, &settings);
    assert_eq!(
        fim::validate_origin(&url, None, &settings)
            .unwrap_err()
            .status,
        400
    );
    let mut same: Object =
        serde_json::from_str(r#"{"api_base":"https://codestral.test/custom"}"#).unwrap();
    let (custom, _) = fim_target(None, None, &mut same, &settings);
    assert_eq!(
        fim::validate_origin(&custom, None, &settings)
            .unwrap_err()
            .status,
        400
    );
}

#[tokio::test]
async fn ocr_selects_the_registered_translation_for_mistral_only() {
    let dispatch = gateway("mistral");
    let context = context(None, UNIX_EPOCH);
    assert_eq!(
        ocr::<Translation, _, _>(&dispatch, "call", "id", CallType::Ocr, &context)
            .await
            .unwrap(),
        Translation::Ocr
    );
    assert_eq!(
        ocr::<Translation, _, _>(&dispatch, "call", "id", CallType::Aocr, &context)
            .await
            .unwrap(),
        Translation::Aocr
    );
    assert!(matches!(
        ocr::<Translation, _, _>(&dispatch, "call", "id", CallType::Completion, &context).await,
        Err(NativeError::Unsupported)
    ));
    assert!(matches!(
        ocr::<Translation, _, _>(&gateway("xai"), "call", "id", CallType::Ocr, &context).await,
        Err(NativeError::Unsupported)
    ));
}

use crate::dispatch::error::DispatchError;
use crate::operation::{CallResult, Operation};
use crate::xai_mistral::dispatch::{
    Action as DispatchAction, Request as DispatchRequest, Result as DispatchResult,
};

#[tokio::test]
async fn the_dispatch_entry_reaches_native_ocr() {
    let context = context(None, UNIX_EPOCH);
    let answered = gateway("mistral")
        .execute(
            Operation::XaiMistralNative(Box::new(DispatchRequest {
                call_id: String::from("call"),
                model_id: String::from("id"),
                config: None,
                client: None,
                limits: None,
                normalizer: None,
                action: DispatchAction::Ocr(CallType::Ocr),
            })),
            &context,
        )
        .await
        .unwrap();
    assert!(matches!(
        answered,
        CallResult::XaiMistralNative(DispatchResult::Ocr(CallType::Ocr))
    ));
}

#[tokio::test]
async fn the_dispatch_entry_reaches_native_realtime() {
    let context = context(None, UNIX_EPOCH);
    let event = serde_json::from_str(r#"{"type":"ping"}"#).unwrap();
    let answered = gateway("xai")
        .execute(
            Operation::XaiMistralNative(Box::new(DispatchRequest {
                call_id: String::from("call"),
                model_id: String::from("id"),
                config: None,
                client: None,
                limits: None,
                normalizer: Some(XaiRealtimeNormalizer::default()),
                action: DispatchAction::RealtimeEvent { event },
            })),
            &context,
        )
        .await
        .unwrap();
    assert!(matches!(
        answered,
        CallResult::XaiMistralNative(DispatchResult::RealtimeEvent { event: None, .. })
    ));
}

// an event without the route's session state is reported as the internal wiring gap it is
#[tokio::test]
async fn the_dispatch_entry_requires_the_realtime_state() {
    let Err(error) = gateway("xai")
        .execute(
            Operation::XaiMistralNative(Box::new(DispatchRequest {
                call_id: String::from("call"),
                model_id: String::from("id"),
                config: None,
                client: None,
                limits: None,
                normalizer: None,
                action: DispatchAction::RealtimeEvent {
                    event: serde_json::from_str(r#"{"type":"ping"}"#).unwrap(),
                },
            })),
            &context(None, UNIX_EPOCH),
        )
        .await
    else {
        panic!("expected a failure")
    };
    let DispatchError::Rejected {
        status, message, ..
    } = error
    else {
        panic!("wrong error: {error}")
    };
    assert_eq!(status, 500);
    assert_eq!(message, "the realtime event is missing its normalizer");
}

// the dispatch entry threads the route's config, client and decode limits into a native file read
#[tokio::test]
async fn the_dispatch_entry_carries_the_native_runtime() {
    let lookup = BTreeMap::<String, String>::new();
    let config = ConfigLoader { lookup }.load("{}").unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let server = serve(reply("200 OK", &[], BATCH), Duration::ZERO).unwrap();
    let mut target = deployment("id", Duration::from_secs(8));
    target.litellm_model = "xai/up".to_owned();
    target.api_base = format!("http://{}/v1", server.address);
    let dispatch = Dispatch::new(
        vec![target],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    );
    let answered = dispatch
        .execute(
            Operation::XaiMistralNative(Box::new(DispatchRequest {
                call_id: String::from("call"),
                model_id: String::from("id"),
                config: Some(config),
                client: Some(client),
                limits: Some(WireDecodeLimits {
                    max_json_bytes: 1024,
                    max_items: 128,
                    max_event_bytes: 64,
                }),
                normalizer: None,
                action: DispatchAction::RetrieveBatch(String::from("batch_a")),
            })),
            &context(None, UNIX_EPOCH),
        )
        .await
        .unwrap();
    let CallResult::XaiMistralNative(DispatchResult::Files(response)) = answered else {
        panic!("wrong result")
    };
    let Reply::Batch(job) = response.body else {
        panic!("wrong reply")
    };
    assert_eq!(job.id, "batch_a");
    let sent = server.finish().unwrap();
    assert!(sent.line.starts_with("GET /v1/batches/batch_a "));
}

// an entry without the route's runtime fails with the dispatch error that names the gap
#[tokio::test]
async fn the_dispatch_entry_reports_a_missing_native_runtime() {
    let Err(error) = gateway("xai")
        .execute(
            Operation::XaiMistralNative(Box::new(DispatchRequest {
                call_id: String::from("call"),
                model_id: String::from("id"),
                config: None,
                client: None,
                limits: None,
                normalizer: None,
                action: DispatchAction::List(None),
            })),
            &context(None, UNIX_EPOCH),
        )
        .await
    else {
        panic!("expected a failure")
    };
    let DispatchError::Rejected {
        status, message, ..
    } = error
    else {
        panic!("wrong error: {error}")
    };
    assert_eq!(status, 500);
    assert_eq!(
        message,
        "the native operation is missing its provider runtime"
    );
}

// the route's config, client and decode limits, as the file and batch actions carry them
fn native_runtime() -> (Config, ProxiedClient, WireDecodeLimits) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    (
        config,
        proxied_client(),
        WireDecodeLimits {
            max_json_bytes: 1024,
            max_items: 128,
            max_event_bytes: 64,
        },
    )
}

// LiteLLM's xAI batch call raises 401 for a missing key before it sends anything
#[tokio::test]
async fn the_dispatch_entry_reports_a_missing_xai_key() {
    let (config, client, limits) = native_runtime();
    let mut target = deployment("id", Duration::from_secs(8));
    target.litellm_model = "xai/up".to_owned();
    target.api_key = None;
    let dispatch = Dispatch::new(
        vec![target],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    );
    let create = serde_json::from_str(r#"{"input_file_id":"file-1"}"#).unwrap();
    let Err(error) = dispatch
        .execute(
            Operation::XaiMistralNative(Box::new(DispatchRequest {
                call_id: String::from("call"),
                model_id: String::from("id"),
                config: Some(config),
                client: Some(client),
                limits: Some(limits),
                normalizer: None,
                action: DispatchAction::CreateBatch(create),
            })),
            &context(None, UNIX_EPOCH),
        )
        .await
    else {
        panic!("expected a missing key failure")
    };
    let DispatchError::Rejected {
        status,
        error_type,
        code,
        ..
    } = error
    else {
        panic!("wrong error: {error}")
    };
    assert_eq!(
        (status, error_type.as_str(), code.as_str()),
        (401, "authentication_error", "401")
    );
}

// the create body runs before the request, so a missing input file is a 400
#[tokio::test]
async fn the_dispatch_entry_reports_a_missing_input_file() {
    let (config, client, limits) = native_runtime();
    let mut target = deployment("id", Duration::from_secs(8));
    target.litellm_model = "xai/up".to_owned();
    let dispatch = Dispatch::new(
        vec![target],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    );
    let create = serde_json::from_str(r#"{"metadata":{"name":"n"}}"#).unwrap();
    let Err(error) = dispatch
        .execute(
            Operation::XaiMistralNative(Box::new(DispatchRequest {
                call_id: String::from("call"),
                model_id: String::from("id"),
                config: Some(config),
                client: Some(client),
                limits: Some(limits),
                normalizer: None,
                action: DispatchAction::CreateBatch(create),
            })),
            &context(None, UNIX_EPOCH),
        )
        .await
    else {
        panic!("expected a missing input file failure")
    };
    let DispatchError::Rejected {
        status,
        error_type,
        code,
        ..
    } = error
    else {
        panic!("wrong error: {error}")
    };
    assert_eq!(
        (status, error_type.as_str(), code.as_str()),
        (400, "invalid_request_error", "400")
    );
}

// an upstream status reaches the caller as itself, classified the way LiteLLM classifies it
#[tokio::test]
async fn the_dispatch_entry_keeps_an_upstream_batch_status() {
    let (config, client, limits) = native_runtime();
    let server = serve(reply("429 Too Many Requests", &[], "busy"), Duration::ZERO).unwrap();
    let mut target = deployment("id", Duration::from_secs(8));
    target.litellm_model = "xai/up".to_owned();
    target.api_base = format!("http://{}/v1", server.address);
    let dispatch = Dispatch::new(
        vec![target],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    );
    let Err(error) = dispatch
        .execute(
            Operation::XaiMistralNative(Box::new(DispatchRequest {
                call_id: String::from("call"),
                model_id: String::from("id"),
                config: Some(config),
                client: Some(client),
                limits: Some(limits),
                normalizer: None,
                action: DispatchAction::RetrieveBatch(String::from("batch_a")),
            })),
            &context(None, UNIX_EPOCH),
        )
        .await
    else {
        panic!("expected an upstream failure")
    };
    let DispatchError::Rejected {
        status,
        error_type,
        code,
        ..
    } = error
    else {
        panic!("wrong error: {error}")
    };
    assert_eq!(
        (status, error_type.as_str(), code.as_str()),
        (429, "rate_limit_error", "429")
    );
}

// a call whose deadline already passed is rejected before any native work starts
#[tokio::test]
async fn the_dispatch_entry_rejects_an_expired_call() {
    let start = UNIX_EPOCH;
    let expired = context(start.checked_sub(Duration::from_secs(1)), start);
    let Err(error) = gateway("xai")
        .execute(
            Operation::XaiMistralNative(Box::new(DispatchRequest {
                call_id: String::from("call"),
                model_id: String::from("id"),
                config: None,
                client: None,
                limits: None,
                normalizer: None,
                action: DispatchAction::Ocr(CallType::Ocr),
            })),
            &expired,
        )
        .await
    else {
        panic!("expected an expired call")
    };
    assert!(matches!(error, DispatchError::DeadlineExpired { call_id } if call_id == "call"));
}

// the call's own deadline clamps the deployment timeout the native request travels with
#[tokio::test]
async fn a_short_caller_deadline_bounds_a_native_request() {
    let (config, client, limits) = native_runtime();
    let server = serve(reply("200 OK", &[], BATCH), Duration::from_millis(300)).unwrap();
    let mut target = deployment("id", Duration::from_secs(8));
    target.litellm_model = "xai/up".to_owned();
    target.api_base = format!("http://{}/v1", server.address);
    let dispatch = Dispatch::new(
        vec![target],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    );
    let bounded = context(Some(UNIX_EPOCH + Duration::from_millis(50)), UNIX_EPOCH);
    let Err(error) = dispatch
        .execute(
            Operation::XaiMistralNative(Box::new(DispatchRequest {
                call_id: String::from("call"),
                model_id: String::from("id"),
                config: Some(config),
                client: Some(client),
                limits: Some(limits),
                normalizer: None,
                action: DispatchAction::RetrieveBatch(String::from("batch_a")),
            })),
            &bounded,
        )
        .await
    else {
        panic!("the bounded request was not stopped")
    };
    let DispatchError::Rejected { message, .. } = error else {
        panic!("wrong error: {error}")
    };
    assert!(message.contains("deadline"), "{message}");
    let sent = server.finish().unwrap();
    assert!(sent.line.starts_with("GET /v1/batches/batch_a "));
}

// http_handler raises Timeout for a transport deadline, and Timeout carries status 408 (exceptions.py L374)
#[tokio::test]
async fn a_delayed_batch_creation_reports_408() {
    let (config, client, limits) = native_runtime();
    let server = serve(reply("200 OK", &[], BATCH), Duration::from_millis(300)).unwrap();
    let mut target = deployment("id", Duration::from_secs(8));
    target.litellm_model = "xai/up".to_owned();
    target.api_base = format!("http://{}/v1", server.address);
    let dispatch = Dispatch::new(
        vec![target],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    );
    let create = serde_json::from_str(r#"{"input_file_id":"file-1"}"#).unwrap();
    let bounded = context(Some(UNIX_EPOCH + Duration::from_millis(50)), UNIX_EPOCH);
    let Err(error) = dispatch
        .execute(
            Operation::XaiMistralNative(Box::new(DispatchRequest {
                call_id: String::from("call"),
                model_id: String::from("id"),
                config: Some(config),
                client: Some(client),
                limits: Some(limits),
                normalizer: None,
                action: DispatchAction::CreateBatch(create),
            })),
            &bounded,
        )
        .await
    else {
        panic!("the bounded creation was not stopped")
    };
    let DispatchError::Rejected { status, code, .. } = error else {
        panic!("wrong error: {error}")
    };
    assert_eq!((status, code.as_str()), (408, "408"));
    let sent = server.finish().unwrap();
    assert!(sent.line.starts_with("POST /v1/batches "), "{}", sent.line);
}

// a file read raises the same Timeout through http_handler, so its status is 408 as well
#[tokio::test]
async fn a_delayed_file_read_reports_408() {
    let (config, client, limits) = native_runtime();
    let server = serve(
        reply("200 OK", &[], r#"{"id":"file-1"}"#),
        Duration::from_millis(300),
    )
    .unwrap();
    let mut target = deployment("id", Duration::from_secs(8));
    target.litellm_model = "xai/up".to_owned();
    target.api_base = format!("http://{}/v1", server.address);
    let dispatch = Dispatch::new(
        vec![target],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    );
    let bounded = context(Some(UNIX_EPOCH + Duration::from_millis(50)), UNIX_EPOCH);
    let Err(error) = dispatch
        .execute(
            Operation::XaiMistralNative(Box::new(DispatchRequest {
                call_id: String::from("call"),
                model_id: String::from("id"),
                config: Some(config),
                client: Some(client),
                limits: Some(limits),
                normalizer: None,
                action: DispatchAction::ReadFile(String::from("file-1")),
            })),
            &bounded,
        )
        .await
    else {
        panic!("the bounded read was not stopped")
    };
    let DispatchError::Rejected { status, code, .. } = error else {
        panic!("wrong error: {error}")
    };
    assert_eq!((status, code.as_str()), (408, "408"));
    let sent = server.finish().unwrap();
    assert!(
        sent.line.starts_with("GET /v1/files/file-1 "),
        "{}",
        sent.line
    );
}
