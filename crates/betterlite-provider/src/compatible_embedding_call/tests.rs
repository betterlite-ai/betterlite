#![cfg(test)]

mod send;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::compatible_embedding_settings::{Globals, Settings};
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, LogRecord, LogSink, PrePostEnv,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::Json;
use betterlite_openai::compatible_embedding::Mode;
use betterlite_openai::openai_base_config::Headers;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::DateTime;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::{CometapiEmbedding, SharedEmbedding, send_shared};
use crate::prepared::{PreparedChat, PreparedRequest};

const INIT: &str = r#"{"model":"gpt-4o","call_type":"embedding","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"fn-1","litellm_trace_id":"trace-1"}"#;
const REPLY: &str = r#"{"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.25]}],"model":"upstream","usage":{"prompt_tokens":1,"total_tokens":1}}"#;
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(5);

struct Discard;

impl LogSink for Discard {
    fn emit(&self, _record: LogRecord) {}
}

fn client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

async fn serve(listener: &TcpListener) -> String {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut request = Vec::new();
    loop {
        let mut chunk = [0_u8; 4096];
        let count = stream.read(&mut chunk).await.unwrap();
        assert!(count > 0);
        request.extend_from_slice(&chunk[..count]);
        let text = String::from_utf8(request.clone()).unwrap();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head
                .to_ascii_lowercase()
                .lines()
                .find_map(|line| line.strip_prefix("content-length: ")?.parse::<usize>().ok())
                .unwrap_or(0);
            if body.len() >= length {
                break;
            }
        }
    }
    let reply = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{REPLY}",
        REPLY.len()
    );
    stream.write_all(reply.as_bytes()).await.unwrap();
    String::from_utf8(request).unwrap()
}

const ENVIRONMENT: &[(&str, &str)] = &[
    ("OPENAI_LIKE_API_BASE", "http://env.example/v1"),
    ("OPENAI_LIKE_API_KEY", "sk-env"),
    ("COMETAPI_API_BASE", "https://comet.example/v1"),
    ("COMETAPI_KEY", "sk-cometapi-env"),
];

fn settings(environment: &[(&str, &str)]) -> Settings {
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    ConfigLoader { lookup }
        .load("")
        .expect("an empty config loads")
        .sections
        .compatible_embedding_settings
}

#[test]
fn the_handler_call_carries_the_shared_embedding_identity() {
    let input = Json::Text(String::from("a"));
    let options = IndexMap::new();
    let globals = Globals::default();
    let settings = settings(ENVIRONMENT);
    let supplied_key = SecretString::from(String::from("sk-explicit"));
    let embedding = SharedEmbedding {
        model: "m",
        input: &input,
        api_base: Some("https://explicit/v1"),
        api_key: Some(&supplied_key),
        optional_params: &options,
        headers: None,
        custom_endpoint: false,
        timeout: Duration::from_secs(30),
        mode: Mode::Async,
        globals: &globals,
        settings: &settings,
    };
    let explicit = embedding.handler_call();
    assert_eq!(explicit.api_base.as_deref(), Some("https://explicit/v1"));
    let explicit_key = explicit
        .api_key
        .as_ref()
        .map(|secret| secret.expose_secret().to_owned());
    assert_eq!(explicit_key.as_deref(), Some("sk-explicit"));
    let inherited = SharedEmbedding {
        api_base: None,
        api_key: None,
        ..embedding
    }
    .handler_call();
    assert_eq!(inherited.api_base.as_deref(), Some("http://env.example/v1"));
    let inherited_key = inherited
        .api_key
        .as_ref()
        .map(|secret| secret.expose_secret().to_owned());
    assert_eq!(inherited_key.as_deref(), Some("sk-env"));
}

#[rstest]
#[case::nonempty_headers_overwrite(Some(Headers::from([(String::from("x-new"), String::from("2"))])), true)]
#[case::absent_headers_leave_it(None, false)]
#[case::empty_headers_leave_it(Some(Headers::new()), false)]
fn caller_headers_only_replace_extra_headers_when_nonempty(
    #[case] headers: Option<Headers>,
    #[case] replaced: bool,
) {
    let input = Json::Text(String::from("a"));
    let existing = Json::Object(IndexMap::from([(
        String::from("x-old"),
        Json::Text(String::from("1")),
    )]));
    let options = IndexMap::from([(String::from("extra_headers"), existing.clone())]);
    let globals = Globals::default();
    let settings = settings(&[]);
    let embedding = SharedEmbedding {
        model: "m",
        input: &input,
        api_base: Some("https://explicit/v1"),
        api_key: None,
        optional_params: &options,
        headers: headers.as_ref(),
        custom_endpoint: false,
        timeout: Duration::from_secs(30),
        mode: Mode::Async,
        globals: &globals,
        settings: &settings,
    };
    let call = embedding.handler_call();
    let extra_headers = call
        .options
        .get("extra_headers")
        .expect("extra_headers stays");
    if replaced {
        assert_eq!(
            extra_headers,
            &Json::Object(IndexMap::from([(
                String::from("x-new"),
                Json::Text(String::from("2")),
            )]))
        );
    } else {
        assert_eq!(extra_headers, &existing);
    }
}

#[test]
fn the_call_keeps_the_original_input_timeout_mode_and_endpoint_flag() {
    let input = Json::List(vec![Json::Text(String::from("a"))]);
    let options = IndexMap::new();
    let globals = Globals::default();
    let settings = settings(&[]);
    let explicit_key = SecretString::from(String::from("sk-explicit"));
    let embedding = SharedEmbedding {
        model: "m",
        input: &input,
        api_base: Some("https://explicit/v1"),
        api_key: Some(&explicit_key),
        optional_params: &options,
        headers: None,
        custom_endpoint: true,
        timeout: Duration::from_secs(7),
        mode: Mode::Sync,
        globals: &globals,
        settings: &settings,
    };
    let call = embedding.handler_call();
    assert_eq!(call.model, "m");
    assert_eq!(call.input, input);
    assert_eq!(call.timeout, Duration::from_secs(7));
    assert_eq!(call.mode, Mode::Sync);
    assert!(call.custom_endpoint);
    assert!(call.headers.is_none());
}

fn prepared_cometapi_with_optional_params() -> Box<PreparedChat> {
    let input = PromptJson::List(vec![PromptJson::Text(String::from("a"))]);
    let options: Object = IndexMap::from([
        (
            String::from("dimensions"),
            PromptJson::Number(serde_json::Number::from(2_u32)),
        ),
        (String::from("user"), PromptJson::Text(String::new())),
    ]);
    let globals = Globals::default();
    let settings = settings(ENVIRONMENT);
    let embedding = CometapiEmbedding {
        model: "m",
        input: &input,
        optional_params: &options,
        api_base: None,
        api_key: None,
        timeout: Duration::from_secs(5),
        globals: &globals,
        settings: &settings,
    };
    let request = embedding.prepared().unwrap();
    let PreparedRequest::Embedding(chat) = request else {
        panic!("the CometAPI embedding is a prepared embedding request");
    };
    chat
}

#[test]
fn cometapi_prepared_request_uses_the_configuration_and_no_caller_headers() {
    let chat = prepared_cometapi_with_optional_params();
    assert_eq!(
        chat.http.url.as_str(),
        "https://comet.example/v1/embeddings"
    );
    assert_eq!(chat.http.deadline, Duration::from_secs(5));
    assert_eq!(
        chat.http.headers.get("Authorization").unwrap(),
        "Bearer sk-cometapi-env"
    );
    assert_eq!(
        chat.http.headers.get("Content-Type").unwrap(),
        "application/json"
    );
    let body: PromptJson = serde_json::from_slice(&chat.http.body).unwrap();
    assert_eq!(
        body,
        PromptJson::Object(IndexMap::from([
            (
                String::from("input"),
                PromptJson::List(vec![PromptJson::Text(String::from("a"))])
            ),
            (String::from("model"), PromptJson::Text(String::from("m"))),
            (
                String::from("dimensions"),
                PromptJson::Number(serde_json::Number::from(2_u32))
            ),
            (String::from("user"), PromptJson::Text(String::new())),
        ]))
    );
}

fn explicit_cometapi_request(text: &str, key: &SecretString) -> Box<PreparedChat> {
    let input = PromptJson::Text(text.to_owned());
    let options = Object::new();
    let settings = settings(ENVIRONMENT);
    let globals = Globals {
        api_base: Some(String::from("https://global/v1")),
        api_key: Some(SecretString::from(String::from("sk-api"))),
        openai_like_key: None,
        cometapi_key: Some(SecretString::from(String::from("sk-cometapi-global"))),
    };
    let request = CometapiEmbedding {
        model: "m",
        input: &input,
        optional_params: &options,
        api_base: Some("https://explicit/v1/"),
        api_key: Some(key),
        timeout: Duration::from_secs(5),
        globals: &globals,
        settings: &settings,
    }
    .prepared()
    .unwrap();
    let PreparedRequest::Embedding(chat) = request else {
        panic!("the CometAPI embedding is a prepared embedding request");
    };
    chat
}

#[test]
fn the_cometapi_request_falls_back_to_its_default_base_and_trims_a_caller_slash() {
    let input = PromptJson::Text(String::from("a"));
    let options = Object::new();
    let bare = settings(&[]);
    let bare_globals = Globals::default();
    let request = CometapiEmbedding {
        model: "m",
        input: &input,
        optional_params: &options,
        api_base: None,
        api_key: None,
        timeout: Duration::from_secs(5),
        globals: &bare_globals,
        settings: &bare,
    }
    .prepared()
    .unwrap();
    let PreparedRequest::Embedding(bare_chat) = request else {
        panic!("the CometAPI embedding is a prepared embedding request");
    };
    assert_eq!(
        bare_chat.http.url.as_str(),
        "https://api.cometapi.com/v1/embeddings"
    );
    assert_eq!(
        bare_chat.http.headers.get("Authorization").unwrap(),
        "Bearer None"
    );
    let supplied_key = SecretString::from(String::from("sk-explicit"));
    let explicit_chat = explicit_cometapi_request("a", &supplied_key);
    assert_eq!(
        explicit_chat.http.url.as_str(),
        "https://explicit/v1/embeddings"
    );
    assert_eq!(
        explicit_chat.http.headers.get("Authorization").unwrap(),
        "Bearer sk-explicit"
    );
}

#[tokio::test]
async fn cometapi_execute_sends_the_prepared_request_and_keeps_the_callers_model() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let input = PromptJson::Text(String::from("a"));
    let options = Object::new();
    let globals = Globals::default();
    let settings = settings(ENVIRONMENT);
    let key = SecretString::from(String::from("sk-explicit"));
    let embedding = CometapiEmbedding {
        model: "m",
        input: &input,
        optional_params: &options,
        api_base: Some(&base),
        api_key: Some(&key),
        timeout: Duration::from_secs(5),
        globals: &globals,
        settings: &settings,
    };
    let client = client();
    let (request, answer) = timeout(EXCHANGE_TIMEOUT, async {
        tokio::join!(serve(&listener), embedding.execute(&client))
    })
    .await
    .unwrap();
    let response = answer.unwrap();
    assert_eq!(response.model, "m");
    assert_eq!(response.data.len(), 1);
    assert!(request.starts_with("POST /v1/embeddings HTTP/1.1"));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-explicit")
    );
    assert!(request.contains(r#""model":"m""#));
}

fn logging_fixture(redactor: &Redactor) -> (LoggingState, PrePostEnv<'_>) {
    let state = LoggingState::new(
        serde_json::from_str::<LoggingInit>(INIT).unwrap(),
        CorrelationSetup {
            context: &mut CorrelationContext::default(),
            settings: CorrelationSettings::default(),
        },
        redactor,
        || "trace".to_owned(),
        Duration::default,
    )
    .unwrap();
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor,
        log: &Discard,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: DateTime::parse_from_rfc3339("2026-01-01T00:00:05+00:00").unwrap(),
    };
    (state, env)
}

#[tokio::test]
async fn the_shared_handler_plans_sends_and_finishes_the_original_call() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let input = Json::List(vec![Json::Text(String::from("a"))]);
    let options = IndexMap::new();
    let globals = Globals::default();
    let settings = settings(&[]);
    let key = SecretString::from(String::from("sk-explicit"));
    let embedding = SharedEmbedding {
        model: "m",
        input: &input,
        api_base: Some(&base),
        api_key: Some(&key),
        optional_params: &options,
        headers: None,
        custom_endpoint: false,
        timeout: Duration::from_secs(5),
        mode: Mode::Async,
        globals: &globals,
        settings: &settings,
    };
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let (mut state, env) = logging_fixture(&redactor);
    let client = client();
    let (request, answer) = timeout(EXCHANGE_TIMEOUT, async {
        tokio::join!(
            serve(&listener),
            send_shared(embedding.handler_call(), &client, &mut state, &env)
        )
    })
    .await
    .unwrap();
    let response = answer.unwrap();
    assert_eq!(response.model, "upstream");
    assert_eq!(response.data.len(), 1);
    assert!(request.starts_with("POST /v1/embeddings HTTP/1.1"));
    assert!(request.contains(r#""input":["a"]"#));
}
