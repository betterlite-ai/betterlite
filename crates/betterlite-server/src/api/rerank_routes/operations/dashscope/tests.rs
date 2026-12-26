#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Bytes, to_bytes};
use axum::extract::Extension;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use tower::ServiceExt as _;

use crate::api::rerank_routes::tests::{PATH, error_body, error_text, indices, request};
use crate::routes::rerank;
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;

pub(crate) const RESULTS: &str = r#"{"id":"fixed","results":[{"index":1,"relevance_score":0.8}]}"#;
const CHAT: &str = "https://dashscope-intl.aliyuncs.com/compatible-mode/v1/";
const CLOUD_KEY: &str = "QWENCLOUD_API_KEY";
const CLOUD_BASE: &str = "QWENCLOUD_API_BASE_RERANK";
const DASH_KEY: &str = "DASHSCOPE_API_KEY";
const PLATFORM_KEY: &str = "QWEN_AI_PLATFORM_API_KEY";

pub(crate) struct Deployment {
    app: Router,
    reader: Arc<RecordingReader>,
}

impl Deployment {
    pub(crate) fn new(model: &str, params: &str, settings: &str) -> Self {
        let source = format!(
            "model_list:\n  - model_name: ranked\n    litellm_params:\n      model: {model}\n{params}\nrouter_settings: {{num_retries: 0}}\n{settings}"
        );
        let config = ConfigLoader {
            lookup: BTreeMap::<String, String>::new(),
        }
        .load(&source)
        .unwrap();
        let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new());
        let reader = Arc::new(RecordingReader::default());
        shared.live_secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
        assert!(
            shared
                .router
                .install_from_config(&config, false, RouterConstruction::default())
                .unwrap()
        );
        let state = Arc::new(ServerState::new(
            &config,
            Arc::new(executor),
            Arc::new(shared),
        ));
        Self {
            app: rerank::routes(&state).layer(Extension(master_caller())),
            reader,
        }
    }

    pub(crate) fn answer(&self, name: &str, value: &str) {
        self.reader
            .answers
            .lock()
            .unwrap()
            .insert(name.to_owned(), value.to_owned());
    }

    pub(crate) fn assert_reads(&self, expected: &[&str]) {
        let reads = self.reader.reads.lock().unwrap();
        assert_eq!(reads.as_slice(), expected);
    }

    pub(crate) async fn call(&self, extra: &str, expected: u16) -> Bytes {
        let body = format!(
            r#"{{"model":"ranked","query":"q","documents":["a","b"],"top_n":1,"return_documents":false{extra}}}"#
        );
        let response = self
            .app
            .clone()
            .oneshot(request(PATH, &body, Some("call-rerank")))
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
        assert_eq!(status.as_u16(), expected, "{bytes:?}");
        if expected == 200 {
            assert_eq!(indices(&bytes), [1]);
        }
        bytes
    }
}

pub(crate) fn upstream(status: &str, body: &str) -> Serving {
    let response = reply(status, &[("content-type", "application/json")], body);
    serve(response, Duration::ZERO).unwrap()
}

pub(crate) fn assert_post(server: Serving, path: &str, bearer: Option<&str>, body: &str) {
    let sent = server.finish().unwrap();
    assert_eq!(sent.line, format!("POST {path} HTTP/1.1"));
    let headers = sent.head.to_lowercase();
    assert!(headers.contains("content-type: application/json"));
    let auth = sent.head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization")
            .then(|| value.trim())
    });
    assert_eq!(auth, bearer);
    let received: Json = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(received, serde_json::from_str::<Json>(body).unwrap());
}

const BODY: &str = r#"{"model":"qwen3-rerank","query":"q","documents":["a","b"],"top_n":1,"return_documents":false}"#;

#[rstest]
#[case::dashscope("dashscope", "local", "Bearer local")]
#[case::empty_dashscope("dashscope", "", "Bearer")]
#[case::cloud("qwencloud", "local", "Bearer local")]
#[case::platform("qwen_ai_platform", "local", "Bearer local")]
#[tokio::test]
async fn explicit_credentials(#[case] brand: &str, #[case] key: &str, #[case] bearer: &str) {
    let server = upstream("200 OK", RESULTS);
    let params = format!(
        "      api_key: '{key}'\n      api_base: http://{}",
        server.address
    );
    let deployment = Deployment::new(&format!("{brand}/qwen3-rerank"), &params, "");
    deployment.call("", 200).await;
    deployment.assert_reads(&[]);
    assert_post(server, "/reranks", Some(bearer), BODY);
}

#[tokio::test]
async fn cloud_rotation() {
    let deployment = Deployment::new(
        "qwencloud/qwen3-rerank",
        &format!("      api_base: {CHAT}"),
        "",
    );
    deployment.answer(DASH_KEY, "unused");
    let first = upstream("200 OK", RESULTS);
    deployment.answer(CLOUD_KEY, "first");
    deployment.answer(CLOUD_BASE, &format!("http://{}/v1", first.address));
    deployment.call("", 200).await;
    deployment.assert_reads(&[CLOUD_KEY, CLOUD_BASE]);
    assert_post(first, "/v1/reranks", Some("Bearer first"), BODY);

    let second = upstream("200 OK", RESULTS);
    deployment.answer(CLOUD_KEY, "rotated");
    deployment.answer(CLOUD_BASE, &format!("http://{}/rerank/", second.address));
    deployment.call("", 200).await;
    deployment.assert_reads(&[CLOUD_KEY, CLOUD_BASE, CLOUD_KEY, CLOUD_BASE]);
    assert_post(second, "/rerank", Some("Bearer rotated"), BODY);
}

#[tokio::test]
async fn empty_platform_key() {
    let server = upstream("200 OK", RESULTS);
    let params = format!(
        "      api_key: ''\n      api_base: http://{}/reranks/",
        server.address
    );
    let deployment = Deployment::new("qwen_ai_platform/qwen3-rerank", &params, "");
    deployment.answer(PLATFORM_KEY, "");
    deployment.answer(DASH_KEY, "fallback");
    deployment.call("", 200).await;
    deployment.assert_reads(&[PLATFORM_KEY, DASH_KEY]);
    assert_post(server, "/reranks", Some("Bearer fallback"), BODY);
}

#[rstest]
#[case::dash("dashscope", &[DASH_KEY], "DashScope API key is required. Set 'DASHSCOPE_API_KEY' env var or pass api_key explicitly.")]
#[case::cloud("qwencloud", &[CLOUD_KEY,DASH_KEY], "QwenCloud API key is required. Set 'QWENCLOUD_API_KEY' or 'DASHSCOPE_API_KEY' env var or pass api_key explicitly.")]
#[case::platform("qwen_ai_platform", &[PLATFORM_KEY,DASH_KEY], "Qianwen AI Platform API key is required. Set 'QWEN_AI_PLATFORM_API_KEY' or 'DASHSCOPE_API_KEY' env var or pass api_key explicitly.")]
#[tokio::test]
async fn missing_key_stops_before_base(
    #[case] brand: &str,
    #[case] reads: &[&str],
    #[case] message: &str,
) {
    let deployment = Deployment::new(
        &format!("{brand}/qwen3-rerank"),
        &format!("      api_base: {CHAT}"),
        "",
    );
    let body = deployment.call("", 500).await;
    deployment.assert_reads(reads);
    let error = error_body(&body);
    assert!(error_text(&error, "message").contains(message), "{body:?}");
    assert_eq!(error_text(&error, "code"), "500");
}
