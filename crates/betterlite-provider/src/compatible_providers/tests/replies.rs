#![cfg(test)]

use super::super::{Compatible, CompatiblePrepared};
use super::bindings::{deployment, prepare};
use super::live_credentials::catalog;
use crate::operation::{
    ChatCompletion, EmbeddingOperation, OperationError, OperationRequest, OperationResult,
};
use crate::prepared::{PreparedHttp, PreparedRequest, Upstream};
use crate::provider::Adapter as _;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::params::ParameterError;
use betterlite_prompts::arguments::json::{Json, Object};
use http::HeaderMap;
use rstest::rstest;

#[rstest]
#[case::generic("openai_like")]
#[case::cometapi("cometapi")]
#[tokio::test]
async fn embedding_bindings_prepare_native_body_and_secret_headers(#[case] slug: &str) {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"embedding-model","api_base":"https://mock.test/v1","api_key":"fixture-secret"}"#,
    );
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("embedding-model"),
        request: serde_json::from_str(r#"{"model":"alias","input":["text"],"dimensions":2}"#)
            .unwrap(),
    }));
    let prepared = Compatible::from_slug(slug)
        .unwrap()
        .prepare(&operation, &selected, &catalog())
        .unwrap();
    assert!(!format!("{prepared:?}").contains("fixture-secret"));
    let PreparedRequest::Compatible(binding) = prepared else {
        panic!("compatible request")
    };
    let PreparedRequest::Embedding(embedding) = *binding.inner else {
        panic!("embedding request")
    };
    assert_embedding_request(&embedding.http, binding.provider);
}

fn assert_embedding_request(http: &PreparedHttp, provider: ProviderId) {
    assert_eq!(http.url.as_str(), "https://mock.test/v1/embeddings");
    let body: Object = serde_json::from_slice(&http.body).unwrap();
    assert_eq!(
        body.get("model"),
        Some(&Json::Text(String::from("embedding-model")))
    );
    assert_eq!(
        body.get("input"),
        Some(&serde_json::from_str::<Json>(r#"["text"]"#).unwrap())
    );
    assert_eq!(
        http.headers.get("content-type").unwrap(),
        "application/json"
    );
    assert_eq!(
        http.headers.get("authorization").unwrap(),
        "Bearer fixture-secret"
    );
    if provider == ProviderId::Cometapi {
        assert_eq!(http.headers.get("accept").unwrap(), "application/json");
    } else {
        assert!(!http.headers.contains_key("accept"));
    }
}

#[rstest]
#[case::cometapi("cometapi", true)]
#[case::openai_like("openai_like", false)]
#[tokio::test]
async fn a_missing_key_reaches_only_the_cometapi_embedding_handler(
    #[case] slug: &str,
    #[case] cometapi: bool,
) {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"embedding-model","api_base":"https://mock.test/v1"}"#,
    );
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("embedding-model"),
        request: serde_json::from_str(r#"{"model":"alias","input":["text"]}"#).unwrap(),
    }));
    let prepared = Compatible::from_slug(slug)
        .unwrap()
        .prepare(&operation, &selected, &catalog());
    if cometapi {
        let PreparedRequest::Compatible(binding) = prepared.unwrap() else {
            panic!("compatible request")
        };
        let PreparedRequest::Embedding(embedding) = *binding.inner else {
            panic!("embedding request")
        };
        assert_eq!(
            embedding.http.url.as_str(),
            "https://mock.test/v1/embeddings"
        );
        assert_eq!(
            embedding.http.headers.get("authorization").unwrap(),
            "Bearer None"
        );
    } else {
        assert!(matches!(
            prepared,
            Err(OperationError::Parameters {
                source: ParameterError::Encode { source },
            }) if source.to_string().contains("Missing API Key")
        ));
    }
}

#[rstest]
#[case::clarifai(
    "clarifai",
    "user.app.model",
    "clarifai/https://clarifai.com/user/app/models/model"
)]
#[case::compactifai("compactifai", "fixture", "compactifai/fixture")]
#[case::generic("empower", "fixture", "upstream")]
#[tokio::test]
async fn host_reply_binding_preserves_leaf_model_identity(
    #[case] slug: &str,
    #[case] model: &str,
    #[case] expected: &str,
) {
    let params =
        format!(r#"{{"model":"{model}","api_base":"https://mock.test","api_key":"fixture-key"}}"#);
    let selected = deployment("", &[], &params);
    let chat = prepare(
        slug,
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
    );
    let provider = slug.parse::<ProviderId>().unwrap();
    let prepared = PreparedRequest::Compatible(CompatiblePrepared {
        provider,
        inner: Box::new(PreparedRequest::Chat(Box::new(chat))),
    });
    let upstream = Upstream::Buffered(UpstreamResponse { status: 200, headers: HeaderMap::new(), body: br#"{"id":"reply","object":"chat.completion","created":1,"model":"upstream","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#.to_vec() });
    let result = Compatible { provider }.decode(&prepared, upstream).unwrap();
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) = result else {
        panic!("chat response")
    };
    assert_eq!(reply.model, expected);
    assert_eq!(
        reply.choices.first().unwrap().message.content.as_deref(),
        Some("ok")
    );
}

#[tokio::test]
async fn bytez_reply_binding_uses_native_output_and_usage() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"org/model","api_base":"https://ignored.test","api_key":"fixture-key"}"#,
    );
    let chat = prepare(
        "bytez",
        &selected,
        r#"{"model":"alias","messages":[{"role":"user","content":"hi"}]}"#,
    );
    assert_eq!(chat.http.url.host_str(), Some("api.bytez.com"));
    let prepared = PreparedRequest::Compatible(CompatiblePrepared {
        provider: ProviderId::Bytez,
        inner: Box::new(PreparedRequest::Chat(Box::new(chat))),
    });
    let upstream = Upstream::Buffered(UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: br#"{"output":{"role":"assistant","content":[{"type":"text","text":"hello"}]}}"#
            .to_vec(),
    });
    let result = Compatible {
        provider: ProviderId::Bytez,
    }
    .decode(&prepared, upstream)
    .unwrap();
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) = result else {
        panic!("chat response")
    };
    assert_eq!(reply.model, "alias");
    assert_eq!(
        reply.choices.first().unwrap().message.content.as_deref(),
        Some("hello")
    );
    assert!(reply.usage.total_tokens > 0);
}

#[rstest]
#[case::json(true, Some("{\"answer\":42}"))]
#[case::ordinary(false, None)]
#[tokio::test]
async fn compactifai_json_mode_projects_tool_arguments(
    #[case] json_mode: bool,
    #[case] expected: Option<&str>,
) {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"fixture","api_base":"https://mock.test","api_key":"fixture-key"}"#,
    );
    let request =
        format!(r#"{{"messages":[{{"role":"user","content":"hi"}}],"json_mode":{json_mode}}}"#);
    let chat = prepare("compactifai", &selected, &request);
    let prepared = PreparedRequest::Compatible(CompatiblePrepared {
        provider: ProviderId::Compactifai,
        inner: Box::new(PreparedRequest::Chat(Box::new(chat))),
    });
    let upstream = Upstream::Buffered(UpstreamResponse { status: 200, headers: HeaderMap::new(), body: br#"{"id":"reply","object":"chat.completion","created":1,"model":"fixture","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call","type":"function","function":{"name":"answer","arguments":"{\"answer\":42}"}}]},"finish_reason":"tool_calls"}]}"#.to_vec() });
    let result = Compatible {
        provider: ProviderId::Compactifai,
    }
    .decode(&prepared, upstream)
    .unwrap();
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) = result else {
        panic!("chat response")
    };
    assert_eq!(
        reply.choices.first().unwrap().message.content.as_deref(),
        expected
    );
}
