#![cfg(test)]

use super::{CHAT_PATH, before_auth, keepalive::Dispatch, prepare};
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::tests::{
    TEAM_PUBLIC, install_team_deployments, load_config, router_from_config,
};
use crate::router_views::RouterViews;
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::{router, state_for};
use crate::state::ServerState;
use async_trait::async_trait;
use axum::routing::post as post_route;
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{Request, StatusCode},
    response::Response,
};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::ParsedBody;
use betterlite_http_fixture::{
    reply::reply,
    server::{Serving, serve},
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt as _;

use super::{
    responses::{Capture, convert},
    stream::{CursorGenerator, Translation, translate},
};
use crate::app::inference::{pre_call::pre_call_step, stream_generator::stream_generator};
use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall as _, PreCallInput};
use crate::sse_data_generator::types::{ItemStream, StreamSource};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_chat_dispatch::input::StreamStamps;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as Hidden;
use futures_util::{
    StreamExt as _,
    stream::{BoxStream, iter, pending},
};
use std::time::SystemTime;
use std::{io, str};
use tokio::sync::{Notify, OnceCell};
use tokio::time::timeout;

use betterlite_core::api::cursor_responses_compat::{
    CursorResponsesCompatInput, Dialect, ServedModelLookup, parse_variant,
};
use betterlite_prompts::arguments::json::Object;
use rstest::rstest;

#[rstest]
#[case::flat(r#"{"tools":[{"type":"custom","name":"ApplyPatch","format":{"type":"text"}},{"type":"function","name":"read_file","parameters":{"type":"object"}}],"tool_choice":{"type":"function","name":"read_file"}}"#,
r#"{"tools":[{"type":"custom","custom":{"name":"ApplyPatch","format":{"type":"text"}}},{"type":"function","function":{"name":"read_file","parameters":{"type":"object"}}}],"tool_choice":{"type":"function","function":{"name":"read_file"}}}"#)]
#[case::grammar(r#"{"tool_choice":{"type":"custom","name":"patch","description":"edit","format":{"type":"grammar","definition":"start: patch","syntax":"lark"}}}"#,
r#"{"tool_choice":{"type":"custom","custom":{"name":"patch","description":"edit","format":{"type":"grammar","grammar":{"definition":"start: patch","syntax":"lark"}}}}}"#)]
#[case::strict(r#"{"tools":[{"type":"function","name":"run","description":"exec","strict":false}]}"#,
r#"{"tools":[{"type":"function","function":{"name":"run","description":"exec","strict":false}}]}"#)]
#[case::passthrough(r#"{"tools":["auto","none",null,42,{"type":"function","description":"no name"},{"type":"search","name":"net"}],"tool_choice":"required"}"#,
r#"{"tools":["auto","none",null,42,{"type":"function","description":"no name"},{"type":"search","name":"net"}],"tool_choice":"required"}"#)]
#[case::unknown(r#"{"tools":42,"tool_choice":{"type":"custom","name":"raw","format":{"type":"future","other":7}}}"#,
r#"{"tools":42,"tool_choice":{"type":"custom","custom":{"name":"raw","format":{"type":"future","other":7}}}}"#)]
fn tool_envelope(#[case] flat: &str, #[case] nested: &str) {
    let chat = input(nested);
    let response = input(flat);
    assert_eq!(response.clone().normalize(Dialect::Chat).body, chat.body);
    assert_eq!(chat.normalize(Dialect::Responses).body, response.body);
}

#[test]
fn mixed_envelopes() {
    let mixed = input(
        r#"{"tools":[{"type":"custom","name":"ignored","description":"top","custom":{"name":"nested","format":{"type":"grammar","syntax":"lark"}},"strict":false},{"type":"function","name":"flat","function":{},"format":"invalid"},{"type":"custom","custom":3,"name":"x","format":"text"}],"tool_choice":null}"#,
    );
    let chat = mixed.clone().normalize(Dialect::Chat);
    let expected = input(
        r#"{"tools":[{"type":"custom","custom":{"name":"nested","description":"top","format":{"type":"grammar","grammar":{"syntax":"lark"}}}},{"type":"function","function":{"name":"flat"}},{"type":"custom","custom":{"name":"x","format":"text"}}],"tool_choice":null}"#,
    );
    assert_eq!(chat.body, expected.body);
    let flat = mixed.normalize(Dialect::Responses);
    assert_eq!(flat.body, expected.normalize(Dialect::Responses).body);
}

#[rstest]
#[case::both(r#"{"messages":[{"role":"user"}],"input":"hello"}"#, Dialect::Chat)]
#[case::empty(r#"{"messages":[]}"#, Dialect::Chat)]
#[case::null(r#"{"messages":null}"#, Dialect::Chat)]
#[case::empty_stub(r#"{"messages":[],"input":[]}"#, Dialect::Responses)]
#[case::null_stub(r#"{"messages":null,"input":null}"#, Dialect::Responses)]
#[case::input_only(r#"{"input":"hello"}"#, Dialect::Responses)]
#[case::neither("{}", Dialect::Responses)]
fn body_detection(#[case] source: &str, #[case] expected: Dialect) {
    let body = input(source);
    assert_eq!(body.dialect(), expected);
    assert_eq!(body.clone().normalize(expected).body, body.body);
}

fn input(body: &str) -> CursorResponsesCompatInput {
    CursorResponsesCompatInput {
        body: serde_json::from_str::<Object>(body).unwrap(),
    }
}

struct Catalog;
impl ServedModelLookup for Catalog {
    fn is_recognized_model(&self, model: &str) -> bool {
        matches!(model, "claude-opus-5" | "claude-opus-5-thinking-none")
    }
    fn is_team_public_model(&self, model: &str) -> bool {
        matches!(model, "team" | "team-fast")
    }
    fn matches_model_pattern(&self, model: &str) -> bool {
        matches!(model, "wild" | "wild-thinking-max")
    }
}

#[rstest]
#[case::chat(
    r#"{"model":"claude-opus-5-thinking-xhigh-fast","messages":[]}"#,
    r#"{"model":"claude-opus-5","messages":[],"reasoning_effort":"xhigh"}"#
)]
#[case::bare(r#"{"model":"claude-opus-5-fast"}"#, r#"{"model":"claude-opus-5"}"#)]
#[case::explicit(
    r#"{"model":"claude-opus-5-thinking-high","messages":[],"reasoning_effort":"low"}"#,
    r#"{"model":"claude-opus-5","messages":[],"reasoning_effort":"low"}"#
)]
#[case::explicit_null(
    r#"{"model":"team-thinking-high","messages":null,"reasoning_effort":null}"#,
    r#"{"model":"team","messages":null,"reasoning_effort":null}"#
)]
#[case::nested(
    r#"{"model":"wild-thinking-medium","reasoning":{"effort":"low"}}"#,
    r#"{"model":"wild","reasoning":{"effort":"low"}}"#
)]
#[case::summary(
    r#"{"model":"team-thinking-minimal","reasoning":{"summary":"auto","effort":""}}"#,
    r#"{"model":"team","reasoning":{"summary":"auto","effort":"minimal"}}"#
)]
#[case::replace(
    r#"{"model":"wild-thinking-high","reasoning":42}"#,
    r#"{"model":"wild","reasoning":{"effort":"high"}}"#
)]
#[case::insert(
    r#"{"model":"claude-opus-5-thinking-max","input":"a"}"#,
    r#"{"model":"claude-opus-5","input":"a","reasoning":{"effort":"max"}}"#
)]
fn variant_resolution(#[case] source: &str, #[case] expected: &str) {
    let mut request = input(source);
    assert!(request.resolve(Some(&Catalog)));
    assert_eq!(request.body, input(expected).body);
}

#[rstest]
#[case::missing("{}")]
#[case::number(r#"{"model":42}"#)]
#[case::recognized(r#"{"model":"claude-opus-5-thinking-none"}"#)]
#[case::public(r#"{"model":"team-fast"}"#)]
#[case::pattern(r#"{"model":"wild-thinking-max"}"#)]
#[case::unknown(r#"{"model":"other-fast"}"#)]
#[case::ordinary(r#"{"model":"other"}"#)]
fn untouched(#[case] source: &str) {
    let mut request = input(source);
    assert!(!request.resolve(Some(&Catalog)));
    assert_eq!(request.body, input(source).body);
}

#[rstest]
#[case::none("a-thinking-none", "a", Some("none"))]
#[case::low("a-thinking-low", "a", Some("low"))]
#[case::last("a-thinking-high-thinking-max-fast", "a-thinking-high", Some("max"))]
#[case::unknown("a-thinking-extreme-fast", "a-thinking-extreme", None)]
#[case::empty("-thinking-high", "-thinking-high", None)]
#[case::once("a-fast-fast", "a-fast", None)]
fn suffix(#[case] model: &str, #[case] base: &str, #[case] effort: Option<&str>) {
    assert_eq!(parse_variant(model), (base, effort));
    let mut absent = input(r#"{"model":"team-thinking-low"}"#);
    assert!(!absent.resolve(None));
}

const VARIANT: &str =
    r#"{"model":"claude-opus-5-thinking-high","messages":[{"role":"user","content":"hello"}]}"#;
const RESPONSE: &str = r#"{"id":"resp_a","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o","output":[{"type":"message","id":"msg_a","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hello","annotations":[]}]}],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#;
const CHAT: &str = r#"{"id":"chatcmpl-fixed","object":"chat.completion","created":1741476542,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}"#;

pub(super) fn server(model: &str, base: &str, settings: &str) -> Arc<ServerState> {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let source = format!(
        "model_list:\n  - model_name: {model}\n    litellm_params: {{model: openai/gpt-4o, api_base: '{base}/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\n{settings}"
    );
    let config = loader.load(&source).unwrap();
    let state = state_for(&config);
    if state.shared.router_views.current().is_none() {
        assert!(
            state
                .shared
                .router
                .install_from_config(&config, false, RouterConstruction::default())
                .unwrap()
        );
    }
    state
}

fn application(state: Arc<ServerState>) -> Router {
    router(state, Router::new(), Router::new())
}

fn post(body: &str) -> Request<Body> {
    Request::post(CHAT_PATH)
        .header("authorization", "Bearer sk-test-master")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

async fn json(response: Response) -> JsonValue {
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn pre_auth() {
    let state = server("claude-opus-5", "http://127.0.0.1:1", "");
    let mut request = post(VARIANT);
    request.extensions_mut().insert(Arc::clone(&state));
    let resolved = before_auth(request).await.unwrap();
    let visible = resolved.extensions().get::<ParsedBody>().unwrap().visible();
    assert_eq!(&visible["model"], "claude-opus-5");
    assert_eq!(&visible["reasoning_effort"], "high");
    let bytes = to_bytes(resolved.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<JsonValue>(&bytes).unwrap(),
        serde_json::to_value(visible).unwrap()
    );
    let mut malformed = post("{");
    malformed.extensions_mut().insert(Arc::clone(&state));
    let unchanged = before_auth(malformed).await.unwrap();
    assert!(unchanged.extensions().get::<ParsedBody>().is_none());
    assert_eq!(to_bytes(unchanged.into_body(), 4096).await.unwrap(), "{");
    let mut scalar = post("42");
    scalar.extensions_mut().insert(state);
    let rejected = before_auth(scalar).await.unwrap();
    assert_eq!(to_bytes(rejected.into_body(), 4096).await.unwrap(), "42");
}

#[test]
fn router_view() {
    let live = router_from_config(&load_config(), false);
    install_team_deployments(&live);
    let handle = RouterHandle::new(Some(live));
    let views = RouterViews {
        handle: Arc::new(handle),
    };
    let view = views.current().unwrap();
    assert!(view.is_recognized_model("chat"));
    assert!(!view.is_recognized_model("missing"));
    assert!(view.is_team_public_model(TEAM_PUBLIC));
    assert!(!view.is_team_public_model("chat"));
    assert!(view.matches_model_pattern("wild-gpt"));
    assert!(!view.matches_model_pattern("team-wild-gpt"));
    assert!(!view.matches_model_pattern("missing"));
}

#[test]
fn team_wildcard_resolution() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "model_list:\n  - model_name: team-wild-gpt\n    litellm_params: {model: openai/gpt-4o}\n",
    )
    .unwrap();
    let live = router_from_config(&config, false);
    install_team_deployments(&live);
    let views = RouterViews {
        handle: Arc::new(RouterHandle::new(Some(live))),
    };
    let view = views.current().unwrap();
    let mut request = input(r#"{"model":"team-wild-gpt-thinking-high","messages":[]}"#);
    assert!(request.resolve(Some(&view)));
    assert_eq!(
        request.body,
        input(r#"{"model":"team-wild-gpt","messages":[],"reasoning_effort":"high"}"#).body
    );
}

#[test]
fn provider_qualified_pattern() {
    let source =
        "model_list:\n  - model_name: 'openai/gpt-*'\n    litellm_params: {model: openai/gpt-4o}\n";
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    let live = router_from_config(&config, false);
    let views = RouterViews {
        handle: Arc::new(RouterHandle::new(Some(live))),
    };
    let view = views.current().unwrap();
    assert!(view.matches_model_pattern("gpt-4o"));
    assert!(!view.matches_model_pattern("claude-3-opus-20240229"));
}

#[rstest]
#[case::unversioned("/cursor/models?scope=expand&healthy_only=true")]
#[case::versioned("/cursor/v1/models?scope=bad&include_metadata=true")]
#[tokio::test]
async fn model_routes(#[case] path: &str) {
    let app = application(server("gpt-4o", "http://127.0.0.1:1", ""));
    let request = Request::get(path)
        .header("authorization", "Bearer sk-test-master")
        .header("anthropic-version", "2023-06-01")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let expected: JsonValue = serde_json::from_str(concat!(
        r#"{"object":"list","data":[{"id":"gpt-4o","object":"model","created":1677610602,"owned_by":"openai","#,
        r#""mode":"chat","max_input_tokens":128000,"max_output_tokens":16384}]}"#
    ))
    .unwrap();
    assert_eq!(json(response).await, expected);
}

enum Key {
    Unknown,
    Capped,
    Fallback,
}
#[async_trait]
impl MasterKeyResolver for Key {
    async fn resolve(&self, _hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        let source = match self {
            Self::Unknown => {
                return Err(AuthFailure::Http {
                    detail: "invalid virtual key".to_owned(),
                    param: None,
                    status_code: 401,
                    invalid_virtual_key: false,
                });
            }
            Self::Capped => {
                r#"{"token":"stored-hash","model_max_budget":{"claude-opus-5":{"max_budget":0,"budget_duration":"1d"}}}"#
            }
            Self::Fallback => {
                r#"{"token":"stored-hash","models":["claude-opus-5","backup"],"model_max_budget":{"claude-opus-5":{"max_budget":0,"budget_duration":"1d"}},"budget_fallbacks":{"claude-opus-5":["backup"]}}"#
            }
        };
        let fields = serde_json::from_str(source).unwrap();
        Ok(UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap())
    }
}

fn database(key: Key) -> Arc<ServerState> {
    let mut state = server("claude-opus-5", "http://127.0.0.1:1", "");
    Arc::get_mut(&mut state)
        .unwrap()
        .auth_key_validation
        .has_database = true;
    *state.master_database_auth.resolver.lock().unwrap() = Some(Arc::new(key));
    state
}

#[rstest]
#[case::models("/cursor/models", false)]
#[case::models_invalid("/cursor/models", true)]
#[case::versioned("/cursor/v1/models", false)]
#[case::versioned_invalid("/cursor/v1/models", true)]
#[case::chat(CHAT_PATH, false)]
#[case::chat_invalid(CHAT_PATH, true)]
#[tokio::test]
async fn auth(#[case] path: &str, #[case] invalid: bool) {
    let mut request = if path == CHAT_PATH {
        post(VARIANT)
    } else {
        Request::get(path).body(Body::empty()).unwrap()
    };
    request.headers_mut().remove("authorization");
    if invalid {
        request
            .headers_mut()
            .insert("authorization", "Bearer sk-invalid".parse().unwrap());
    }
    let response = application(database(Key::Unknown))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = json(response).await;
    let error = body.get("error").unwrap();
    assert_eq!(error.get("type").unwrap(), "auth_error");
    assert_eq!(error.get("param").unwrap(), "None");
    assert_eq!(error.get("code").unwrap(), "401");
}

#[tokio::test]
async fn budget() {
    let mut request = post(VARIANT);
    request
        .headers_mut()
        .insert("authorization", "Bearer sk-capped".parse().unwrap());
    let response = application(database(Key::Capped))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = json(response).await;
    let error = body.get("error").unwrap();
    assert_eq!(error.get("type").unwrap(), "budget_exceeded");
    assert_eq!(error.get("code").unwrap(), "422");
    assert!(
        error
            .get("message")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("exceeded budget for model=claude-opus-5")
    );
}

fn fixture(content_type: &str, body: &str) -> (Router, Serving) {
    let serving = serve(
        reply("200 OK", &[("content-type", content_type)], body),
        Duration::ZERO,
    )
    .unwrap();
    let state = server("gpt-4o", &format!("http://{}", serving.address), "");
    (application(state), serving)
}

#[tokio::test]
async fn chat_arm() {
    let (app, provider) = fixture("application/json", CHAT);
    let request = post(
        r#"{"model":"gpt-4o-fast","messages":[{"role":"user","content":"hello"}],"tools":[{"type":"custom","name":"ApplyPatch","format":{"type":"text"}},{"type":"function","name":"read_file","parameters":{"type":"object"}}],"tool_choice":{"type":"function","name":"read_file"}}"#,
    );
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json(response).await;
    assert_eq!(body.get("object").unwrap(), "chat.completion");
    assert!(body.get("output").is_none());
    let sent = provider.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    let data: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(data.pointer("/messages/0/content").unwrap(), "hello");
    assert_eq!(data.pointer("/tools/0/custom/name").unwrap(), "ApplyPatch");
    assert_eq!(data.pointer("/tools/1/function/name").unwrap(), "read_file");
    assert_eq!(
        data.pointer("/tool_choice/function/name").unwrap(),
        "read_file"
    );
}

#[tokio::test]
async fn responses_arm() {
    let (app, provider) = fixture("application/json", RESPONSE);
    let request = post(
        r#"{"model":"gpt-4o","input":[{"role":"user","content":"hello"}],"stream_options":{"include_usage":true},"tools":[{"type":"custom","custom":{"name":"patch"}},{"type":"function","function":{"name":"run","parameters":{"type":"object"}}}],"tool_choice":{"type":"function","function":{"name":"run"}}}"#,
    );
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json(response).await;
    assert_eq!(body.get("object").unwrap(), "chat.completion");
    assert_eq!(body.pointer("/choices/0/message/content").unwrap(), "hello");
    assert!(body.get("output").is_none());
    let sent = provider.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/responses HTTP/1.1");
    let data: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(data.pointer("/tools/0/name").unwrap(), "patch");
    assert_eq!(data.pointer("/tools/1/name").unwrap(), "run");
    assert_eq!(data.pointer("/tool_choice/name").unwrap(), "run");
    assert!(data.get("stream_options").is_none());
    assert_eq!(
        data.pointer("/metadata/litellm_api_version").unwrap(),
        env!("CARGO_PKG_VERSION")
    );
    assert!(
        data.pointer("/metadata/endpoint")
            .unwrap()
            .as_str()
            .unwrap()
            .ends_with(CHAT_PATH)
    );
}

#[tokio::test]
async fn stream_arm() {
    let events = format!(
        "data: {{\"type\":\"response.output_text.delta\",\"sequence_number\":1,\"item_id\":\"msg_a\",\"output_index\":0,\"content_index\":0,\"delta\":\"hello\"}}\n\ndata: {{\"type\":\"response.completed\",\"sequence_number\":2,\"response\":{RESPONSE}}}\n\ndata: [DONE]\n\n"
    );
    let (app, provider) = fixture("text/event-stream", &events);
    let response = app
        .oneshot(post(
            r#"{"model":"gpt-4o","input":"hello","stream":true,"stream_options":{"include_usage":true}}"#,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    let text = str::from_utf8(&bytes).unwrap();
    assert!(text.contains("chat.completion.chunk"));
    assert!(text.contains("hello"));
    assert!(!text.contains("response."));
    assert!(!text.contains("\"usage\""));
    assert!(text.contains("data: [DONE]"));
    let sent = provider.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/responses HTTP/1.1");
    let data: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert!(data.get("stream_options").is_none());
}

#[tokio::test]
async fn failed_after_delta() {
    let events = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"sequence_number\":1,\"item_id\":\"msg_a\",\"output_index\":0,\"content_index\":0,\"delta\":\"hello\"}\n\n",
        "data: {\"type\":\"error\",\"sequence_number\":2,\"error\":{\"type\":\"rate_limit_error\",\"message\":\"slow down\"}}\n\n",
        "data: [DONE]\n\n",
    );
    let (app, provider) = fixture("text/event-stream", events);
    let response = app
        .oneshot(post(r#"{"model":"gpt-4o","input":"hello","stream":true}"#))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    let text = str::from_utf8(&bytes).unwrap();
    let mut frames = text.lines().filter_map(|line| line.strip_prefix("data: "));
    let first = frames.next().unwrap();
    assert!(first.contains("hello"));
    assert!(first.contains("chat.completion.chunk"));
    let data: JsonValue = serde_json::from_str(frames.next().unwrap()).unwrap();
    assert_eq!(data.pointer("/error/code").unwrap(), "429");
    assert_eq!(data.pointer("/error/type").unwrap(), &JsonValue::Null);
    assert_eq!(data.pointer("/error/param").unwrap(), &JsonValue::Null);
    assert!(frames.next().is_none());
    assert_eq!(
        provider.finish().unwrap().line,
        "POST /v1/responses HTTP/1.1"
    );
}

#[tokio::test]
async fn full_result() {
    let item = StreamItem::Chunk(StreamChunk {
        body: serde_json::from_str(CHAT).unwrap(),
        kind: ChunkKind::ModelFull,
        hidden: JsonObject::new(),
    });
    let items = iter([Ok(item.clone())]).boxed();
    let mut translated = translate(
        items,
        Translation {
            model: String::from("chat"),
            selection: Arc::default(),
            server: server("chat", "http://127.0.0.1:1", ""),
        },
        ApiLimits::default(),
        StreamStamps::default(),
        Hidden::new(),
    );
    assert_eq!(translated.next().await.unwrap().unwrap(), item);
    assert!(translated.next().await.is_none());
}

async fn captured(state: &Arc<ServerState>, body: &str) -> Arc<Capture> {
    let capture = Arc::new(Capture {
        step: pre_call_step(state),
        call: OnceCell::new(),
        admitted: Notify::new(),
    });
    let (parts, _body) = post(body).into_parts();
    let auth = default_management_auth(None).unwrap();
    capture
        .pre_call(PreCallInput {
            data: serde_json::from_str(body).unwrap(),
            key: &auth,
            request: &parts,
            route_type: RouteType::Responses,
            version: None,
            model: None,
            skip_guardrails: false,
        })
        .await
        .unwrap();
    capture
}

pub(super) async fn generated_frames(
    state: Arc<ServerState>,
    items: ItemStream,
) -> (Arc<Capture>, BoxStream<'static, Result<Bytes, io::Error>>) {
    let body = r#"{"model":"gpt-4o","input":"hello","stream":true}"#;
    let capture = captured(&state, body).await;
    let generator = CursorGenerator {
        server: state,
        stamps: StreamStamps::default(),
        limits: ApiLimits::default(),
        capture: Arc::clone(&capture),
        factory: |server, cleanup| Box::pin(stream_generator(server, cleanup, None)),
        now: SystemTime::now,
    };
    let frames = generator.generate(GeneratorInput {
        response: StreamSource {
            items,
            hidden: JsonObject::new(),
            snapshot: None,
        },
        key: (),
        request_data: serde_json::from_str(body).unwrap(),
        request: None,
        responses_stream_errors: true,
    });
    (capture, frames)
}

#[tokio::test(start_paused = true)]
async fn keepalive() {
    let state = server(
        "gpt-4o",
        "http://127.0.0.1:1",
        "litellm_settings:\n  sse_keepalive_ping_interval_seconds: 5\n",
    );
    assert!(Dispatch::new(&state).interval.is_none());
    let (_capture, mut frames) = generated_frames(state, pending().boxed()).await;
    let frame = timeout(Duration::from_secs(6), frames.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(frame, ": ping\n\n");
}

#[rstest]
#[case::converted(StatusCode::OK, "application/json", CHAT)]
#[case::failed(StatusCode::BAD_REQUEST, "application/json", RESPONSE)]
#[case::stream(StatusCode::OK, "text/event-stream", RESPONSE)]
#[tokio::test]
async fn passthrough(
    #[case] status: StatusCode,
    #[case] mime: &str,
    #[case] payload: &'static str,
) {
    let state = server("gpt-4o", "http://127.0.0.1:1", "");
    let capture = Capture {
        step: pre_call_step(&state),
        call: OnceCell::new(),
        admitted: Notify::new(),
    };
    let mut answer = Response::new(Body::from(payload));
    *answer.status_mut() = status;
    answer
        .headers_mut()
        .insert("content-type", mime.parse().unwrap());
    let result = convert(
        answer,
        &capture,
        &state,
        StreamStamps::default(),
        ApiLimits::default(),
    )
    .await;
    assert_eq!(result.status(), status);
    assert_eq!(to_bytes(result.into_body(), 4096).await.unwrap(), payload);
}

#[test]
fn stream_options() {
    let data =
        input(r#"{"stream_options":{"include_usage":true},"metadata":{"stream_options":true}}"#);
    assert_eq!(data.clone().normalize(Dialect::Chat).body, data.body);
    assert_eq!(
        data.normalize(Dialect::Responses).body,
        input(r#"{"metadata":{"stream_options":true}}"#).body
    );
}

#[tokio::test]
async fn required_input() {
    let app = application(server("gpt-4o", "http://127.0.0.1:1", ""));
    let response = app.oneshot(post(r#"{"model":"gpt-4o"}"#)).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json(response).await;
    assert_eq!(
        body.pointer("/error/type").unwrap(),
        "invalid_request_error"
    );
    assert_eq!(body.pointer("/error/param").unwrap(), "input");
    assert_eq!(body.pointer("/error/code").unwrap(), "400");
}

#[rstest]
#[case::responses(
    r#"{"input":"hello","stream_options":{"include_usage":true}}"#,
    Dialect::Responses
)]
#[case::chat(r#"{"messages":[],"stream_options":{"include_usage":true},"tool_choice":{"type":"function","name":"read"}}"#,Dialect::Chat)]
#[tokio::test]
async fn cache_visibility(#[case] source: &str, #[case] expected: Dialect) {
    let mut request = post(source);
    let cached = ParsedBody::from_client_body(serde_json::from_str(source).unwrap());
    request.extensions_mut().insert(cached.clone());
    let (dialect, prepared) = prepare(request).await.unwrap();
    assert_eq!(dialect, expected);
    let visible = prepared.extensions().get::<ParsedBody>().unwrap().visible();
    assert!(visible.contains_key("stream_options"));
    let payload = to_bytes(prepared.into_body(), 4096).await.unwrap();
    let data: JsonValue = serde_json::from_slice(&payload).unwrap();
    match dialect {
        Dialect::Chat => {
            assert_eq!(data, serde_json::to_value(visible).unwrap());
            assert_eq!(data.pointer("/tool_choice/function/name").unwrap(), "read");
        }
        Dialect::Responses => {
            assert_eq!(visible, cached.visible());
            assert!(data.get("stream_options").is_none());
        }
    }
}

#[tokio::test]
async fn budget_fallback() {
    let echo = post_route(|request: Request<Body>| async move { request.into_body() });
    let app = with_key_auth(
        Router::new().route(CHAT_PATH, echo),
        &database(Key::Fallback),
    );
    let mut request = post(VARIANT);
    request
        .headers_mut()
        .insert("authorization", "Bearer sk-fallback".parse().unwrap());
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let data = json(response).await;
    assert_eq!(data.get("model").unwrap(), "backup");
    assert_eq!(data.get("reasoning_effort").unwrap(), "high");
}

#[tokio::test]
async fn no_router() {
    let untouched = before_auth(post(VARIANT)).await.unwrap();
    assert!(untouched.extensions().get::<ParsedBody>().is_none());
    assert_eq!(
        to_bytes(untouched.into_body(), 4096).await.unwrap(),
        VARIANT
    );
}

fn delayed_provider() -> (Router, Serving) {
    let events = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"sequence_number\":1,\"item_id\":\"msg_a\",\"output_index\":0,\"content_index\":0,\"delta\":\"hi\"}\n\n",
        "data: {\"type\":\"response.failed\",\"sequence_number\":2,\"response\":{\"id\":\"resp_a\",\"object\":\"response\",\"status\":\"failed\",\"model\":\"gpt-4o\",\"output\":[],\"error\":{\"type\":\"invalid_request_error\",\"code\":\"invalid_prompt\",\"message\":\"bad prompt\"}}}\n\n",
    );
    let provider = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], events),
        Duration::from_millis(150),
    )
    .unwrap();
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader.load(&format!(
        "general_settings:\n  master_key: sk-test-master\nlitellm_settings:\n  sse_keepalive_ping_interval_seconds: 0.01\nmodel_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openrouter/openai/gpt-4o, api_base: 'http://127.0.0.1:1/v1', api_key: sk-provider, weight: 0}}\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-provider, weight: 1}}\n",
        provider.address
    )).unwrap();
    (application(state_for(&config)), provider)
}

#[tokio::test]
async fn delayed_mixed_group() {
    let (app, provider) = delayed_provider();
    let response = app
        .oneshot(post(r#"{"model":"gpt-4o","input":"hello","stream":true}"#))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key("x-litellm-model-id"));
    assert!(response.headers().contains_key("x-litellm-call-id"));
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    let text = str::from_utf8(&bytes).unwrap();
    assert!(text.starts_with(": ping\n\n"));
    let mut frames = text.lines().filter_map(|line| line.strip_prefix("data: "));
    assert!(frames.next().unwrap().contains("chat.completion.chunk"));
    let error: JsonValue = serde_json::from_str(frames.next().unwrap()).unwrap();
    assert_eq!(error.pointer("/error/code").unwrap(), "400");
    assert_eq!(
        error.pointer("/error/type").unwrap(),
        "invalid_request_error"
    );
    assert!(frames.next().is_none());
    assert_eq!(
        provider.finish().unwrap().line,
        "POST /v1/responses HTTP/1.1"
    );
}
