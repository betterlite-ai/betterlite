#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_openai::chat::ChatMessage;
use betterlite_prompts::arguments::json::Json;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{ContentTranslator, ProxyTokenCounter};
use crate::api::genai_routes::ports::{
    GenaiRoutesState, GenerateContentCall, GenerateContentDispatch, GenerationAnswer,
    TokenCountOriginal, TokenCountRequest, TokenCountResponse, TokenCounter as _,
    TranslateContents as _,
};
use crate::api::genai_routes::routes;
use crate::api::llm_api_exception::LlmApiAnswer;
use crate::app::inference::google_sdk_call::GoogleSdkCall;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

const TURNS: &str =
    r#"[{"role":"user","parts":[{"text":"hello"}]},{"role":"model","parts":[{"text":"world"}]}]"#;
const PROVIDER: &str = r#"{"totalTokens":41,"promptTokensDetails":[{"modality":"TEXT","tokenCount":17},{"modality":"IMAGE","tokenCount":24}]}"#;
// the body Starlette answers an exception the route leaves uncaught with
const UNCAUGHT: &str =
    r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#;

struct NoGeneration;

#[async_trait]
impl GenerateContentDispatch<AuthContext> for NoGeneration {
    async fn generate(
        &self,
        _call: GenerateContentCall<'_, AuthContext>,
    ) -> Result<GenerationAnswer, LlmApiAnswer> {
        panic!("countTokens called generateContent")
    }

    async fn stream(
        &self,
        _call: GenerateContentCall<'_, AuthContext>,
    ) -> Result<GenerationAnswer, LlmApiAnswer> {
        panic!("countTokens called streamGenerateContent")
    }
}

fn configured(yaml: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    state_for(&config)
}

fn gemini(status: &str, body: &str) -> (Arc<ServerState>, Serving) {
    let answer = reply(status, &[("content-type", "application/json")], body);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let state = configured(&format!(
        "model_list:
  - model_name: flash
    litellm_params:
      model: gemini/gemini-2.0-flash
      api_key: sk-test
      api_base: http://{}",
        upstream.address
    ));
    (state, upstream)
}

async fn post(state: &Arc<ServerState>, path: &str, body: &str) -> (StatusCode, Json) {
    let call = GoogleSdkCall::new(
        state,
        &state.shared.environment,
        Arc::clone(&state.executor),
    )
    .unwrap();
    let router = routes::<AuthContext>(GenaiRoutesState {
        generation: Arc::new(NoGeneration),
        translator: ContentTranslator::new(Arc::new(call)),
        token_counter: ProxyTokenCounter::new(state),
        include_call_id_in_error_body: false,
    });
    let request = Request::post(path)
        .extension(master_caller())
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[test]
fn translates_user_and_model_turns_into_chat_messages() {
    let state = state_for(&empty_config());
    let call = GoogleSdkCall::new(
        &state,
        &state.shared.environment,
        Arc::clone(&state.executor),
    )
    .unwrap();
    let translator = ContentTranslator::new(Arc::new(call));
    let contents = serde_json::from_str(TURNS).unwrap();
    let messages = translator.messages("flash", &contents).unwrap();
    let expected: Vec<ChatMessage> = serde_json::from_str(
        r#"[{"role":"user","content":"hello"},{"role":"assistant","content":"world"}]"#,
    )
    .unwrap();
    assert_eq!(messages, expected);
}

#[tokio::test]
async fn translation_failure_answers_the_uncaught_500() {
    let state = state_for(&empty_config());
    let (status, answer) = post(
        &state,
        "/models/flash:countTokens",
        r#"{"contents":[false]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(answer, serde_json::from_str::<Json>(UNCAUGHT).unwrap());
}

#[tokio::test]
async fn provider_receives_original_contents_and_returns_modality_counts() {
    let (state, upstream) = gemini("200 OK", PROVIDER);
    let body = format!(r#"{{"contents":{TURNS}}}"#);
    let (status, answer) = post(&state, "/v1beta/models/flash:countTokens", &body).await;
    let sent = upstream.finish().unwrap();
    assert!(
        sent.line
            .starts_with("POST /v1beta/models/gemini-2.0-flash:countTokens ")
    );
    assert_eq!(
        serde_json::from_str::<Json>(&sent.body).unwrap(),
        serde_json::from_str::<Json>(&body).unwrap()
    );
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer, serde_json::from_str::<Json>(PROVIDER).unwrap());
}

#[rstest]
#[case::turns(
    r#"{"contents":[{"parts":["hello"]},{"role":"model","parts":["world"]}],
        "systemInstruction":{"parts":[{"text":"ignored"}]}}"#,
    13
)]
#[case::missing("{}", 3)]
#[case::null(r#"{"contents":null}"#, 3)]
#[case::empty(r#"{"contents":[]}"#, 3)]
#[tokio::test]
async fn local_count_uses_only_translated_messages(#[case] body: &str, #[case] total: i64) {
    let state = configured(
        "model_list:\n  - model_name: local\n    litellm_params:\n      model: ollama/mistral\n",
    );
    let (status, answer) = post(&state, "/models/local:countTokens", body).await;
    assert_eq!(status, StatusCode::OK);
    let expected = format!(r#"{{"totalTokens":{total},"promptTokensDetails":[]}}"#);
    assert_eq!(answer, serde_json::from_str::<Json>(&expected).unwrap());
}

#[tokio::test]
async fn provider_total_survives_alongside_an_original_without_details() {
    let (state, upstream) = gemini("200 OK", r#"{"totalTokens":37}"#);
    let request = TokenCountRequest {
        model: "flash".to_owned(),
        contents: Json::List(Vec::new()),
        messages: Vec::new(),
    };
    let answer = ProxyTokenCounter::new(&state)
        .count_tokens(&request, true)
        .await
        .unwrap();
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.body, r#"{"contents":[]}"#);
    assert_eq!(
        answer,
        Some(TokenCountResponse {
            total_tokens: 37,
            original_response: Some(TokenCountOriginal {
                total_tokens: Some(37),
                prompt_tokens_details: None,
            }),
        })
    );
}

#[tokio::test]
async fn false_call_endpoint_bypasses_the_configured_provider() {
    let (state, upstream) = gemini("200 OK", PROVIDER);
    let request = TokenCountRequest {
        model: "flash".to_owned(),
        contents: serde_json::from_str(TURNS).unwrap(),
        messages: serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap(),
    };
    let answer = ProxyTokenCounter::new(&state)
        .count_tokens(&request, false)
        .await
        .unwrap();
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
    assert_eq!(
        answer,
        Some(TokenCountResponse {
            total_tokens: 8,
            original_response: None
        })
    );
}

#[tokio::test]
async fn disabled_count_keeps_the_proxy_exception() {
    let state = configured("litellm_settings:\n  disable_token_counter: true\n");
    let (status, answer) = post(&state, "/models/local:countTokens", "{}").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let expected: Json = serde_json::from_str(
        r#"{"error":{"message":"Token counting is disabled and no provider API result available",
            "type":"token_counting_disabled","param":"model","code":"503"}}"#,
    )
    .unwrap();
    assert_eq!(answer, expected);
}

#[rstest]
#[case::provider_refusal("403 Forbidden", "private upstream detail")]
#[case::invalid_modality(
    "200 OK",
    r#"{"totalTokens":1,"promptTokensDetails":[{"modality":"UNKNOWN","tokenCount":1}]}"#
)]
#[tokio::test]
async fn a_count_failure_answers_the_uncaught_500(
    #[case] status_line: &str,
    #[case] reply_body: &str,
) {
    let (state, upstream) = gemini(status_line, reply_body);
    let (status, answer) = post(&state, "/models/flash:countTokens", "{}").await;
    upstream.finish().unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(answer, serde_json::from_str::<Json>(UNCAUGHT).unwrap());
}
