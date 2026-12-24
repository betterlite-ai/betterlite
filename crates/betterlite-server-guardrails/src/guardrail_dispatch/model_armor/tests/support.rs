use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::str::from_utf8;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::settings::{GuardrailSettings, GuardrailSwitches};
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use betterlite_guardrails::guardrail_records::error::GuardrailSpanError;
use betterlite_guardrails::guardrail_records::record::{
    GuardrailInvocationRecord, GuardrailSpanSink,
};
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot;
use betterlite_vertex::token_cache::state::TokenState;
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::guardrail_dispatch::classes::GuardrailClasses;
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::stream::{StreamCall, VendorStream};
use crate::guardrail_dispatch::tests::test_ports::ports;
use crate::guardrail_dispatch::tests::{NoAssembly, install, runtime};
use crate::guardrails::callback_caps::traits::ProxyCallbackSource;

pub(super) const CREDENTIALS: &str = "credentials-text";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Recorded {
    path: String,
    body: String,
}

struct FixtureState {
    replies: Mutex<VecDeque<(u16, String)>>,
    recorded: Arc<Mutex<Vec<Recorded>>>,
}

pub(super) struct Fixture {
    pub(super) endpoint: String,
    recorded: Arc<Mutex<Vec<Recorded>>>,
    _server: JoinSet<io::Result<()>>,
}

impl Fixture {
    pub(super) fn calls(&self) -> usize {
        self.recorded.lock().unwrap().len()
    }

    pub(super) fn path(&self, index: usize) -> String {
        self.recorded.lock().unwrap()[index].path.clone()
    }

    pub(super) fn sent_text(&self, index: usize) -> String {
        let body = self.recorded.lock().unwrap()[index].body.clone();
        let sent: SentBody = serde_json::from_str(&body).unwrap();
        sent.user_prompt_data
            .or(sent.model_response_data)
            .unwrap()
            .text
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SentBody {
    user_prompt_data: Option<SentPrompt>,
    model_response_data: Option<SentPrompt>,
}

#[derive(Deserialize)]
struct SentPrompt {
    text: String,
}

async fn handle(State(state): State<Arc<FixtureState>>, uri: Uri, body: Bytes) -> Response {
    let body_text = from_utf8(&body).unwrap().to_owned();
    state.recorded.lock().unwrap().push(Recorded {
        path: uri.path().to_owned(),
        body: body_text,
    });
    let next = state.replies.lock().unwrap().pop_front();
    match next {
        Some((status, text)) => (StatusCode::from_u16(status).unwrap(), text).into_response(),
        None => (StatusCode::INTERNAL_SERVER_ERROR, "no reply scripted").into_response(),
    }
}

pub(super) async fn serve(replies: Vec<(u16, &'static str)>) -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let mut queue = VecDeque::new();
    for (status, reply) in replies {
        queue.push_back((status, reply.to_owned()));
    }
    let state = Arc::new(FixtureState {
        replies: Mutex::new(queue),
        recorded: Arc::clone(&recorded),
    });
    let app = Router::new()
        .route("/{*path}", post(handle))
        .with_state(state);
    let mut server = JoinSet::new();
    server.spawn(axum::serve(listener, app).into_future());
    Fixture {
        endpoint: format!("http://{address}"),
        recorded,
        _server: server,
    }
}

pub(super) struct FakeExecutor {
    loads: Mutex<VecDeque<Result<LoadedCredential, CredentialCacheError>>>,
    load_calls: AtomicUsize,
}

impl FakeExecutor {
    pub(super) fn scripted(tokens: Vec<&str>) -> Self {
        let mut loads = VecDeque::new();
        for token in tokens {
            loads.push_back(Ok(loaded(token)));
        }
        Self {
            loads: Mutex::new(loads),
            load_calls: AtomicUsize::new(0),
        }
    }

    pub(super) fn load_calls(&self) -> usize {
        self.load_calls.load(Ordering::SeqCst)
    }
}

fn loaded(token: &str) -> LoadedCredential {
    LoadedCredential {
        credential: Some(Arc::new(CredentialSnapshot {
            token: Some(SecretString::from(token)),
            state: Some(TokenState::Fresh),
            expires_at: None,
            expired: None,
            valid: None,
            quota_project_id: None,
            project_id: Some("project".to_owned()),
        })),
        project: Some("project".to_owned()),
    }
}

impl CredentialExecutor for FakeExecutor {
    fn load<'borrow>(
        &'borrow self,
        _credentials: Option<&'borrow ConfiguredCredentials>,
        _project: Option<&'borrow str>,
    ) -> BoxFuture<'borrow, Result<LoadedCredential, CredentialCacheError>> {
        self.load_calls.fetch_add(1, Ordering::SeqCst);
        let next = self.loads.lock().unwrap().pop_front();
        Box::pin(async move { next.unwrap_or(Err(CredentialCacheError::MissingCredentials)) })
    }

    fn refresh<'borrow>(
        &'borrow self,
        _credential: &'borrow CredentialSnapshot,
    ) -> BoxFuture<'borrow, Result<CredentialSnapshot, CredentialCacheError>> {
        Box::pin(async { Err(CredentialCacheError::MissingToken) })
    }
}

#[derive(Default)]
pub(super) struct RecordingSink {
    records: Mutex<Vec<GuardrailInvocationRecord>>,
}

impl RecordingSink {
    pub(super) fn records(&self) -> Vec<GuardrailInvocationRecord> {
        self.records.lock().unwrap().clone()
    }
}

impl GuardrailSpanSink for RecordingSink {
    fn emit(&self, record: &GuardrailInvocationRecord) -> Result<(), GuardrailSpanError> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record.clone());
        Ok(())
    }
}

pub(super) struct Armor {
    pub(super) live: Arc<LiveGuardrail>,
    pub(super) sink: Arc<RecordingSink>,
    pub(super) executor: Arc<FakeExecutor>,
    pub(super) fixture: Fixture,
    pub(super) callbacks: Arc<dyn ProxyCallbackSource>,
}

pub(super) fn config(
    endpoint: &str,
    credentials: Option<&str>,
    overrides: &[(&str, GuardrailValue)],
) -> String {
    let mut fields = BTreeMap::new();
    fields.insert("guardrail".to_owned(), text("model_armor"));
    fields.insert(
        "mode".to_owned(),
        GuardrailValue::Array(vec![
            text("pre_call"),
            text("during_call"),
            text("post_call"),
        ]),
    );
    fields.insert("default_on".to_owned(), GuardrailValue::Boolean(true));
    fields.insert("template_id".to_owned(), text("template"));
    fields.insert("project_id".to_owned(), text("project"));
    fields.insert("location".to_owned(), text("us-central1"));
    fields.insert("api_endpoint".to_owned(), text(endpoint));
    fields.insert(
        "sanitize_error_detail".to_owned(),
        GuardrailValue::Boolean(true),
    );
    fields.insert("fail_on_error".to_owned(), GuardrailValue::Boolean(true));
    if let Some(credential_text) = credentials {
        fields.insert("credentials".to_owned(), text(credential_text));
    }
    for (override_key, override_value) in overrides {
        fields.insert((*override_key).to_owned(), override_value.clone());
    }
    serde_json::to_string(&fields).unwrap()
}

pub(super) async fn armor_for(
    replies: Vec<(u16, &'static str)>,
    credentials: Option<&str>,
    tokens: Vec<&str>,
    overrides: &[(&str, GuardrailValue)],
) -> Armor {
    let fixture = serve(replies).await;
    let params = config(&fixture.endpoint, credentials, overrides);
    let sink = Arc::new(RecordingSink::default());
    let executor = Arc::new(FakeExecutor::scripted(tokens));
    let mut settings = ports();
    let sink_port: Arc<dyn GuardrailSpanSink + Send + Sync> = Arc::<RecordingSink>::clone(&sink);
    settings.sink = sink_port;
    let executor_port: Arc<dyn CredentialExecutor> = Arc::<FakeExecutor>::clone(&executor);
    settings.vertex.executor = executor_port;
    let (held, store) = runtime(settings);
    install(&held, "armor", &params).await;
    let classes = Arc::new(GuardrailClasses::new(held, store));
    let live = classes.live("armor").await.unwrap();
    Armor {
        live,
        sink,
        executor,
        fixture,
        callbacks: classes.callbacks(),
    }
}

pub(super) async fn armor(replies: Vec<(u16, &'static str)>) -> Armor {
    armor_for(replies, Some(CREDENTIALS), vec!["token"], &[]).await
}

pub(super) fn text(raw: &str) -> GuardrailValue {
    GuardrailValue::Text(raw.to_owned())
}

pub(super) fn value(source: &str) -> GuardrailValue {
    serde_json::from_str(source).unwrap()
}

pub(super) fn object_from(source: &str) -> Object {
    serde_json::from_str(source).unwrap()
}

pub(super) fn prompt_data(content: &str) -> Object {
    let mut message = BTreeMap::new();
    message.insert("role".to_owned(), text("user"));
    message.insert("content".to_owned(), text(content));
    let mut data = BTreeMap::new();
    data.insert(
        "messages".to_owned(),
        GuardrailValue::Array(vec![GuardrailValue::Object(message)]),
    );
    data
}

pub(super) fn json_values(source: &str) -> Vec<GuardrailValue> {
    serde_json::from_str(source).unwrap()
}

pub(super) fn json_items(values: Vec<GuardrailValue>) -> Vec<StreamItem> {
    values.into_iter().map(StreamItem::Json).collect()
}

pub(super) fn at<'entry>(
    item: &'entry GuardrailValue,
    key: &str,
) -> Option<&'entry GuardrailValue> {
    match item {
        GuardrailValue::Object(fields) => fields.get(key),
        GuardrailValue::Null
        | GuardrailValue::Boolean(_)
        | GuardrailValue::SignedInteger(_)
        | GuardrailValue::UnsignedInteger(_)
        | GuardrailValue::Decimal(_)
        | GuardrailValue::Text(_)
        | GuardrailValue::Array(_) => None,
    }
}

pub(super) fn array(item: &GuardrailValue) -> &[GuardrailValue] {
    let GuardrailValue::Array(items) = item else {
        panic!("expected a JSON array");
    };
    items
}

pub(super) fn stream_json(item: &StreamItem) -> &GuardrailValue {
    let StreamItem::Json(body) = item else {
        panic!("expected a JSON stream item");
    };
    body
}

pub(super) fn stream_text(item: &StreamItem) -> &str {
    let StreamItem::Bytes(bytes) = item else {
        panic!("expected a byte stream item");
    };
    from_utf8(bytes).unwrap()
}

pub(super) fn joined_text(items: &[StreamItem]) -> String {
    items.iter().map(stream_text).collect()
}

pub(super) fn text_at<'data>(data: &'data Object, key: &str, field: &str) -> Option<&'data str> {
    let Some(GuardrailValue::Object(bucket)) = data.get(key) else {
        return None;
    };
    match bucket.get(field) {
        Some(GuardrailValue::Text(entry)) => Some(entry.as_str()),
        Some(
            GuardrailValue::Null
            | GuardrailValue::Boolean(_)
            | GuardrailValue::SignedInteger(_)
            | GuardrailValue::UnsignedInteger(_)
            | GuardrailValue::Decimal(_)
            | GuardrailValue::Array(_)
            | GuardrailValue::Object(_),
        )
        | None => None,
    }
}

pub(super) fn has_bucket_key(data: &Object, key: &str, field: &str) -> bool {
    matches!(
        data.get(key),
        Some(GuardrailValue::Object(bucket)) if bucket.contains_key(field)
    )
}

pub(super) fn applied_names(data: &Object, key: &str) -> Vec<String> {
    let Some(GuardrailValue::Object(bucket)) = data.get(key) else {
        return Vec::new();
    };
    let Some(GuardrailValue::Array(items)) = bucket.get("applied_guardrails") else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for item in items {
        if let GuardrailValue::Text(name) = item {
            names.push(name.clone());
        }
    }
    names
}

pub(super) fn blocked(error: GuardrailFailure) -> (u16, IndexMap<String, GuardrailValue>) {
    let GuardrailFailure::HttpObject { status, detail } = error else {
        panic!("expected a blocked guardrail failure");
    };
    (status, detail)
}

pub(super) async fn stream_through(
    live: &LiveGuardrail,
    data: &mut Object,
    items: Vec<StreamItem>,
) -> Vec<StreamItem> {
    let (writer, input) = mpsc::channel(32);
    for item in items {
        writer.send(item).await.unwrap();
    }
    drop(writer);
    let (output, mut reader) = mpsc::channel(32);
    let key: UserApiKey = BTreeMap::new();
    let stream: StreamCall<'_, NoAssembly> = StreamCall::Vendor(VendorStream {
        key: &key,
        data,
        input,
        output,
    });
    let returned = live.streaming_iterator(stream).await.unwrap();
    assert!(returned.is_none());
    let mut received = Vec::new();
    while let Some(item) = reader.recv().await {
        received.push(item);
    }
    received
}

pub(super) fn assert_responses_scan(sent: &str) {
    assert!(sent.starts_with("hello"));
    assert!(sent.ends_with("\nappended"));
    assert!(sent.contains(r#""id":"fc_1""#));
    assert!(sent.contains(r#""id":"ct_1""#));
    assert!(sent.contains(r#""id":"call_abc""#));
    assert!(sent.contains(r#""id":"other""#));
    assert!(sent.contains(r#""id":"call_""#));
    assert!(sent.contains(r#""name":"custom_tool""#));
    assert!(sent.contains(r#""name":"lookup""#));
    assert!(sent.contains(r#""arguments":"{\"q\":1}""#));
    assert!(sent.contains(r#""arguments":"raw""#));
    assert!(sent.contains(r#""provider_specific_fields":{"vendor":"x"}"#));
    assert!(sent.contains(r#""index":1"#));
}

pub(super) fn mismatched_hook_base() -> GuardrailBase {
    let settings = GuardrailSettings {
        supported_event_hooks: Some(vec![GuardrailEventHooks::PreCall]),
        event_hook: Some(LitellmParamsMode::One("post_call".to_owned())),
        guardrail_name: None,
        default_on: false,
        mask_request_content: false,
        mask_response_content: false,
        violation_message_template: None,
        end_session_after_n_fails: None,
        on_violation: None,
        realtime_violation_message: None,
        on_sensitive_data: None,
        sensitive_data_route_to_model: None,
        sticky_session_routing: true,
        run_in_parallel: false,
        scan_raw_request: false,
        only_scan_new_messages: false,
        timeout: None,
        switches: GuardrailSwitches::default(),
    };
    GuardrailBase::new(settings, false).unwrap()
}
