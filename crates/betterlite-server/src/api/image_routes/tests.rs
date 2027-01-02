#![cfg(test)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::provider::Attempt;
use super::success::Logging;
use super::transport::RecordingClient;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::header::{HeaderName, HeaderValue};
use axum::http::{HeaderMap, Request};
use axum::response::Response;
use axum::{Extension, Router};
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::image_routes::decode_image_routes;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::api::request_form::values::{FormParts, PartValue};
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_core::operation::image_generation::{
    ImageGenerationCall as GenerationPort, ImageGenerationResult,
};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::app::inference::route_pre_call::tests::standalone::Admission;
use crate::auth::auth_identity::AuthContext;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::rewrites::CliOverrides;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::request_form::decode_request_form;
use crate::server::chat_setup::chat_executor;

use super::hooks::ImageHooks;
use super::operations::tests::offline_setup;
use super::{ImageCalls, ImageState, mount};

mod aliases;
mod auth;
mod edit;
mod logging;
mod model;
mod own_logging;
mod proxy_hooks;
mod router_calls;
mod wiring;

const ANSWER: &str = r#"{"created":1,"data":[{"b64_json":"YQ=="}]}"#;
const PROVIDER_LIMIT: &str = r#"{"error":{"message":"slow down","type":"rate_limit_error","param":null,"code":"provider_limit"}}"#;
const BOUNDARY: &str = "image-boundary";

type Records = Arc<Mutex<Vec<RecordedCall>>>;
type Events = Arc<Mutex<Vec<String>>>;

fn lock<Slot>(slot: &Mutex<Slot>) -> MutexGuard<'_, Slot> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

fn deployments(base: &str, names: &[&str]) -> String {
    let mut source = String::from("model_list:\n");
    for name in names {
        // the tests cover both edit families: gpt-image-1 keeps its own model, every other group serves DALL-E-2
        let model = if *name == "gpt-image-1" {
            "gpt-image-1"
        } else {
            "dall-e-2"
        };
        let _written = writeln!(
            source,
            "  - model_name: {name}\n    litellm_params:\n      model: openai/{model}\n      api_base: \"{base}/v1\"\n      api_key: sk-upstream"
        );
    }
    source
}

fn config_source(base: &str) -> String {
    let mut source = deployments(
        base,
        &["image-model", "dall-e-2", "openai/dall-e-2", "gpt-image-1"],
    );
    source
        .push_str("general_settings:\n  master_key: sk-test\nrouter_settings:\n  num_retries: 0\n");
    source
}

fn precedence_source(base: &str) -> String {
    let mut source = deployments(base, &["body", "path", "config", "complete", "image-model"]);
    source.push_str(
        "general_settings:\n  master_key: sk-test\n  image_generation_model: config\n  completion_model: complete\nlitellm_settings:\n  model_alias_map:\n    config: image-model\n",
    );
    source
}

fn plain_source(base: &str) -> String {
    let mut source = deployments(base, &["body", "path", "image-model", "gpt-image-1"]);
    source.push_str("general_settings:\n  master_key: sk-test\n");
    source
}

fn load(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("the config")
}

fn executor(config: &Config) -> Arc<ChatExecutor> {
    Arc::new(
        chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(7)).expect("the executor"),
    )
}

fn model_defaults(config: &Config) -> ModelDefaults {
    let moderation = &config.sections.moderation_model;
    ModelDefaults {
        completion_model: moderation.completion_model.clone(),
        image_generation_model: moderation.image_generation_model.clone(),
        moderation_model: moderation.moderation_model.clone(),
    }
}

fn caller() -> AuthContext {
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::<String, JsonData>::new()))
        .expect("the key");
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"caller","auth_method":"api_key"}"#,
    )
    .expect("the principal");
    principal.source_key = SourceKey(Some(key));
    AuthContext { principal }
}

#[derive(Clone)]
enum Mutation {
    Keep,
    ReplaceContent(String),
    SetMessages(JsonValue),
    GuardrailCharge,
    Fail(PreCallFailure),
    // the pre-call step writes this id into the data after the inner step minted the state's
    SetCallId(String),
    // a refusal whose data carries an id of its own
    Refuse(PreCallFailure, String),
}

#[derive(Clone)]
struct RecordedCall {
    data: JsonMap,
    model: Option<String>,
    route: &'static str,
}

struct RecordingPreCall {
    inner: Arc<dyn PreCall<UserAPIKeyAuth>>,
    records: Records,
    events: Events,
    mutation: Mutex<Mutation>,
}

impl RecordingPreCall {
    fn records(&self) -> Vec<RecordedCall> {
        lock(&self.records).clone()
    }

    fn events(&self) -> Vec<String> {
        lock(&self.events).clone()
    }

    fn set_mutation(&self, mutation: Mutation) {
        *lock(&self.mutation) = mutation;
    }
}

#[async_trait]
impl PreCall<UserAPIKeyAuth> for RecordingPreCall {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        let route = if matches!(input.route_type, RouteType::ImageGeneration) {
            "image_generation"
        } else if matches!(input.route_type, RouteType::ImageEdit) {
            "image_edit"
        } else {
            "other"
        };
        lock(&self.records).push(RecordedCall {
            data: input.data.clone(),
            model: None,
            route,
        });
        lock(&self.events).push(String::from("pre_call"));
        let mutation = lock(&self.mutation).clone();
        if let Mutation::Fail(failure) | Mutation::Refuse(failure, _) = &mutation {
            let mut refused = input.data.clone();
            apply_mutation(&mutation, &mut refused);
            return Err(PreCallError {
                data: refused,
                failure: failure.clone(),
            });
        }
        let mut output = self.inner.pre_call(input).await?;
        let resolved = output
            .data
            .get("model")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        if let Some(record) = lock(&self.records).last_mut() {
            record.model = resolved;
        }
        apply_mutation(&mutation, &mut output.data);
        Ok(output)
    }
}

fn apply_mutation(mutation: &Mutation, data: &mut JsonMap) {
    match mutation {
        Mutation::ReplaceContent(text) => {
            if let Some(JsonValue::Array(items)) = data.get_mut("messages")
                && let Some(JsonValue::Object(message)) = items.first_mut()
            {
                message.insert(String::from("content"), JsonValue::String(text.clone()));
            }
        }
        Mutation::SetMessages(value) => {
            data.insert(String::from("messages"), value.clone());
        }
        Mutation::GuardrailCharge => {
            let metadata = r#"{"standard_logging_guardrail_information":[{"guardrail_cost":0.5}]}"#;
            data.insert(
                "litellm_metadata".to_owned(),
                serde_json::from_str(metadata).unwrap(),
            );
        }
        Mutation::SetCallId(id) | Mutation::Refuse(_, id) => {
            data.insert(
                String::from("litellm_call_id"),
                JsonValue::String(id.clone()),
            );
        }
        Mutation::Keep | Mutation::Fail(_) => {}
    }
}

fn step(config: &Config, model_defaults: ModelDefaults) -> PreCallStep<MessagesKey> {
    let settings = PreCallSettings {
        fallback_errors: config.sections.fallback_errors.clone(),
        pre_call: config.sections.pre_call.clone(),
        overrides: CliOverrides::default(),
        user_model: None,
        model_defaults,
    };
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    PreCallStep::<MessagesKey>::standalone(settings, Arc::new(redactor))
}

fn recorder(config: &Config, defaults: ModelDefaults, events: &Events) -> RecordingPreCall {
    let inner: Arc<dyn PreCall<MessagesKey>> = Arc::new(step(config, defaults));
    RecordingPreCall {
        inner: Arc::new(Admission(inner)),
        records: Arc::new(Mutex::new(Vec::new())),
        events: Arc::clone(events),
        mutation: Mutex::new(Mutation::Keep),
    }
}

#[derive(Clone)]
enum HookBehavior {
    Keep,
    Mutate,
    FailPostSuccess,
    Hold(Arc<Held>),
}

// a post-success hook that signals it was reached and then waits to be released
struct Held {
    entered: Notify,
    release: Notify,
}

struct RecordingHooks {
    logging: Mutex<Option<Logging>>,
    events: Events,
    behavior: Mutex<HookBehavior>,
}

impl RecordingHooks {
    fn set_behavior(&self, behavior: HookBehavior) {
        *lock(&self.behavior) = behavior;
    }
}

#[async_trait]
impl ImageHooks for RecordingHooks {
    fn success_status(&self, _call_id: &str) {
        lock(&self.events).push(String::from("success_status"));
    }

    async fn post_call_hook(
        &self,
        _data: &mut JsonMap,
        _key: &UserAPIKeyAuth,
        reply: (JsonValue, &mut JsonMap),
        logging: Option<&Logging>,
    ) -> Result<JsonValue, ProxyHookError> {
        let (body, _) = reply;
        *lock(&self.logging) = logging.map(Arc::clone);
        lock(&self.events).push(String::from("post_success"));
        let behavior = lock(&self.behavior).clone();
        match behavior {
            HookBehavior::Keep => return Ok(body),
            HookBehavior::Mutate => {}
            // a held hook also changes the answer it accepts, so a logged success shows which body it logged
            HookBehavior::Hold(held) => {
                held.entered.notify_one();
                held.release.notified().await;
            }
            HookBehavior::FailPostSuccess => {
                return Err(ProxyHookError::Other(String::from(
                    "the post success hook refused",
                )));
            }
        }
        if let JsonValue::Object(mut fields) = body {
            fields.insert(String::from("mutated"), JsonValue::Bool(true));
            return Ok(JsonValue::Object(fields));
        }
        Ok(body)
    }

    async fn headers_hook(
        &self,
        _data: &JsonMap,
        _key: &UserAPIKeyAuth,
        _response: &JsonValue,
        _request_headers: &HeaderMap,
    ) -> HeaderMap {
        lock(&self.events).push(String::from("response_headers"));
        let mut headers = HeaderMap::new();
        if !matches!(*lock(&self.behavior), HookBehavior::Mutate) {
            return headers;
        }
        headers.insert(
            HeaderName::from_static("x-litellm-model-id"),
            HeaderValue::from_static("callback"),
        );
        headers
    }

    async fn failure(&self, _data: &JsonMap, _key: &UserAPIKeyAuth, _error: &ProxyHookError) {
        lock(&self.events).push(String::from("failure"));
    }
}

struct Fixture {
    server: Arc<ServerState>,
    router: Router,
    state: Arc<ImageState>,
    generation: Arc<RecordingPreCall>,
    edit: Arc<RecordingPreCall>,
    hooks: Arc<RecordingHooks>,
}

fn installed(config: &Config) -> Arc<ServerState> {
    let server = state_for(config);
    server
        .shared
        .router
        .install_from_config(config, false, RouterConstruction::default())
        .unwrap();
    server
}

impl Fixture {
    fn new(config: &Config, executor: Arc<ChatExecutor>) -> Self {
        let events: Events = Arc::new(Mutex::new(Vec::new()));
        let generation = Arc::new(recorder(config, ModelDefaults::default(), &events));
        let edit = Arc::new(recorder(config, model_defaults(config), &events));
        let hooks = Arc::new(RecordingHooks {
            logging: Mutex::default(),
            events: Arc::clone(&events),
            behavior: Mutex::new(HookBehavior::Keep),
        });
        let deployments = executor.deployments.clone();
        let sections = &config.sections;
        let state = Arc::new(ImageState {
            calls: Arc::new(ImageCalls {
                executor,
                generation: offline_setup(config, BTreeMap::new()),
            }),
            dispatch: Arc::new(Dispatch::new(
                deployments,
                Arc::new(NoRules),
                Arc::new(TracingCallLog),
            )),
            pre_call_generation: Arc::<RecordingPreCall>::clone(&generation),
            pre_call_edit: Arc::<RecordingPreCall>::clone(&edit),
            model_defaults: model_defaults(config),
            hooks: Arc::<RecordingHooks>::clone(&hooks),
            include_call_id: sections.error_body_call_id.include_call_id_in_error_body,
            detailed_timing: sections.detailed_timing,
            limits: ApiLimits::default(),
        });
        let server = installed(config);
        Self {
            router: mount(Arc::clone(&state)).layer(Extension(Arc::clone(&server))),
            server,
            state,
            generation,
            edit,
            hooks,
        }
    }

    fn events(&self) -> Vec<String> {
        self.generation.events()
    }
}

fn last_model(records: &[RecordedCall]) -> Option<String> {
    let record = records.last()?;
    record.model.clone()
}

struct Captured {
    head: String,
    body: Vec<u8>,
}

async fn provider(listener: &TcpListener, reply: (u16, &str)) -> Option<Captured> {
    let accept = timeout(Duration::from_millis(800), listener.accept()).await;
    let Ok(Ok((mut stream, _))) = accept else {
        return None;
    };
    let mut raw_head = Vec::new();
    loop {
        let mut byte = [0_u8; 1];
        if stream.read(&mut byte).await.expect("the request head") == 0 {
            break;
        }
        raw_head.push(byte[0]);
        if raw_head.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let head = decode_replacing_invalid(&raw_head).to_lowercase();
    let mut body = vec![0_u8; content_length(&head)];
    stream
        .read_exact(&mut body)
        .await
        .expect("the request body");
    let (status, answer) = reply;
    let response = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
        answer.len()
    );
    stream
        .write_all(response.as_bytes())
        .await
        .expect("the provider answer");
    Some(Captured { head, body })
}

fn content_length(head: &str) -> usize {
    head.lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or_default()
}

fn head_value(head: &str, name: &str) -> String {
    head.lines()
        .find_map(|line| line.strip_prefix(name))
        .map_or_else(String::new, |value| {
            value.trim_matches([':', ' ']).to_owned()
        })
}

fn json_of(captured: &Captured) -> JsonValue {
    serde_json::from_slice(&captured.body).expect("the provider request JSON")
}

fn form_of(captured: &Captured) -> FormParts {
    let content_type = head_value(&captured.head, "content-type");
    decode_request_form(
        &captured.body,
        content_type.as_bytes(),
        &ApiLimits::default(),
    )
    .expect("the provider multipart request")
}

fn field_text(form: &FormParts, name: &str) -> Option<String> {
    for part in &form.items {
        if part.name == name
            && let PartValue::Text(text) = &part.value
        {
            return Some(text.clone());
        }
    }
    None
}

fn uploads_of(form: &FormParts) -> Vec<(String, String, Vec<u8>)> {
    let mut uploads = Vec::new();
    for part in &form.items {
        if let PartValue::Upload(upload) = &part.value {
            uploads.push((
                part.name.clone(),
                upload.filename.clone(),
                upload.content.clone(),
            ));
        }
    }
    uploads
}

struct Answer {
    status: u16,
    headers: HeaderMap,
    body: Option<JsonValue>,
}

async fn answer(response: Response) -> Answer {
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    Answer {
        status,
        headers,
        body: serde_json::from_slice(&bytes).ok(),
    }
}

fn header_of(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn with_caller(path: &str, content_type: &str, body: Vec<u8>) -> Request<Body> {
    let mut request = Request::post(path)
        .header("content-type", content_type)
        .body(Body::from(body))
        .expect("the request");
    request.extensions_mut().insert(TaskTracker::new());
    request.extensions_mut().insert(caller());
    request
}

fn generation_request(path: &str, body: &str) -> Request<Body> {
    with_caller(path, "application/json", body.as_bytes().to_vec())
}

fn generation_request_with_id(path: &str, body: &str, call_id: &str) -> Request<Body> {
    let mut request = with_caller(path, "application/json", body.as_bytes().to_vec());
    request.headers_mut().insert(
        HeaderName::from_static("x-litellm-call-id"),
        HeaderValue::try_from(call_id).expect("the call id"),
    );
    request
}

fn multipart(parts: &[(&str, Option<&str>, &str)]) -> (String, Vec<u8>) {
    let mut body = Vec::new();
    for (name, filename, text) in parts {
        let disposition = filename.as_ref().map_or_else(
            || format!("form-data; name=\"{name}\""),
            |file| format!("form-data; name=\"{name}\"; filename=\"{file}\""),
        );
        body.extend_from_slice(
            format!("--{BOUNDARY}\r\nContent-Disposition: {disposition}\r\n\r\n{text}\r\n")
                .as_bytes(),
        );
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={BOUNDARY}"), body)
}

fn edit_request(path: &str, parts: &[(&str, Option<&str>, &str)]) -> Request<Body> {
    let (content_type, body) = multipart(parts);
    with_caller(path, &content_type, body)
}

async fn exchange(
    fixture: &Fixture,
    listener: &TcpListener,
    request: Request<Body>,
    reply: (u16, &str),
) -> (Option<Captured>, Answer) {
    let (served, response) = tokio::join!(
        provider(listener, reply),
        fixture.router.clone().oneshot(request)
    );
    (served, answer(response.expect("the route answers")).await)
}

fn error_field(answer: &Answer, field: &str) -> JsonValue {
    let body = answer.body.as_ref().expect("a JSON body");
    body["error"][field].clone()
}

fn assert_envelope(answered: &Answer, expected: (u16, &str)) {
    assert_eq!(answered.status, expected.0);
    assert_eq!(error_field(answered, "type"), expected.1);
    assert_eq!(error_field(answered, "param"), JsonValue::Null);
    assert_eq!(error_field(answered, "code"), expected.0.to_string());
}

#[rstest]
#[case::default("", "configured")]
#[case::override_header(r#","headers":{"x-tenant":"caller"}"#, "caller")]
#[case::extra(r#","extra_headers":{"x-tenant":"extra"}"#, "extra")]
#[tokio::test]
async fn router_generation_headers(#[case] options: &str, #[case] expected: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut source = plain_source(&base);
    source.push_str(
        "router_settings:\n  default_litellm_params: {headers: {x-tenant: configured}}\n",
    );
    let config = load(&source);
    let fixture = Fixture::new(&config, executor(&config));
    let payload = format!(r#"{{"model":"image-model","prompt":"paint"{options}}}"#);
    let request = generation_request("/images/generations", &payload);
    let (sent, result) = exchange(&fixture, &listener, request, (200, ANSWER)).await;
    assert_eq!(result.status, 200, "{:?}", result.body);
    let captured = sent.unwrap();
    assert_eq!(head_value(&captured.head, "x-tenant"), expected);
    let body = json_of(&captured);
    assert!(body.get("headers").is_none());
    assert!(body.get("extra_headers").is_none());
}

async fn ignored_messages(fixture: &Fixture, listener: &TcpListener, replacement: JsonValue) {
    fixture
        .generation
        .set_mutation(Mutation::SetMessages(replacement));
    fixture.hooks.set_behavior(HookBehavior::Keep);
    let request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"old","model":"image-model"}"#,
    );
    let (served, answered) = exchange(fixture, listener, request, (200, ANSWER)).await;
    assert_eq!(answered.status, 200);
    let sent = json_of(&served.expect("one provider call"));
    assert_eq!(sent["prompt"], "old");
    assert!(sent.get("messages").is_none());
}

#[tokio::test]
async fn image_generation_hooks() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&config_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    mutated_generation(&fixture, &listener).await;
    ignored_messages(&fixture, &listener, JsonValue::Array(Vec::new())).await;
    ignored_messages(
        &fixture,
        &listener,
        JsonValue::String(String::from("not a list")),
    )
    .await;

    promptless_generation(&fixture, &listener).await;
    failed_post_success(&fixture, &listener).await;
}

async fn mutated_generation(fixture: &Fixture, listener: &TcpListener) {
    fixture
        .generation
        .set_mutation(Mutation::ReplaceContent(String::from("new")));
    fixture.hooks.set_behavior(HookBehavior::Mutate);
    let request = generation_request_with_id(
        "/v1/images/generations",
        r#"{"prompt":"old","model":"image-model","litellm_call_id":"forged"}"#,
        "call_image",
    );
    let (served, answered) = exchange(fixture, listener, request, (200, ANSWER)).await;
    assert_eq!(answered.status, 200);
    mutation_reached_pre_call(fixture);
    let sent = json_of(&served.expect("one provider call"));
    assert_eq!(sent["prompt"], "new");
    assert!(sent.get("messages").is_none());
    let body = answered.body.expect("a JSON body");
    assert_eq!(body["mutated"], true);
    assert_eq!(
        header_of(&answered.headers, "x-litellm-model-id").as_deref(),
        Some("callback")
    );
    assert_eq!(
        fixture.events(),
        [
            "pre_call",
            "success_status",
            "post_success",
            "response_headers"
        ]
    );
}

fn mutation_reached_pre_call(fixture: &Fixture) {
    let records = fixture.generation.records();
    let record = records.last().expect("one pre-call");
    assert_eq!(record.route, "image_generation");
    assert_eq!(
        record
            .data
            .get("litellm_call_id")
            .and_then(JsonValue::as_str),
        Some("call_image")
    );
    let messages = record.data.get("messages").expect("the synthetic message");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"], "old");
}

async fn promptless_generation(fixture: &Fixture, listener: &TcpListener) {
    fixture.generation.set_mutation(Mutation::Keep);
    let request = generation_request("/v1/images/generations", r#"{"model":"image-model"}"#);
    let (served, answered) = exchange(fixture, listener, request, (200, ANSWER)).await;
    assert_eq!(answered.status, 500);
    assert!(served.is_none());
    prompt_message_absent(fixture);

    let null_request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":null,"model":"image-model"}"#,
    );
    let (null_reply, null_status) = exchange(fixture, listener, null_request, (200, ANSWER)).await;
    assert_eq!(null_status.status, 200);
    let sent = json_of(&null_reply.expect("one provider call"));
    assert!(sent["prompt"].is_null());
    prompt_message_absent(fixture);
}

fn prompt_message_absent(fixture: &Fixture) {
    let records = fixture.generation.records();
    assert!(
        !records
            .last()
            .expect("one pre-call")
            .data
            .contains_key("messages")
    );
}

async fn failed_post_success(fixture: &Fixture, listener: &TcpListener) {
    fixture.generation.set_mutation(Mutation::Keep);
    fixture.hooks.set_behavior(HookBehavior::FailPostSuccess);
    let request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"old","model":"image-model"}"#,
    );
    let (served, answered) = exchange(fixture, listener, request, (200, ANSWER)).await;
    assert!(served.is_some());
    assert_eq!(answered.status, 500);
    assert_eq!(error_field(&answered, "type"), "internal_server_error");
    let events = fixture.events();
    assert_eq!(
        events[events.len().saturating_sub(4)..],
        ["pre_call", "success_status", "post_success", "failure"]
    );
}

async fn malformed_generation_body(fixture: &Fixture, listener: &TcpListener, body: &str) {
    let request = generation_request_with_id("/v1/images/generations", body, "call_err");
    let (served, answered) = exchange(fixture, listener, request, (200, ANSWER)).await;
    assert_eq!(answered.status, 500, "{body}");
    assert_eq!(error_field(&answered, "type"), "internal_server_error");
    assert_eq!(error_field(&answered, "param"), JsonValue::Null);
    assert_eq!(error_field(&answered, "code"), "500");
    assert_eq!(
        header_of(&answered.headers, "x-litellm-call-id").as_deref(),
        Some("call_err")
    );
    assert!(served.is_none());
}

#[tokio::test]
async fn image_error_envelopes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&config_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    malformed_generation_body(&fixture, &listener, r#"{"prompt":"#).await;
    malformed_generation_body(&fixture, &listener, "[1, 2, 3]").await;
    // a body that is not a JSON object never reaches the pre-call hook
    assert!(fixture.generation.records().is_empty());

    refused_pre_calls(&fixture, &listener).await;
    provider_limit(&fixture, &listener).await;
}

async fn refused_pre_calls(fixture: &Fixture, listener: &TcpListener) {
    fixture
        .generation
        .set_mutation(Mutation::Fail(PreCallFailure::Http {
            status: 403,
            detail: JsonValue::String(String::from("forbidden")),
        }));
    let request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"cat","model":"image-model"}"#,
    );
    let (served, answered) = exchange(fixture, listener, request, (200, ANSWER)).await;
    assert_envelope(&answered, (403, "permission_error"));
    assert!(served.is_none());

    fixture
        .generation
        .set_mutation(Mutation::Fail(proxy_failure()));
    let proxy_request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"cat","model":"image-model"}"#,
    );
    let (proxy_reply, proxy_status) =
        exchange(fixture, listener, proxy_request, (200, ANSWER)).await;
    assert_envelope(&proxy_status, (500, "internal_server_error"));
    assert!(proxy_reply.is_none());
}

fn proxy_failure() -> PreCallFailure {
    PreCallFailure::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
        message: String::from("boom"),
        error_type: String::new(),
        param: None,
        code: ExceptionCode::Absent,
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })))
}

async fn provider_limit(fixture: &Fixture, listener: &TcpListener) {
    fixture.generation.set_mutation(Mutation::Keep);
    let request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"cat","model":"image-model"}"#,
    );
    let (served, answered) = exchange(fixture, listener, request, (429, PROVIDER_LIMIT)).await;
    // litellm.RateLimitError carries its own throttling type and the "429" code
    assert_envelope(&answered, (429, "throttling_error"));
    assert!(served.is_some());
    // a failed call runs the failure hook once, through hook_step, so the port's failure stays out of it
    assert_eq!(
        fixture.events().last().map(String::as_str),
        Some("pre_call")
    );
}

fn replay_corpus(directory: &Path) -> usize {
    let mut replayed = 0_usize;
    for entry in fs::read_dir(directory).expect("the image route corpus") {
        let path = entry.expect("a seed").path();
        let bytes = fs::read(&path).expect("the seed bytes");
        drop(decode_image_routes(&bytes, &ApiLimits::default()));
        replayed = replayed.saturating_add(1);
    }
    replayed
}

#[test]
fn replays_corpus() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/image_routes");
    let replayed = replay_corpus(&directory);
    assert!(replayed >= 4, "replayed {replayed} seeds");
}

// Standalone adapter tests start with ImageCalls. The gateway supplies a fresh attempt itself.
impl ImageCalls {
    fn attempt(&self) -> Attempt<&Self> {
        Attempt {
            calls: self,
            client: RecordingClient::from(self),
        }
    }
}

#[async_trait]
impl GenerationPort for ImageCalls {
    async fn generate(
        &self,
        deployment: ChatDeployment,
        prompt: &str,
        optional_params: &ImageParams,
    ) -> Result<ImageGenerationResult, ImageRouteFailure> {
        self.attempt()
            .generate(deployment, prompt, optional_params)
            .await
    }
}
