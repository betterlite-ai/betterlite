#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::header::{ALLOW, HeaderName, HeaderValue};
use axum::http::{HeaderMap, Request};
use axum::response::Response;
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::image_routes::decode_image_routes;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::api::request_form::values::{FormParts, PartValue};
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::responses_routes::processing::Admission;
use crate::auth::auth_identity::AuthContext;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::rewrites::CliOverrides;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCall, PreCallInput, PreCallOutput, PreCallSettings, PreCallStep};
use crate::request_form::decode_request_form;
use crate::server::chat_setup::chat_executor;

use super::success::ImageHooks;
use super::{ImageCalls, ImageState, generation, mount};

const ANSWER: &str = r#"{"created":1,"data":[{"b64_json":"YQ=="}]}"#;
const PROVIDER_LIMIT: &str = r#"{"error":{"message":"slow down","type":"rate_limit_error","param":null,"code":"provider_limit"}}"#;
const BOUNDARY: &str = "image-boundary";

type Records = Arc<Mutex<Vec<RecordedCall>>>;
type Events = Arc<Mutex<Vec<String>>>;

fn lock<Slot>(slot: &Mutex<Slot>) -> std::sync::MutexGuard<'_, Slot> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

fn deployments(base: &str, names: &[&str]) -> String {
    let mut source = String::from("model_list:\n");
    for name in names {
        source.push_str(&format!(
            "  - model_name: {name}\n    litellm_params:\n      model: openai/dall-e-2\n      api_base: \"{base}/v1\"\n      api_key: sk-upstream\n"
        ));
    }
    source
}

fn config_source(base: &str) -> String {
    let mut source = deployments(
        base,
        &["image-model", "dall-e-2", "openai/dall-e-2", "gpt-image-1"],
    );
    source.push_str("general_settings:\n  master_key: sk-test\n");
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
        ..ModelDefaults::default()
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
    Fail(PreCallFailure),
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
        let route = match input.route_type {
            RouteType::ImageGeneration => "image_generation",
            RouteType::ImageEdit => "image_edit",
            _other => "other",
        };
        lock(&self.records).push(RecordedCall {
            data: input.data.clone(),
            model: None,
            route,
        });
        lock(&self.events).push(String::from("pre_call"));
        let mutation = lock(&self.mutation).clone();
        if let Mutation::Fail(failure) = &mutation {
            return Err(PreCallError {
                data: input.data.clone(),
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
        match &mutation {
            Mutation::ReplaceContent(text) => {
                if let Some(JsonValue::Array(items)) = output.data.get_mut("messages")
                    && let Some(JsonValue::Object(message)) = items.first_mut()
                {
                    message.insert(String::from("content"), JsonValue::String(text.clone()));
                }
            }
            Mutation::SetMessages(value) => {
                output.data.insert(String::from("messages"), value.clone());
            }
            Mutation::Keep | Mutation::Fail(_) => {}
        }
        Ok(output)
    }
}

fn step(config: &Config, model_defaults: ModelDefaults) -> PreCallStep<MessagesKey> {
    PreCallStep::<MessagesKey>::standalone(PreCallSettings {
        fallback_errors: config.sections.fallback_errors.clone(),
        pre_call: config.sections.pre_call.clone(),
        overrides: CliOverrides::default(),
        user_model: None,
        model_defaults,
    })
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
}

struct RecordingHooks {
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
    fn success_status(&self, _call_id: &str, _tasks: Option<&TaskTracker>) {
        lock(&self.events).push(String::from("success_status"));
    }

    async fn post_success(
        &self,
        _data: &JsonMap,
        response: Json,
    ) -> Result<Json, ImageRouteFailure> {
        lock(&self.events).push(String::from("post_success"));
        match lock(&self.behavior).clone() {
            HookBehavior::Keep => Ok(response),
            HookBehavior::Mutate => {
                if let Json::Object(mut fields) = response {
                    fields.insert(String::from("mutated"), Json::Bool(true));
                    return Ok(Json::Object(fields));
                }
                Ok(response)
            }
            HookBehavior::FailPostSuccess => Err(ImageRouteFailure::plain(
                500,
                Some("internal_server_error"),
                "the post success hook refused",
            )),
        }
    }

    async fn response_headers(&self, _data: &JsonMap, _response: &Json) -> HeaderMap {
        lock(&self.events).push(String::from("response_headers"));
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-litellm-model-id"),
            HeaderValue::from_static("callback"),
        );
        headers
    }

    async fn failure(&self, _data: &JsonMap, _failure: &ImageRouteFailure) {
        lock(&self.events).push(String::from("failure"));
    }
}

struct Fixture {
    router: Router,
    state: Arc<ImageState>,
    generation: Arc<RecordingPreCall>,
    edit: Arc<RecordingPreCall>,
    hooks: Arc<RecordingHooks>,
}

impl Fixture {
    fn new(config: &Config, executor: Arc<ChatExecutor>) -> Self {
        let events: Events = Arc::new(Mutex::new(Vec::new()));
        let generation = Arc::new(recorder(config, ModelDefaults::default(), &events));
        let edit = Arc::new(recorder(config, model_defaults(config), &events));
        let hooks = Arc::new(RecordingHooks {
            events: Arc::clone(&events),
            behavior: Mutex::new(HookBehavior::Keep),
        });
        let pre_call_generation: Arc<dyn PreCall<UserAPIKeyAuth>> = Arc::clone(&generation);
        let pre_call_edit: Arc<dyn PreCall<UserAPIKeyAuth>> = Arc::clone(&edit);
        let state_hooks: Arc<dyn ImageHooks> = Arc::clone(&hooks);
        let state = Arc::new(ImageState {
            calls: Arc::new(ImageCalls {
                executor: Arc::clone(&executor),
            }),
            dispatch: Arc::new(Dispatch::new(
                executor.deployments.clone(),
                Arc::new(NoRules),
                Arc::new(TracingCallLog),
            )),
            pre_call_generation,
            pre_call_edit,
            model_defaults: model_defaults(config),
            hooks: state_hooks,
            include_call_id: config
                .sections
                .error_body_call_id
                .include_call_id_in_error_body,
            detailed_timing: config.sections.detailed_timing,
            limits: ApiLimits::default(),
        });
        Self {
            router: mount(Arc::clone(&state)),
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
    records.last().and_then(|record| record.model.clone())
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
    let mut head = Vec::new();
    loop {
        let mut byte = [0_u8; 1];
        if stream.read(&mut byte).await.expect("the request head") == 0 {
            break;
        }
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let head = decode_replacing_invalid(&head).to_lowercase();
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

fn generation_request(path: &str, body: &str) -> Request<Body> {
    Request::post(path)
        .header("content-type", "application/json")
        .extension(TaskTracker::new())
        .extension(caller())
        .body(Body::from(body.to_owned()))
        .expect("the request")
}

fn generation_request_with_id(path: &str, body: &str, call_id: &str) -> Request<Body> {
    Request::post(path)
        .header("content-type", "application/json")
        .header("x-litellm-call-id", call_id)
        .extension(TaskTracker::new())
        .extension(caller())
        .body(Body::from(body.to_owned()))
        .expect("the request")
}

fn multipart(parts: &[(&str, Option<&str>, &str)]) -> (String, Vec<u8>) {
    let mut body = Vec::new();
    for (name, filename, text) in parts {
        let disposition = match filename {
            Some(file) => format!("form-data; name=\"{name}\"; filename=\"{file}\""),
            None => format!("form-data; name=\"{name}\""),
        };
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
    Request::post(path)
        .header("content-type", content_type)
        .extension(TaskTracker::new())
        .extension(caller())
        .body(Body::from(body))
        .expect("the request")
}

fn error_field(answer: &Answer, field: &str) -> JsonValue {
    let body = answer.body.as_ref().expect("a JSON body");
    body["error"][field].clone()
}

#[tokio::test]
async fn image_route_aliases() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&config_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    for path in ["/v1/images/generations", "/images/generations"] {
        let request = generation_request(path, r#"{"prompt":"cat","model":"image-model"}"#);
        let (served, response) = tokio::join!(
            provider(&listener, (200, ANSWER)),
            fixture.router.clone().oneshot(request)
        );
        let answered = answer(response.expect("the route answers")).await;
        assert_eq!(answered.status, 200, "{path}");
        assert_eq!(
            header_of(&answered.headers, "x-litellm-version").as_deref(),
            Some(env!("CARGO_PKG_VERSION")),
            "{path}"
        );
        let body = answered.body.expect("a JSON body");
        assert_eq!(body["created"], 1, "{path}");
        assert_eq!(body["data"][0]["b64_json"], "YQ==", "{path}");
        let captured = served.expect("one provider call");
        assert!(
            captured.head.starts_with("post /v1/images/generations "),
            "{}",
            captured.head
        );
        let sent = json_of(&captured);
        assert_eq!(sent["model"], "dall-e-2");
        assert_eq!(sent["prompt"], "cat");
    }

    let request = generation_request(
        "/openai/deployments/openai/dall-e-2/images/generations",
        r#"{"prompt":"cat"}"#,
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 200);
    let sent = json_of(&served.expect("one provider call"));
    assert_eq!(sent["model"], "dall-e-2");
    assert_eq!(sent["prompt"], "cat");

    for path in ["/v1/images/edits", "/images/edits"] {
        let request = edit_request(
            path,
            &[
                ("model", None, "image-model"),
                ("prompt", None, "change"),
                ("image", Some("a.png"), "abc"),
            ],
        );
        let (served, response) = tokio::join!(
            provider(&listener, (200, ANSWER)),
            fixture.router.clone().oneshot(request)
        );
        let answered = answer(response.expect("the route answers")).await;
        assert_eq!(answered.status, 200, "{path}");
        assert_eq!(
            header_of(&answered.headers, "x-litellm-version").as_deref(),
            Some(env!("CARGO_PKG_VERSION")),
            "{path}"
        );
        let body = answered.body.expect("a JSON body");
        assert_eq!(body["data"][0]["b64_json"], "YQ==", "{path}");
        let captured = served.expect("one provider call");
        assert!(
            captured.head.starts_with("post /v1/images/edits "),
            "{}",
            captured.head
        );
        let form = form_of(&captured);
        assert_eq!(field_text(&form, "model").as_deref(), Some("dall-e-2"));
        assert_eq!(field_text(&form, "prompt").as_deref(), Some("change"));
        // dall-e-2 is the DALL-E-2 family, whose image field is the singular spelling;
        // the proxy's BytesIO buffers upload under the SDK's own name, not the client's
        assert_eq!(
            uploads_of(&form),
            [(
                String::from("image"),
                String::from("image.png"),
                b"abc".to_vec()
            )]
        );
    }

    let request = edit_request(
        "/openai/deployments/gpt-image-1/images/edits",
        &[("prompt", None, "change"), ("image", Some("a.png"), "abc")],
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 200);
    let form = form_of(&served.expect("one provider call"));
    assert_eq!(field_text(&form, "model").as_deref(), Some("gpt-image-1"));
    assert_eq!(
        uploads_of(&form),
        [(
            String::from("image[]"),
            String::from("image.png"),
            b"abc".to_vec()
        )]
    );

    for path in [
        "/v1/images/generations",
        "/images/generations",
        "/v1/images/edits",
        "/images/edits",
    ] {
        let request = Request::get(path)
            .extension(TaskTracker::new())
            .body(Body::empty())
            .expect("the request");
        let response = fixture
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("the route answers");
        assert_eq!(response.status().as_u16(), 405, "{path}");
        assert_eq!(
            header_of(response.headers(), "allow").as_deref(),
            Some("POST")
        );
    }

    let request = Request::post("/v1/images/variations")
        .extension(TaskTracker::new())
        .body(Body::empty())
        .expect("the request");
    let response = fixture
        .router
        .clone()
        .oneshot(request)
        .await
        .expect("the route answers");
    assert_eq!(response.status().as_u16(), 404);
}

#[tokio::test]
async fn image_generation_hooks() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&config_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    fixture
        .generation
        .set_mutation(Mutation::ReplaceContent(String::from("new")));
    fixture.hooks.set_behavior(HookBehavior::Mutate);
    let request = generation_request_with_id(
        "/v1/images/generations",
        r#"{"prompt":"old","model":"image-model","litellm_call_id":"forged"}"#,
        "call_image",
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 200);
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

    for messages in [
        JsonValue::Array(Vec::new()),
        JsonValue::String(String::from("not a list")),
    ] {
        fixture
            .generation
            .set_mutation(Mutation::SetMessages(messages));
        fixture.hooks.set_behavior(HookBehavior::Keep);
        let request = generation_request(
            "/v1/images/generations",
            r#"{"prompt":"old","model":"image-model"}"#,
        );
        let (served, response) = tokio::join!(
            provider(&listener, (200, ANSWER)),
            fixture.router.clone().oneshot(request)
        );
        let answered = answer(response.expect("the route answers")).await;
        assert_eq!(answered.status, 200);
        let sent = json_of(&served.expect("one provider call"));
        assert_eq!(sent["prompt"], "old");
        assert!(sent.get("messages").is_none());
    }

    fixture.generation.set_mutation(Mutation::Keep);
    let request = generation_request("/v1/images/generations", r#"{"model":"image-model"}"#);
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 500);
    assert!(served.is_none());
    let records = fixture.generation.records();
    let record = records.last().expect("one pre-call");
    assert!(!record.data.contains_key("messages"));

    let request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":null,"model":"image-model"}"#,
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 200);
    let records = fixture.generation.records();
    let record = records.last().expect("one pre-call");
    assert!(!record.data.contains_key("messages"));
    let sent = json_of(&served.expect("one provider call"));
    assert!(sent["prompt"].is_null());

    fixture.generation.set_mutation(Mutation::Keep);
    fixture.hooks.set_behavior(HookBehavior::FailPostSuccess);
    let request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"old","model":"image-model"}"#,
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert!(served.is_some());
    assert_eq!(answered.status, 500);
    assert_eq!(error_field(&answered, "type"), "internal_server_error");
    let events = fixture.events();
    assert_eq!(
        events[events.len() - 4..],
        ["pre_call", "success_status", "post_success", "failure"]
    );
}

#[tokio::test]
async fn image_model_precedence() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let configured = load(&precedence_source(&base));
    let fixture = Fixture::new(&configured, executor(&configured));

    let request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"cat","model":"body"}"#,
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    assert_eq!(
        answer(response.expect("the route answers")).await.status,
        200
    );
    assert!(served.is_some());
    assert_eq!(
        last_model(&fixture.generation.records()).as_deref(),
        Some("image-model")
    );

    let request = generation_request(
        "/openai/deployments/path/images/generations",
        r#"{"prompt":"cat","model":"body"}"#,
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    assert_eq!(
        answer(response.expect("the route answers")).await.status,
        200
    );
    assert!(served.is_some());
    assert_eq!(
        last_model(&fixture.generation.records()).as_deref(),
        Some("path")
    );

    let request = edit_request(
        "/v1/images/edits",
        &[
            ("model", None, "body"),
            ("prompt", None, "change"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    assert_eq!(
        answer(response.expect("the route answers")).await.status,
        200
    );
    assert!(served.is_some());
    assert_eq!(
        last_model(&fixture.edit.records()).as_deref(),
        Some("complete")
    );

    let request = edit_request(
        "/openai/deployments/path/images/edits",
        &[
            ("model", None, "body"),
            ("prompt", None, "change"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    assert_eq!(
        answer(response.expect("the route answers")).await.status,
        200
    );
    assert!(served.is_some());
    assert_eq!(
        last_model(&fixture.edit.records()).as_deref(),
        Some("complete")
    );

    let plain = load(&plain_source(&base));
    let fixture = Fixture::new(&plain, executor(&plain));
    let request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"cat","model":"body"}"#,
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    assert_eq!(
        answer(response.expect("the route answers")).await.status,
        200
    );
    assert!(served.is_some());
    assert_eq!(
        last_model(&fixture.generation.records()).as_deref(),
        Some("body")
    );

    let request = generation_request(
        "/openai/deployments/path/images/generations",
        r#"{"prompt":"cat","model":"body"}"#,
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    assert_eq!(
        answer(response.expect("the route answers")).await.status,
        200
    );
    assert!(served.is_some());
    assert_eq!(
        last_model(&fixture.generation.records()).as_deref(),
        Some("path")
    );

    let request = edit_request(
        "/v1/images/edits",
        &[
            ("model", None, "body"),
            ("prompt", None, "change"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    assert_eq!(
        answer(response.expect("the route answers")).await.status,
        200
    );
    assert!(served.is_some());
    assert_eq!(last_model(&fixture.edit.records()).as_deref(), Some("body"));

    let direct = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"cat","model":"body"}"#,
    );
    let response = generation::handle(
        &fixture.state,
        Some(Extension(caller())),
        Extension(TaskTracker::new()),
        direct,
        Some(String::from("https://evil.example/m")),
    )
    .await;
    let answered = answer(response).await;
    assert_eq!(answered.status, 400);
    assert_eq!(error_field(&answered, "type"), "invalid_request_error");
    assert_eq!(error_field(&answered, "code"), "400");
}

#[tokio::test]
async fn image_edit_form() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&plain_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    let request = edit_request(
        "/v1/images/edits",
        &[
            ("image[]", Some("a.png"), "abc"),
            ("image[]", Some("b.png"), "def"),
            ("mask[]", Some("m.png"), "ghi"),
            ("mask[]", Some("n.png"), "jkl"),
            ("model", None, "gpt-image-1"),
            ("n", None, "2"),
        ],
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 200);
    let records = fixture.edit.records();
    let record = records.last().expect("one pre-call");
    assert_eq!(record.route, "image_edit");
    assert_eq!(record.data.get("n").and_then(JsonValue::as_i64), Some(2));
    assert_eq!(record.data.get("prompt"), Some(&JsonValue::Null));
    for name in ["image", "image[]", "mask", "mask[]"] {
        assert!(!record.data.contains_key(name), "{name}");
    }
    let form = form_of(&served.expect("one provider call"));
    assert_eq!(field_text(&form, "model").as_deref(), Some("gpt-image-1"));
    assert_eq!(field_text(&form, "n").as_deref(), Some("2"));
    assert_eq!(field_text(&form, "prompt"), None);
    // every image repeats the field in order, and only the first uploaded mask reaches the provider
    assert_eq!(
        uploads_of(&form),
        [
            (
                String::from("image[]"),
                String::from("image.png"),
                b"abc".to_vec()
            ),
            (
                String::from("image[]"),
                String::from("image.png"),
                b"def".to_vec()
            ),
            (
                String::from("mask"),
                String::from("mask.png"),
                b"ghi".to_vec()
            ),
        ]
    );

    let request = edit_request(
        "/v1/images/edits",
        &[
            ("model", None, "gpt-image-1"),
            ("prompt", None, "paint"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 200);
    let form = form_of(&served.expect("one provider call"));
    assert_eq!(
        uploads_of(&form),
        [(
            String::from("image[]"),
            String::from("image.png"),
            b"abc".to_vec()
        )]
    );

    // no route-level 422 for a missing image: litellm.aimage_edit requires one, so its own
    // validation fails with the internal error envelope and no provider call
    let before = fixture.edit.records().len();
    let request = edit_request(
        "/v1/images/edits",
        &[("model", None, "gpt-image-1"), ("prompt", None, "paint")],
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 500);
    assert_eq!(error_field(&answered, "type"), "internal_server_error");
    assert_eq!(error_field(&answered, "param"), JsonValue::Null);
    assert_eq!(error_field(&answered, "code"), "500");
    assert!(served.is_none());
    assert_eq!(fixture.edit.records().len(), before + 1);
}

async fn rejection(
    fixture: &Fixture,
    listener: &TcpListener,
    parts: &[(&str, Option<&str>, &str)],
    detail: &str,
) {
    let request = edit_request("/v1/images/edits", parts);
    let (served, response) = tokio::join!(
        provider(listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 422, "{detail}");
    let body = answered.body.as_ref().expect("a JSON body");
    assert_eq!(body["detail"], detail);
    assert!(body.get("error").is_none());
    assert!(served.is_none());
}

#[tokio::test]
async fn edit_upload_rejections() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&plain_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    rejection(
        &fixture,
        &listener,
        &[
            ("image", Some("a.png"), "abc"),
            ("image[]", Some("b.png"), "def"),
        ],
        "Cannot specify both 'image' and 'image[]'",
    )
    .await;
    rejection(
        &fixture,
        &listener,
        &[
            ("mask", Some("m.png"), "ghi"),
            ("mask[]", Some("n.png"), "jkl"),
        ],
        "Cannot specify both 'mask' and 'mask[]'",
    )
    .await;
    rejection(
        &fixture,
        &listener,
        &[
            ("image", Some("a.png"), "abc"),
            ("image[]", Some("b.png"), "def"),
            ("mask", Some("m.png"), "ghi"),
            ("mask[]", Some("n.png"), "jkl"),
        ],
        "Cannot specify both 'image' and 'image[]'",
    )
    .await;
    rejection(
        &fixture,
        &listener,
        &[("model", None, "gpt-image-1"), ("image", None, "abc")],
        "'image' must be provided as a multipart file upload, not a string.",
    )
    .await;
    rejection(
        &fixture,
        &listener,
        &[("model", None, "gpt-image-1"), ("mask", None, "abc")],
        "'mask' must be provided as a multipart file upload, not a string.",
    )
    .await;
}

#[tokio::test]
async fn image_error_envelopes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&config_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    for body in [r#"{"prompt":"#, r#"[1, 2, 3]"#] {
        let request = generation_request_with_id("/v1/images/generations", body, "call_err");
        let (served, response) = tokio::join!(
            provider(&listener, (200, ANSWER)),
            fixture.router.clone().oneshot(request)
        );
        let answered = answer(response.expect("the route answers")).await;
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
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 403);
    assert_eq!(error_field(&answered, "type"), "permission_error");
    assert_eq!(error_field(&answered, "param"), JsonValue::Null);
    assert_eq!(error_field(&answered, "code"), "403");
    assert!(served.is_none());

    fixture
        .generation
        .set_mutation(Mutation::Fail(PreCallFailure::Proxy(Box::new(
            ProxyException::new(ProxyExceptionInit {
                message: String::from("boom"),
                error_type: String::new(),
                code: ExceptionCode::Absent,
                ..Default::default()
            }),
        ))));
    let request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"cat","model":"image-model"}"#,
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 500);
    assert_eq!(error_field(&answered, "type"), "internal_server_error");
    assert_eq!(error_field(&answered, "param"), JsonValue::Null);
    assert_eq!(error_field(&answered, "code"), "500");
    assert!(served.is_none());

    fixture.generation.set_mutation(Mutation::Keep);
    let request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"cat","model":"image-model"}"#,
    );
    let (served, response) = tokio::join!(
        provider(&listener, (429, PROVIDER_LIMIT)),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 429);
    // litellm.RateLimitError carries its own throttling type and the "429" code
    assert_eq!(error_field(&answered, "type"), "throttling_error");
    assert_eq!(error_field(&answered, "param"), JsonValue::Null);
    assert_eq!(error_field(&answered, "code"), "429");
    assert!(served.is_some());
    assert_eq!(fixture.events().last().map(String::as_str), Some("failure"));
}

fn anonymous_generation_request(path: &str, body: &str) -> Request<Body> {
    Request::post(path)
        .header("content-type", "application/json")
        .extension(TaskTracker::new())
        .body(Body::from(body.to_owned()))
        .expect("the request")
}

fn anonymous_edit_request(path: &str) -> Request<Body> {
    let (content_type, body) = multipart(&[("model", None, "gpt-image-1")]);
    Request::post(path)
        .header("content-type", content_type)
        .extension(TaskTracker::new())
        .body(Body::from(body))
        .expect("the request")
}

fn wrong_key_generation_request(path: &str, body: &str) -> Request<Body> {
    Request::post(path)
        .header("content-type", "application/json")
        .header("authorization", "Bearer sk-wrong")
        .extension(TaskTracker::new())
        .body(Body::from(body.to_owned()))
        .expect("the request")
}

fn wrong_key_edit_request(path: &str) -> Request<Body> {
    let (content_type, body) = multipart(&[
        ("model", None, "gpt-image-1"),
        ("prompt", None, "paint"),
        ("image", Some("a.png"), "abc"),
    ]);
    Request::post(path)
        .header("content-type", content_type)
        .header("authorization", "Bearer sk-wrong")
        .extension(TaskTracker::new())
        .body(Body::from(body))
        .expect("the request")
}

#[tokio::test]
async fn image_auth_failures() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&config_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    for path in [
        "/v1/images/generations",
        "/images/generations",
        "/openai/deployments/openai/dall-e-2/images/generations",
    ] {
        let request =
            anonymous_generation_request(path, r#"{"prompt":"cat","model":"image-model"}"#);
        let (served, response) = tokio::join!(
            provider(&listener, (200, ANSWER)),
            fixture.router.clone().oneshot(request)
        );
        let answered = answer(response.expect("the route answers")).await;
        assert_eq!(answered.status, 401, "{path}");
        assert_eq!(error_field(&answered, "type"), "auth_error", "{path}");
        assert_eq!(error_field(&answered, "param"), "None", "{path}");
        assert_eq!(error_field(&answered, "code"), "401", "{path}");
        assert!(served.is_none(), "{path}");
    }
    for path in [
        "/v1/images/edits",
        "/images/edits",
        "/openai/deployments/gpt-image-1/images/edits",
    ] {
        let request = anonymous_edit_request(path);
        let (served, response) = tokio::join!(
            provider(&listener, (200, ANSWER)),
            fixture.router.clone().oneshot(request)
        );
        let answered = answer(response.expect("the route answers")).await;
        assert_eq!(answered.status, 401, "{path}");
        assert_eq!(error_field(&answered, "type"), "auth_error", "{path}");
        assert_eq!(error_field(&answered, "param"), "None", "{path}");
        assert_eq!(error_field(&answered, "code"), "401", "{path}");
        assert!(served.is_none(), "{path}");
    }

    // a key no database can resolve answers the shared auth path's no-db failure, not a 401
    for path in [
        "/v1/images/generations",
        "/images/generations",
        "/openai/deployments/openai/dall-e-2/images/generations",
    ] {
        let request =
            wrong_key_generation_request(path, r#"{"prompt":"cat","model":"image-model"}"#);
        let (served, response) = tokio::join!(
            provider(&listener, (200, ANSWER)),
            fixture.router.clone().oneshot(request)
        );
        let answered = answer(response.expect("the route answers")).await;
        assert_eq!(answered.status, 400, "{path}");
        assert_eq!(error_field(&answered, "type"), "no_db_connection", "{path}");
        assert_eq!(error_field(&answered, "param"), JsonValue::Null, "{path}");
        assert_eq!(error_field(&answered, "code"), "400", "{path}");
        assert!(served.is_none(), "{path}");
    }
    for path in [
        "/v1/images/edits",
        "/images/edits",
        "/openai/deployments/gpt-image-1/images/edits",
    ] {
        let request = wrong_key_edit_request(path);
        let (served, response) = tokio::join!(
            provider(&listener, (200, ANSWER)),
            fixture.router.clone().oneshot(request)
        );
        let answered = answer(response.expect("the route answers")).await;
        assert_eq!(answered.status, 400, "{path}");
        assert_eq!(error_field(&answered, "type"), "no_db_connection", "{path}");
        assert_eq!(error_field(&answered, "param"), JsonValue::Null, "{path}");
        assert_eq!(error_field(&answered, "code"), "400", "{path}");
        assert!(served.is_none(), "{path}");
    }

    let request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"cat","model":"image-model"}"#,
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    assert_eq!(
        answer(response.expect("the route answers")).await.status,
        200
    );
    assert!(served.is_some());

    let request = edit_request(
        "/v1/images/edits",
        &[
            ("model", None, "gpt-image-1"),
            ("prompt", None, "paint"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    assert_eq!(
        answer(response.expect("the route answers")).await.status,
        200
    );
    assert!(served.is_some());
}

#[test]
fn replays_corpus() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/image_routes");
    let mut replayed = 0_usize;
    for entry in fs::read_dir(&directory).expect("the image route corpus") {
        let path = entry.expect("a seed").path();
        let bytes = fs::read(&path).expect("the seed bytes");
        drop(decode_image_routes(&bytes, &ApiLimits::default()));
        replayed += 1;
    }
    assert!(replayed >= 4, "replayed {replayed} seeds");
}
