use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum::{Extension, Router};
use betterlite_http::proxy::base_builder;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use futures_util::future::join;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::adapters::{self, AWS, FOUNDRY, SAGEMAKER, VECTOR, check_body, sagemaker_request};
use super::{ErrorEnvelope, caller_through_key_stage, exchange, installed};

const HUB: &str = "huggingface.co";
const ROUTER: &str = "router.huggingface.co";
const LIMIT: Duration = Duration::from_secs(10);
const TEMPLATE: &str = "- {model_name: emb-*, litellm_params: {model: 'huggingface/https://hf.example/models/*', api_key: own, api_base: 'https://hf.example/fallback'}}";
const ALLOWED: &str = "provider_url_destination_allowed_hosts: [hf.example]";
const BOTH: &str = "provider_url_destination_allowed_hosts: [hf.example, other.example]";

// the installed catalog, with each upstream host resolved to a loopback listener whose certificate is accepted
fn gateway(list: &str, settings: &str, hosts: &[(&str, SocketAddr)]) -> Router {
    let mut state = installed(&format!("{list}\nlitellm_settings: {{{settings}}}"), list);
    let server = Arc::get_mut(&mut state).unwrap();
    let mut builder = base_builder()
        .no_proxy()
        .tls_danger_accept_invalid_certs(true);
    for &(host, address) in hosts {
        builder = builder.resolve(host, address);
    }
    Arc::get_mut(&mut server.executor).unwrap().client.client = builder.build().unwrap();
    adapters::routes(state)
}

#[rstest]
#[case::ordered("azure_ai/deployments/*/*", "deployments/org/query")]
#[case::fixed("azure_ai/embed", "embed")]
#[tokio::test]
async fn foundry_expands_in_order(#[case] backend: &str, #[case] expected: &str) {
    let upstream = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let list = format!(
        "- {{model_name: emb-*-*, litellm_params: {{model: {backend}, api_key: own, api_base: 'http://{}'}}}}",
        upstream.address
    );
    let body = r#"{"model":"emb-org-query","input":"hello"}"#;
    let _answer = exchange(gateway(&list, "", &[]), body, StatusCode::OK).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /embeddings HTTP/1.1");
    let wanted = format!(r#"{{"model":"{expected}","input":"hello"}}"#);
    check_body(&sent.body, &wanted);
}

#[tokio::test]
async fn empty_capture_is_valid() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hosts = [(ROUTER, listener.local_addr().unwrap())];
    let list =
        "- {model_name: emb*, litellm_params: {model: huggingface/org/embed*, api_key: own}}";
    let body = r#"{"model":"emb","input":"hello","input_type":"feature-extraction"}"#;
    let call = exchange(gateway(list, "", &hosts), body, StatusCode::OK);
    let served = sagemaker_request(listener, reply("200 OK", &[], VECTOR));
    let ((head, _), _) = timeout(LIMIT, join(served, call)).await.unwrap();
    let line = head.lines().next().unwrap();
    assert!(line.ends_with("/org/embed HTTP/1.1"), "{line}");
    assert!(
        line.starts_with("POST /hf-inference/pipeline/feature-extraction/"),
        "{line}"
    );
}

#[tokio::test]
async fn bedrock_quotes_model_once() {
    let answer = r#"{"embedding":[0.25,0.5],"inputTextTokenCount":1}"#;
    let upstream = serve(reply("200 OK", &[], answer), Duration::ZERO).unwrap();
    let list = format!(
        "- {{model_name: emb-*, litellm_params: {{model: 'bedrock/amazon.titan-embed-text-*', {AWS}, api_base: 'http://{}'}}}}",
        upstream.address
    );
    let body = r#"{"model":"emb-v2:0","input":"hello"}"#;
    let _answer = exchange(gateway(&list, "", &[]), body, StatusCode::OK).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(
        sent.line,
        "POST /model/amazon.titan-embed-text-v2%3A0/invoke HTTP/1.1"
    );
}

#[tokio::test]
async fn sagemaker_quotes_endpoint() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hosts = [(SAGEMAKER, listener.local_addr().unwrap())];
    let list = format!("- {{model_name: emb-*, litellm_params: {{model: sagemaker/*, {AWS}}}}}");
    let body = r#"{"model":"emb-team/model","input":"hello"}"#;
    let call = exchange(gateway(&list, "", &hosts), body, StatusCode::OK);
    let served = sagemaker_request(listener, reply("200 OK", &[], VECTOR));
    let ((head, _), _) = timeout(LIMIT, join(served, call)).await.unwrap();
    assert!(
        head.starts_with("POST /endpoints/team%2Fmodel/invocations HTTP/1.1"),
        "{head}"
    );
    assert!(head.contains("authorization: AWS4-HMAC-SHA256 Credential=route-access/"));
}

#[tokio::test]
async fn hub_keeps_organization() {
    let lookup = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let inference = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hosts = [
        (HUB, lookup.local_addr().unwrap()),
        (ROUTER, inference.local_addr().unwrap()),
    ];
    let list = "- {model_name: emb-*, litellm_params: {model: huggingface/*, api_key: own}}";
    let body = r#"{"model":"emb-org/embed","input":"hello"}"#;
    let call = exchange(gateway(list, "", &hosts), body, StatusCode::OK);
    let tag = r#"{"pipeline_tag":"feature-extraction"}"#;
    let described = sagemaker_request(lookup, reply("200 OK", &[], tag));
    let served = sagemaker_request(inference, reply("200 OK", &[], VECTOR));
    let upstream = join(described, served);
    let (((asked, _), (posted, _)), _) = timeout(LIMIT, join(upstream, call)).await.unwrap();
    assert!(
        asked.starts_with("GET /api/models/org/embed HTTP/1.1"),
        "{asked}"
    );
    let inferred = "POST /hf-inference/pipeline/feature-extraction/org/embed HTTP/1.1";
    assert!(posted.starts_with(inferred), "{posted}");
}

#[rstest]
#[case::item(TEMPLATE, ALLOWED, "emb-item", "POST /models/item HTTP/1.1")]
#[case::escaped(
    TEMPLATE,
    ALLOWED,
    "emb-org/a%2Fb%20c?rev=1",
    "POST /models/org/a%2Fb%20c?rev=1 HTTP/1.1"
)]
#[case::fixed_unlisted(
    "- {model_name: emb-*, litellm_params: {model: 'huggingface/https://hf.example/models/item', api_key: own, api_base: 'https://hf.example/fallback'}}",
    "",
    "emb-other",
    "POST /models/item HTTP/1.1"
)]
#[tokio::test]
async fn model_url_precedes_base(
    #[case] list: &str,
    #[case] settings: &str,
    #[case] model: &str,
    #[case] line: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hosts = [("hf.example", listener.local_addr().unwrap())];
    let body =
        format!(r#"{{"model":"{model}","input":"hello","input_type":"feature-extraction"}}"#);
    let call = exchange(gateway(list, settings, &hosts), &body, StatusCode::OK);
    let served = sagemaker_request(listener, reply("200 OK", &[], VECTOR));
    let ((head, _), _) = timeout(LIMIT, join(served, call)).await.unwrap();
    assert!(head.starts_with(line), "{head}");
}

// every host a refused request could reach points at one listener that must stay unasked
async fn assert_refused(list: &str, settings: &str, model: &str, key: Option<&str>) {
    let upstream = serve(reply("200 OK", &[], VECTOR), Duration::ZERO).unwrap();
    let names = [
        HUB,
        ROUTER,
        "hf.example",
        "other.example",
        "blocked.example",
    ];
    let hosts = names.map(|host| (host, upstream.address));
    let body = format!(r#"{{"model":"{model}","input":"hello"}}"#);
    let mut router = gateway(list, settings, &hosts);
    if let Some(grant) = key {
        router = router.layer(Extension(caller_through_key_stage(grant)));
    }
    let (_, answer) = exchange(router, &body, StatusCode::BAD_REQUEST).await;
    let ErrorEnvelope { error } = serde_json::from_slice(&answer).unwrap();
    assert_eq!(error.error_type, "invalid_request_error");
    assert_eq!(error.code, "400");
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::redirect("emb-*", "huggingface/*", "emb-https://other.example/item")]
#[case::disallowed("emb-*", "'huggingface/https://blocked.example/models/*'", "emb-item")]
#[case::open_host("emb-*", "'huggingface/https://*.example/models'", "emb-hf")]
#[case::fallback(
    "'*/*'",
    "'huggingface/https://hf.example/models/*'",
    "huggingface/https://other.example/x"
)]
#[case::provider("'*/*'", "huggingface/*", "azure_ai/embed")]
#[tokio::test]
async fn rejects_origin_change(#[case] pattern: &str, #[case] backend: &str, #[case] model: &str) {
    let list = format!(
        "- {{model_name: {pattern}, litellm_params: {{model: {backend}, api_key: own, api_base: 'https://hf.example/fallback'}}}}"
    );
    assert_refused(&list, BOTH, model, None).await;
}

#[rstest]
#[case::literal("../private")]
#[case::encoded("%2e%2E/private")]
#[case::mixed(".%2e/private")]
#[tokio::test]
async fn rejects_path_escape(#[case] capture: &str) {
    assert_refused(TEMPLATE, ALLOWED, &format!("emb-{capture}"), None).await;
}

#[tokio::test]
async fn unadapted_wildcards_stay_unrouted() {
    let list = "- {model_name: emb-*, litellm_params: {model: openai/*, api_key: own, api_base: 'https://hf.example/fallback'}}";
    assert_refused(list, "", "emb-item", None).await;
}

#[tokio::test]
async fn team_patterns_are_checked() {
    let list = "- {model_name: internal, model_info: {team_id: red, team_public_model_name: 'tm-*'}, litellm_params: {model: huggingface/*, api_key: own, api_base: 'https://hf.example/fallback'}}";
    let key = Some(r#"{"team_id":"red"}"#);
    assert_refused(list, BOTH, "tm-https://other.example/x", key).await;
}
