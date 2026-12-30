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
use serde_json::json;
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::adapters::{self, AWS, FOUNDRY, SAGEMAKER, VECTOR, check_body, sagemaker_request};
use super::{ErrorEnvelope, caller_through_key_stage, exchange, installed};
use crate::state::ServerState;

const HUB: &str = "huggingface.co";
const ROUTER: &str = "router.huggingface.co";
const LIMIT: Duration = Duration::from_secs(10);
const TEMPLATE: &str = "- {model_name: emb-*, litellm_params: {model: 'huggingface/https://hf.example/models/*', api_key: own, api_base: 'https://hf.example/fallback'}}";
const ALLOWED: &str = "provider_url_destination_allowed_hosts: [hf.example]";
const BOTH: &str = "provider_url_destination_allowed_hosts: [hf.example, other.example]";
const TITAN: &str = r#"{"embedding":[0.25,0.5],"inputTextTokenCount":1}"#;

// the installed catalog, with each upstream host resolved to a loopback listener whose certificate is accepted
fn serving(list: &str, settings: &str, hosts: &[(&str, SocketAddr)]) -> Arc<ServerState> {
    let mut state = installed(&format!("{list}\nlitellm_settings: {{{settings}}}"), list);
    let server = Arc::get_mut(&mut state).unwrap();
    let mut builder = base_builder()
        .no_proxy()
        .tls_danger_accept_invalid_certs(true);
    for &(host, address) in hosts {
        builder = builder.resolve(host, address);
    }
    Arc::get_mut(&mut server.executor).unwrap().client.client = builder.build().unwrap();
    state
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
    let router = adapters::routes(serving(&list, "", &[]));
    let _answer = exchange(router, body, StatusCode::OK).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /embeddings HTTP/1.1");
    let wanted = format!(r#"{{"model":"{expected}","input":"hello"}}"#);
    check_body(&sent.body, &wanted);
}

#[rstest]
#[case::disallowed_backup(
    1,
    "'huggingface/https://blocked.example/models/*', api_key: own, order: 2"
)]
#[case::unadapted_primary(2, "openai/*, api_key: own, order: 1")]
#[tokio::test]
async fn foundry_serves_beside_another_row(#[case] order: u8, #[case] other: &str) {
    let upstream = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let list = format!(
        "- {{model_name: emb-*, litellm_params: {{model: azure_ai/embed, api_key: own, api_base: 'http://{}', order: {order}}}}}\n- {{model_name: emb-*, litellm_params: {{model: {other}}}}}",
        upstream.address
    );
    let body = r#"{"model":"emb-item","input":"hello"}"#;
    let router = adapters::routes(serving(&list, ALLOWED, &[]));
    let _answer = exchange(router, body, StatusCode::OK).await;
    check_body(
        &upstream.finish().unwrap().body,
        r#"{"model":"embed","input":"hello"}"#,
    );
}

#[tokio::test]
async fn captured_reference_stays_literal() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hosts = [(ROUTER, listener.local_addr().unwrap())];
    let list = "- {model_name: emb-*, litellm_params: {model: '*', custom_llm_provider: huggingface, api_key: own}}";
    let body =
        r#"{"model":"emb-os.environ/MODEL","input":"hello","input_type":"feature-extraction"}"#;
    let call = exchange(
        adapters::routes(serving(list, "", &hosts)),
        body,
        StatusCode::OK,
    );
    let served = sagemaker_request(listener, reply("200 OK", &[], VECTOR));
    let ((head, _), _) = timeout(LIMIT, join(served, call)).await.unwrap();
    let line = "POST /hf-inference/pipeline/feature-extraction/os.environ/MODEL HTTP/1.1";
    assert!(head.starts_with(line), "{head}");
}

#[tokio::test]
async fn empty_capture_is_valid() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hosts = [(ROUTER, listener.local_addr().unwrap())];
    let list =
        "- {model_name: emb*, litellm_params: {model: huggingface/org/embed*, api_key: own}}";
    let body = r#"{"model":"emb","input":"hello","input_type":"feature-extraction"}"#;
    let call = exchange(
        adapters::routes(serving(list, "", &hosts)),
        body,
        StatusCode::OK,
    );
    let served = sagemaker_request(listener, reply("200 OK", &[], VECTOR));
    let ((head, _), _) = timeout(LIMIT, join(served, call)).await.unwrap();
    let line = head.lines().next().unwrap();
    assert!(line.ends_with("/org/embed HTTP/1.1"), "{line}");
    assert!(
        line.starts_with("POST /hf-inference/pipeline/feature-extraction/"),
        "{line}"
    );
}

async fn bedrock_line(backend: &str, model: &str) -> String {
    let upstream = serve(reply("200 OK", &[], TITAN), Duration::ZERO).unwrap();
    let list = format!(
        "- {{model_name: emb-*, litellm_params: {{model: {backend}, {AWS}, api_base: 'http://{}'}}}}",
        upstream.address
    );
    let body = format!(r#"{{"model":"{model}","input":"hello"}}"#);
    let router = adapters::routes(serving(&list, "", &[]));
    let _answer = exchange(router, &body, StatusCode::OK).await;
    upstream.finish().unwrap().line
}

#[tokio::test]
async fn bedrock_quotes_model_once() {
    let line = bedrock_line("'bedrock/amazon.titan-embed-text-*'", "emb-v2:0").await;
    assert_eq!(
        line,
        "POST /model/amazon.titan-embed-text-v2%3A0/invoke HTTP/1.1"
    );
}

#[tokio::test]
async fn bedrock_infers_a_fixed_model() {
    let line = bedrock_line("amazon.titan-embed-text-v1", "emb-any").await;
    assert_eq!(
        line,
        "POST /model/amazon.titan-embed-text-v1/invoke HTTP/1.1"
    );
}

async fn sagemaker_head(model: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hosts = [(SAGEMAKER, listener.local_addr().unwrap())];
    let list = format!("- {{model_name: emb-*, litellm_params: {{model: sagemaker/*, {AWS}}}}}");
    let body = format!(r#"{{"model":"{model}","input":"hello"}}"#);
    let call = exchange(
        adapters::routes(serving(&list, "", &hosts)),
        &body,
        StatusCode::OK,
    );
    let served = sagemaker_request(listener, reply("200 OK", &[], VECTOR));
    let ((head, _), _) = timeout(LIMIT, join(served, call)).await.unwrap();
    assert!(head.contains("authorization: AWS4-HMAC-SHA256 Credential=route-access/"));
    head
}

#[tokio::test]
async fn sagemaker_quotes_endpoint() {
    let head = sagemaker_head("emb-team/model").await;
    let line = "POST /endpoints/team%2Fmodel/invocations HTTP/1.1";
    assert!(head.starts_with(line), "{head}");
}

#[tokio::test]
async fn sagemaker_keeps_a_captured_prefix() {
    let head = sagemaker_head("emb-sagemaker/team").await;
    let line = "POST /endpoints/sagemaker%2Fteam/invocations HTTP/1.1";
    assert!(head.starts_with(line), "{head}");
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
    let call = exchange(
        adapters::routes(serving(list, "", &hosts)),
        body,
        StatusCode::OK,
    );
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
#[case::item(TEMPLATE, "emb-item", "POST /models/item HTTP/1.1")]
#[case::escaped(
    TEMPLATE,
    "emb-org/a%2Fb%20c?rev=1",
    "POST /models/org/a%2Fb%20c?rev=1 HTTP/1.1"
)]
#[case::query_dots(TEMPLATE, "emb-item?rev=..", "POST /models/item?rev=.. HTTP/1.1")]
#[case::empty_path(
    "- {model_name: emb-*, litellm_params: {model: 'huggingface/https://hf.example?rev=*', api_key: own}}",
    "emb-1",
    "POST /?rev=1 HTTP/1.1"
)]
#[tokio::test]
async fn model_url_precedes_base(#[case] list: &str, #[case] model: &str, #[case] line: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hosts = [("hf.example", listener.local_addr().unwrap())];
    let body =
        format!(r#"{{"model":"{model}","input":"hello","input_type":"feature-extraction"}}"#);
    let router = adapters::routes(serving(list, ALLOWED, &hosts));
    let call = exchange(router, &body, StatusCode::OK);
    let served = sagemaker_request(listener, reply("200 OK", &[], VECTOR));
    let ((head, _), _) = timeout(LIMIT, join(served, call)).await.unwrap();
    assert!(head.starts_with(line), "{head}");
}

// every host a refused request could reach points at one listener that must stay unasked
async fn assert_refused<F>(list: &str, settings: &str, model: &str, gateway: F)
where
    F: FnOnce(Arc<ServerState>) -> Router,
{
    let upstream = serve(reply("200 OK", &[], VECTOR), Duration::ZERO).unwrap();
    let names = [
        HUB,
        ROUTER,
        SAGEMAKER,
        "hf.example",
        "other.example",
        "blocked.example",
    ];
    let hosts = names.map(|host| (host, upstream.address));
    let body = format!(r#"{{"model":"{model}","input":"hello"}}"#);
    let router = gateway(serving(list, settings, &hosts));
    let (_, answer) = exchange(router, &body, StatusCode::BAD_REQUEST).await;
    let ErrorEnvelope { error } = serde_json::from_slice(&answer).unwrap();
    assert_eq!(error.error_type, "invalid_request_error");
    assert_eq!(error.code, "400");
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::redirect("emb-*", "huggingface/*", "emb-https://other.example/item")]
#[case::disallowed("emb-*", "'huggingface/https://blocked.example/models/*'", "emb-item")]
#[case::fixed_host("emb-*", "'huggingface/https://blocked.example/models/item'", "emb-x")]
#[case::open_host("emb-*", "'huggingface/https://*.example/models'", "emb-hf")]
#[case::fallback(
    "'*/*'",
    "'huggingface/https://hf.example/models/*'",
    "huggingface/https://other.example/x"
)]
#[case::provider("'*/*'", "huggingface/*", "azure_ai/embed")]
#[case::inferred_openai("emb-*", "'*'", "emb-huggingface/org/embed")]
#[tokio::test]
async fn rejects_origin_change(#[case] pattern: &str, #[case] backend: &str, #[case] model: &str) {
    let list = format!(
        "- {{model_name: {pattern}, litellm_params: {{model: {backend}, api_key: own, api_base: 'https://hf.example/fallback'}}}}"
    );
    assert_refused(&list, BOTH, model, adapters::routes).await;
}

#[rstest]
#[case::literal("../private")]
#[case::encoded("%2e%2E/private")]
#[case::mixed(".%2e/private")]
#[case::query("..?rev=1")]
#[case::fragment("..#top")]
#[case::trailing(".. ")]
#[tokio::test]
async fn rejects_path_escape(#[case] capture: &str) {
    let model = format!("emb-{capture}");
    assert_refused(TEMPLATE, ALLOWED, &model, adapters::routes).await;
}

#[rstest]
#[case::bedrock("bedrock/*")]
#[case::sagemaker("sagemaker/*")]
#[tokio::test]
async fn aws_names_refuse_dot_segments(#[case] backend: &str) {
    let list = format!("- {{model_name: emb-*, litellm_params: {{model: {backend}, {AWS}}}}}");
    assert_refused(&list, "", "emb-..", adapters::routes).await;
}

#[tokio::test]
async fn revoked_host_is_refused() {
    assert_refused(TEMPLATE, ALLOWED, "emb-item", |state: Arc<ServerState>| {
        let overrides = &state.shared.config_sync.runtime_overrides;
        overrides.set_provider_url_allowed_hosts(json!([])).unwrap();
        adapters::routes(state)
    })
    .await;
}

#[tokio::test]
async fn unadapted_wildcards_stay_unrouted() {
    let list = "- {model_name: emb-*, litellm_params: {model: openai/*, api_key: own, api_base: 'https://hf.example/fallback'}}";
    assert_refused(list, "", "emb-item", adapters::routes).await;
}

#[tokio::test]
async fn team_patterns_are_checked() {
    let list = "- {model_name: internal, model_info: {team_id: red, team_public_model_name: 'tm-*'}, litellm_params: {model: huggingface/*, api_key: own, api_base: 'https://hf.example/fallback'}}";
    let key = caller_through_key_stage(r#"{"team_id":"red"}"#);
    let team = |state| adapters::routes(state).layer(Extension(key));
    assert_refused(list, BOTH, "tm-https://other.example/x", team).await;
}
