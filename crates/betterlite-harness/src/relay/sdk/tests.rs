#![cfg(test)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use futures_util::StreamExt as _;
use futures_util::stream;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::SecretString;

use crate::endpoint::ModelEndpoint;
use crate::endpoint::errors::ErrorBody;
use crate::endpoint::route::Route;
use crate::relay::sdk::{
    LiteLlmSdk, SdkCallError, SdkCaller, SdkCalls, SdkChunk, SdkReply, call_sdk,
};
use crate::relay::tests::{
    ENDPOINT_MODEL, SDK_KEY, TokenPrices, dec, endpoint_with, fixed_prices, object, sdk_setup,
    token_text,
};
use crate::relay::{RelayReply, ReplyBody, ReplyStream};
use crate::types::JsonObject;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Which {
    Messages,
    Chat,
    Responses,
}

enum StubReply {
    Complete {
        body: JsonObject,
        hidden_cost: Option<Decimal>,
    },
    Stream(Vec<Result<SdkChunk, SdkCallError>>),
    Fail {
        error_type: String,
        message: String,
        status: Option<u16>,
    },
}

struct StubCalls {
    reply: Mutex<Option<StubReply>>,
    calls: Mutex<Vec<(Which, RequestMap)>>,
}

impl StubCalls {
    fn new(reply: StubReply) -> Self {
        Self {
            reply: Mutex::new(Some(reply)),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(Which, RequestMap)> {
        self.calls.lock().unwrap().clone()
    }

    fn record_call(&self, which: Which, args: RequestMap) {
        self.calls.lock().unwrap().push((which, args));
    }

    fn take_reply(&self) -> StubReply {
        self.reply.lock().unwrap().take().unwrap()
    }

    fn answer(&self, which: Which, args: RequestMap) -> Result<SdkReply, SdkCallError> {
        self.record_call(which, args);
        match self.take_reply() {
            StubReply::Complete { body, hidden_cost } => {
                Ok(SdkReply::Complete { body, hidden_cost })
            }
            StubReply::Stream(chunks) => Ok(SdkReply::Stream(stream::iter(chunks).boxed())),
            StubReply::Fail {
                error_type,
                message,
                status,
            } => Err(SdkCallError {
                error_type,
                message,
                status,
            }),
        }
    }
}

#[async_trait]
impl SdkCalls for StubCalls {
    async fn messages(&self, args: RequestMap) -> Result<SdkReply, SdkCallError> {
        self.answer(Which::Messages, args)
    }

    async fn chat(&self, args: RequestMap) -> Result<SdkReply, SdkCallError> {
        self.answer(Which::Chat, args)
    }

    async fn responses(&self, args: RequestMap) -> Result<SdkReply, SdkCallError> {
        self.answer(Which::Responses, args)
    }
}

struct TaggedCaller(&'static str);

#[async_trait]
impl SdkCaller for TaggedCaller {
    async fn call(&self, _args: RequestMap) -> Result<SdkReply, SdkCallError> {
        let body = object(&format!(r#"{{"call":"{}"}}"#, self.0));
        Ok(SdkReply::Complete {
            body,
            hidden_cost: None,
        })
    }
}

fn empty_reply() -> StubReply {
    StubReply::Complete {
        body: object("{}"),
        hidden_cost: None,
    }
}

fn plain_endpoint() -> Arc<ModelEndpoint> {
    endpoint_with(sdk_setup(), fixed_prices("0.001"))
}

fn keyed_endpoint() -> Arc<ModelEndpoint> {
    let mut setup = sdk_setup();
    setup.api_key = Some(SecretString::from(SDK_KEY.to_owned()));
    endpoint_with(setup, fixed_prices("0.001"))
}

fn called(fake: &StubCalls) -> (Which, RequestMap) {
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    calls.into_iter().next().unwrap()
}

fn first_args(fake: &StubCalls) -> RequestMap {
    called(fake).1
}

fn text_arg(args: &RequestMap, name: &str) -> String {
    match args.get(name) {
        Some(Json::Text(text)) => text.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => panic!("the {name} argument is not a string"),
    }
}

fn stream_options(args: &RequestMap) -> IndexMap<String, Json> {
    match args.get("stream_options") {
        Some(Json::Object(options)) => options.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => panic!("stream_options is not an object"),
    }
}

fn json_parts(reply: RelayReply) -> (u16, JsonObject) {
    match reply {
        RelayReply::Json {
            status,
            body: ReplyBody::Answer(body),
        } => (status, body),
        RelayReply::Json { .. } | RelayReply::Stream { .. } => panic!("expected a JSON answer"),
    }
}

fn error_parts(reply: RelayReply) -> (u16, ErrorBody) {
    let RelayReply::Json {
        status,
        body: ReplyBody::Error(body),
    } = reply
    else {
        panic!("expected an error reply");
    };
    (status, body)
}

fn stream_parts(reply: RelayReply) -> (u16, Option<&'static str>, ReplyStream) {
    match reply {
        RelayReply::Stream {
            status,
            media_type,
            body,
            ..
        } => (status, media_type, body),
        RelayReply::Json { .. } => panic!("expected a stream reply"),
    }
}

fn reply_body(reply: SdkReply) -> JsonObject {
    match reply {
        SdkReply::Complete { body, .. } => body,
        SdkReply::Stream(_) => panic!("expected a complete reply"),
    }
}

async fn drain(mut body: ReplyStream) -> Vec<u8> {
    let mut collected = Vec::new();
    while let Some(chunk) = body.next().await {
        collected.extend_from_slice(&chunk.unwrap());
    }
    collected
}

#[tokio::test]
async fn the_messages_route_calls_messages() {
    let fake = StubCalls::new(empty_reply());
    let reply = call_sdk(
        plain_endpoint(),
        &fake,
        Route::Messages,
        object(r#"{"model":"m"}"#),
    )
    .await;
    let (status, body) = json_parts(reply);
    assert_eq!(status, 200);
    assert_eq!(body, object("{}"));
    let (which, _) = called(&fake);
    assert_eq!(which, Which::Messages);
}

#[tokio::test]
async fn the_chat_route_calls_chat() {
    let fake = StubCalls::new(empty_reply());
    let reply = call_sdk(
        plain_endpoint(),
        &fake,
        Route::Chat,
        object(r#"{"model":"m"}"#),
    )
    .await;
    let (status, _) = json_parts(reply);
    assert_eq!(status, 200);
    let (which, _) = called(&fake);
    assert_eq!(which, Which::Chat);
}

#[tokio::test]
async fn the_responses_route_calls_responses() {
    let fake = StubCalls::new(empty_reply());
    let reply = call_sdk(
        plain_endpoint(),
        &fake,
        Route::Responses,
        object(r#"{"model":"m"}"#),
    )
    .await;
    let (status, _) = json_parts(reply);
    assert_eq!(status, 200);
    let (which, _) = called(&fake);
    assert_eq!(which, Which::Responses);
}

#[tokio::test]
async fn the_endpoint_model_key_and_base_override_the_body() {
    let mut setup = sdk_setup();
    setup.model = Some(String::from(ENDPOINT_MODEL));
    setup.api_key = Some(SecretString::from(SDK_KEY.to_owned()));
    setup.api_base = Some(String::from("http://gateway.test"));
    let endpoint = endpoint_with(setup, fixed_prices("0.001"));
    let fake = StubCalls::new(empty_reply());
    let body = object(
        r#"{"model":"claude-body","api_key":"sk-body","api_base":"http://body.test","temperature":0.5}"#,
    );
    let _reply = call_sdk(endpoint, &fake, Route::Chat, body).await;
    let args = first_args(&fake);
    assert_eq!(text_arg(&args, "model"), ENDPOINT_MODEL);
    assert_eq!(text_arg(&args, "api_key"), SDK_KEY);
    assert_eq!(text_arg(&args, "api_base"), "http://gateway.test");
    assert!(args.contains_key("temperature"));
}

#[tokio::test]
async fn body_values_survive_when_the_endpoint_sets_nothing() {
    let fake = StubCalls::new(empty_reply());
    let body =
        object(r#"{"model":"claude-body","api_key":"sk-body","api_base":"http://body.test"}"#);
    let _reply = call_sdk(plain_endpoint(), &fake, Route::Chat, body).await;
    let args = first_args(&fake);
    assert_eq!(text_arg(&args, "model"), "claude-body");
    assert_eq!(text_arg(&args, "api_key"), "sk-body");
    assert_eq!(text_arg(&args, "api_base"), "http://body.test");
}

#[tokio::test]
async fn a_chat_stream_request_gets_include_usage() {
    let fake = StubCalls::new(empty_reply());
    let _reply = call_sdk(
        plain_endpoint(),
        &fake,
        Route::Chat,
        object(r#"{"model":"m","stream":true}"#),
    )
    .await;
    let options = stream_options(&first_args(&fake));
    assert_eq!(options.get("include_usage"), Some(&Json::Bool(true)));
    assert_eq!(options.len(), 1);
}

#[tokio::test]
async fn the_callers_stream_options_keys_win() {
    let fake = StubCalls::new(empty_reply());
    let body = object(
        r#"{"model":"m","stream":true,"stream_options":{"include_usage":false,"custom":7}}"#,
    );
    let _reply = call_sdk(plain_endpoint(), &fake, Route::Chat, body).await;
    let options = stream_options(&first_args(&fake));
    assert_eq!(options.get("include_usage"), Some(&Json::Bool(false)));
    assert!(options.contains_key("custom"));
}

#[tokio::test]
async fn null_stream_options_still_get_include_usage() {
    let fake = StubCalls::new(empty_reply());
    let body = object(r#"{"model":"m","stream":true,"stream_options":null}"#);
    let _reply = call_sdk(plain_endpoint(), &fake, Route::Chat, body).await;
    let options = stream_options(&first_args(&fake));
    assert_eq!(options.get("include_usage"), Some(&Json::Bool(true)));
    assert_eq!(options.len(), 1);
}

#[rstest]
#[case::stream_absent(r#"{"model":"m"}"#)]
#[case::stream_false(r#"{"model":"m","stream":false}"#)]
#[tokio::test]
async fn non_stream_chat_requests_get_no_stream_options(#[case] body: &str) {
    let fake = StubCalls::new(empty_reply());
    let _reply = call_sdk(plain_endpoint(), &fake, Route::Chat, object(body)).await;
    assert!(!first_args(&fake).contains_key("stream_options"));
}

#[rstest]
#[case::messages(Route::Messages)]
#[case::responses(Route::Responses)]
#[tokio::test]
async fn the_other_routes_get_no_stream_options(#[case] route: Route) {
    let fake = StubCalls::new(empty_reply());
    let body = object(r#"{"model":"m","stream":true}"#);
    let _reply = call_sdk(plain_endpoint(), &fake, route, body).await;
    assert!(!first_args(&fake).contains_key("stream_options"));
}

#[tokio::test]
async fn stream_options_of_the_wrong_type_is_a_500_type_error() {
    let fake = StubCalls::new(empty_reply());
    let body = object(r#"{"model":"m","stream":true,"stream_options":3}"#);
    let reply = call_sdk(plain_endpoint(), &fake, Route::Chat, body).await;
    let (status, error) = error_parts(reply);
    assert_eq!(status, 500);
    assert_eq!(error.error.error_type, "TypeError");
    assert!(error.error.message.contains("stream_options"));
}

#[tokio::test]
async fn a_non_stream_reply_returns_its_body_usage_and_hidden_cost() {
    let body = object(r#"{"id":"x","usage":{"prompt_tokens":5,"completion_tokens":6}}"#);
    let fake = StubCalls::new(StubReply::Complete {
        body: body.clone(),
        hidden_cost: Some(dec("0.75")),
    });
    let endpoint = plain_endpoint();
    let reply = call_sdk(
        Arc::clone(&endpoint),
        &fake,
        Route::Chat,
        object(r#"{"model":"m"}"#),
    )
    .await;
    let (status, returned) = json_parts(reply);
    assert_eq!(status, 200);
    assert_eq!(returned, body);
    let usage = endpoint.usage();
    assert_eq!(usage.input_tokens, 5);
    assert_eq!(usage.output_tokens, 6);
    assert_eq!(usage.calls, 1);
    assert_eq!(endpoint.cost(), dec("0.75"));
}

#[rstest]
#[case::client_error(Some(429_u16), 429_u16)]
#[case::below_the_range(Some(399_u16), 500_u16)]
#[case::past_the_range(Some(600_u16), 500_u16)]
#[case::no_status(None, 500_u16)]
#[tokio::test]
async fn sdk_errors_keep_a_4xx_status_and_fall_back_to_500(
    #[case] status: Option<u16>,
    #[case] expected: u16,
) {
    let fake = StubCalls::new(StubReply::Fail {
        error_type: String::from("APIError"),
        message: String::from("boom"),
        status,
    });
    let reply = call_sdk(plain_endpoint(), &fake, Route::Chat, object("{}")).await;
    let (code, body) = error_parts(reply);
    assert_eq!(code, expected);
    assert_eq!(body.error.error_type, "APIError");
}

#[tokio::test]
async fn sdk_error_messages_are_redacted() {
    let endpoint = keyed_endpoint();
    let token = token_text(&endpoint);
    let message = format!("{SDK_KEY} and {token} failed");
    let fake = StubCalls::new(StubReply::Fail {
        error_type: String::from("APIError"),
        message,
        status: Some(500),
    });
    let reply = call_sdk(endpoint, &fake, Route::Chat, object("{}")).await;
    let (status, body) = error_parts(reply);
    assert_eq!(status, 500);
    assert_eq!(body.error.message.matches("***").count(), 2);
    assert!(!body.error.message.contains(SDK_KEY));
    assert!(!body.error.message.contains(token.as_str()));
}

#[tokio::test]
async fn the_stream_flag_with_a_complete_reply_returns_json() {
    let body = object(r#"{"id":"x","usage":{"prompt_tokens":1,"completion_tokens":2}}"#);
    let fake = StubCalls::new(StubReply::Complete {
        body: body.clone(),
        hidden_cost: None,
    });
    let reply = call_sdk(
        plain_endpoint(),
        &fake,
        Route::Chat,
        object(r#"{"model":"m","stream":true}"#),
    )
    .await;
    let (status, returned) = json_parts(reply);
    assert_eq!(status, 200);
    assert_eq!(returned, body);
}

#[tokio::test]
async fn a_streaming_reply_becomes_an_event_stream() {
    let fake = StubCalls::new(StubReply::Stream(vec![Ok(SdkChunk::Text(String::from(
        "hi",
    )))]));
    let reply = call_sdk(
        plain_endpoint(),
        &fake,
        Route::Chat,
        object(r#"{"model":"m","stream":true}"#),
    )
    .await;
    let (status, media_type, body) = stream_parts(reply);
    assert_eq!(status, 200);
    assert_eq!(media_type, Some("text/event-stream"));
    let output = String::from_utf8(drain(body).await).unwrap();
    assert!(output.ends_with("data: [DONE]\n\n"));
}

#[tokio::test]
async fn a_streaming_reply_without_the_flag_is_a_500_type_error() {
    let fake = StubCalls::new(StubReply::Stream(vec![Ok(SdkChunk::Text(String::from(
        "hi",
    )))]));
    let reply = call_sdk(
        plain_endpoint(),
        &fake,
        Route::Chat,
        object(r#"{"model":"m"}"#),
    )
    .await;
    let (status, body) = error_parts(reply);
    assert_eq!(status, 500);
    assert_eq!(body.error.error_type, "TypeError");
    assert!(body.error.message.contains("did not ask to stream"));
}

#[tokio::test]
async fn lite_llm_sdk_sends_each_call_to_its_own_caller() {
    let sdk = LiteLlmSdk {
        messages: Arc::new(TaggedCaller("messages")),
        chat: Arc::new(TaggedCaller("chat")),
        responses: Arc::new(TaggedCaller("responses")),
    };
    let messages = reply_body(sdk.messages(RequestMap::new()).await.unwrap());
    let chat = reply_body(sdk.chat(RequestMap::new()).await.unwrap());
    let responses = reply_body(sdk.responses(RequestMap::new()).await.unwrap());
    assert_eq!(messages, object(r#"{"call":"messages"}"#));
    assert_eq!(chat, object(r#"{"call":"chat"}"#));
    assert_eq!(responses, object(r#"{"call":"responses"}"#));
}

#[tokio::test]
async fn a_reply_without_a_hidden_cost_uses_the_body_model() {
    let recorder = Arc::new(TokenPrices::new(dec("0.001")));
    let endpoint = endpoint_with(sdk_setup(), Arc::clone(&recorder));
    let fake = StubCalls::new(StubReply::Complete {
        body: object(r#"{"usage":{"prompt_tokens":5,"completion_tokens":6}}"#),
        hidden_cost: None,
    });
    let _reply = call_sdk(
        Arc::clone(&endpoint),
        &fake,
        Route::Chat,
        object(r#"{"model":"claude-body"}"#),
    )
    .await;
    assert_eq!(endpoint.cost(), dec("0.011"));
    assert_eq!(recorder.models(), vec![String::from("claude-body")]);
}

#[tokio::test]
async fn a_reply_without_a_hidden_cost_uses_the_endpoint_model() {
    let mut setup = sdk_setup();
    setup.model = Some(String::from(ENDPOINT_MODEL));
    let recorder = Arc::new(TokenPrices::new(dec("0.001")));
    let endpoint = endpoint_with(setup, Arc::clone(&recorder));
    let fake = StubCalls::new(StubReply::Complete {
        body: object(r#"{"usage":{"prompt_tokens":5,"completion_tokens":6}}"#),
        hidden_cost: None,
    });
    let _reply = call_sdk(
        Arc::clone(&endpoint),
        &fake,
        Route::Chat,
        object(r#"{"model":"claude-body"}"#),
    )
    .await;
    assert_eq!(endpoint.cost(), dec("0.011"));
    assert_eq!(recorder.models(), vec![String::from(ENDPOINT_MODEL)]);
}
