use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum::{Extension, Router};
use betterlite_http::proxy::base_builder;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_catalog::types::{Authority, LookupRequest};
use betterlite_router::model_catalog_lookup::alias::AliasTarget;
use betterlite_router::model_catalog_lookup::fields::text;
use futures_util::future::join;
use rstest::rstest;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::adapters::{self, AWS, FOUNDRY, SAGEMAKER, VECTOR, check_body, sagemaker_request};
use super::{ErrorEnvelope, assert_mock, caller_through_key_stage, exchange, installed, post};
use crate::proxy_router::tests::router_over;
use crate::routes::embeddings::wildcard::{Source, WildcardError, candidates, resolved};
use crate::state::ServerState;

const HUB: &str = "huggingface.co";
const ROUTER: &str = "router.huggingface.co";
const LIMIT: Duration = Duration::from_secs(10);
const TEMPLATE: &str = "- {model_name: emb-*, litellm_params: {model: 'huggingface/https://hf.example/models/*', api_key: own, api_base: 'https://hf.example/fallback'}}";
const ALLOWED: &str = "provider_url_destination_allowed_hosts: [hf.example]";
const BOTH: &str = "provider_url_destination_allowed_hosts: [hf.example, other.example]";
const TITAN: &str = r#"{"embedding":[0.25,0.5],"inputTextTokenCount":1}"#;
const ORDERED: &str = "- {model_name: emb-*, litellm_params: {model: azure_ai/embed, api_key: own, order: 1}}\n- {model_name: emb-*, litellm_params: {model: azure_ai/embed, api_key: own, order: 2, mock_response: [2]}}";

// the adapters only build https URLs for these hosts, so a test can intercept them only through loopback with a self-signed certificate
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

async fn tls_head(list: &str, settings: &str, host: &str, body: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hosts = [(host, listener.local_addr().unwrap())];
    let router = adapters::routes(serving(list, settings, &hosts));
    let call = exchange(router, body, StatusCode::OK);
    let served = sagemaker_request(listener, reply("200 OK", &[], VECTOR));
    let ((head, _), _) = timeout(LIMIT, join(served, call)).await.unwrap();
    head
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
#[case::disallowed_backup(1, "'huggingface/https://blocked.example/models/*', order: 2")]
#[case::unadapted_primary(2, "openai/*, order: 1")]
#[tokio::test]
async fn foundry_serves_beside_another_row(#[case] order: u8, #[case] other: &str) {
    let upstream = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let list = format!(
        "- {{model_name: emb-*, litellm_params: {{model: azure_ai/embed, api_key: own, api_base: 'http://{}', order: {order}}}}}\n- {{model_name: emb-*, litellm_params: {{model: {other}, api_key: own}}}}",
        upstream.address
    );
    let body = r#"{"model":"emb-item","input":"hello"}"#;
    let router = adapters::routes(serving(&list, ALLOWED, &[]));
    let _answer = exchange(router, body, StatusCode::OK).await;
    let sent = upstream.finish().unwrap();
    check_body(&sent.body, r#"{"model":"embed","input":"hello"}"#);
}

#[tokio::test]
async fn undecodable_primary_reports_its_error() {
    let live = ORDERED.replace("order: 1", "order: 1, timeout: private-value");
    let router = adapters::routes(installed(ORDERED, &live));
    let request = r#"{"model":"emb-item","input":"hello"}"#;
    let answer = post(router, request, StatusCode::INTERNAL_SERVER_ERROR).await;
    let ErrorEnvelope { error } = serde_json::from_slice(&answer).unwrap();
    let expected = "the embedding deployment could not be decoded";
    assert_eq!(error.message, expected);
}

#[rstest]
#[case::id("openai/embed", "pinned")]
#[case::backend("azure_ai/embed", "azure_ai/embed")]
#[case::literal("openai/embed", "emb-*")]
#[tokio::test]
async fn direct_names_skip_wildcard_policy(#[case] backend: &str, #[case] model: &str) {
    let list = format!(
        "- {{model_name: emb-*, model_info: {{id: pinned}}, litellm_params: {{model: {backend}, api_key: own, mock_response: [1]}}}}"
    );
    let router = adapters::routes(installed(&list, &list));
    let body = format!(r#"{{"model":"{model}","input":"hello"}}"#);
    assert_mock(router, &body, "pinned", &[1.0_f64]).await;
}

#[tokio::test]
async fn inferred_pattern_keeps_its_registration_after_provider_change() {
    let list = "- {model_name: 'bedrock/*', model_info: {team_public_model_name: emb-item}, litellm_params: {model: 'huggingface/https://blocked.example/*', api_key: own}}";
    let state = serving(list, ALLOWED, &[]);
    let mut router = router_over(&state.config, serde_saphyr::from_str(list).unwrap());
    router.inferred = Box::new(|_| Some("bedrock".to_owned()));
    let (view, indexes) = (router.catalog_snapshot(), router.indexes_snapshot());
    let lookup = LookupRequest {
        model: "emb-item",
        specific_deployment: false,
        authority: Authority::default(),
    };
    let (found, patterns) = candidates((&router, &view, &indexes), &lookup, &state).unwrap();
    let row = found.candidates.deployments().first().unwrap();
    assert!(!row.model_info.contains_key("team_id"));
    assert_eq!(
        text(&row.model_info, "team_public_model_name"),
        Some(lookup.model)
    );
    assert_eq!(litellm_model(row), "huggingface/https://blocked.example/*");
    let expected = "huggingface/https://blocked.example/emb-item";
    assert!(
        matches!(&patterns, Source::Pattern(pairs) if pairs.first().unwrap().model == expected)
    );
    router.inferred = Box::new(|_| None);
    assert_eq!((router.inferred)(lookup.model), None);
    let refused = resolved(&state, row, &patterns);
    assert!(matches!(refused, Err(WildcardError::Host)));
}

#[tokio::test]
async fn alias_to_fixed_pattern_checks_the_host() {
    let backend = "huggingface/https://blocked.example/item";
    let list = format!(
        "- {{model_name: huggingface/*, litellm_params: {{model: '{backend}', api_key: own}}}}"
    );
    let message = assert_refused(&list, ALLOWED, "public", |state| {
        let router = state.shared.router.get().unwrap();
        let mut indexes = router.indexes.write().unwrap();
        Arc::make_mut(&mut indexes)
            .aliases
            .insert("public".to_owned(), AliasTarget::Name(backend.to_owned()));
        drop(indexes);
        adapters::routes(state)
    })
    .await;
    assert_eq!(message, WildcardError::Host.to_string());
}

#[tokio::test]
async fn captured_reference_stays_literal() {
    let list = "- {model_name: emb-*, litellm_params: {model: '*', custom_llm_provider: huggingface, api_key: own}}";
    let body =
        r#"{"model":"emb-os.environ/MODEL","input":"hello","input_type":"feature-extraction"}"#;
    let head = tls_head(list, "", ROUTER, body).await;
    let line = "POST /hf-inference/pipeline/feature-extraction/os.environ/MODEL HTTP/1.1";
    assert!(head.starts_with(line), "{head}");
}

#[tokio::test]
async fn empty_capture_is_valid() {
    let list =
        "- {model_name: emb*, litellm_params: {model: huggingface/org/embed*, api_key: own}}";
    let body = r#"{"model":"emb","input":"hello","input_type":"feature-extraction"}"#;
    let head = tls_head(list, "", ROUTER, body).await;
    let line = head.lines().next().unwrap();
    assert!(line.ends_with("/org/embed HTTP/1.1"), "{line}");
    let inference = "POST /hf-inference/pipeline/feature-extraction/";
    assert!(line.starts_with(inference), "{line}");
}

fn bedrock(backend: &str) -> (Router, Serving) {
    let upstream = serve(reply("200 OK", &[], TITAN), Duration::ZERO).unwrap();
    let list = format!(
        "- {{model_name: emb-*, litellm_params: {{model: {backend}, {AWS}, api_base: 'http://{}'}}}}",
        upstream.address
    );
    (adapters::routes(serving(&list, "", &[])), upstream)
}

async fn assert_bedrock_line(backend: &str, model: &str, line: &str) {
    let (router, upstream) = bedrock(backend);
    let body = format!(r#"{{"model":"{model}","input":"hello"}}"#);
    let _answer = exchange(router, &body, StatusCode::OK).await;
    assert_eq!(upstream.finish().unwrap().line, line);
}

#[rstest]
#[case::parent("safe", Some(".."))]
#[case::traversal("safe", Some("a/../b"))]
#[case::dot("safe", Some("."))]
#[case::empty("safe", Some(""))]
#[case::slash("safe", Some("a/b"))]
#[case::backslash("safe", Some(r"a\b"))]
#[case::deployment("..", None)]
#[case::deployment_path("a/../b", None)]
#[tokio::test]
async fn rejects_bedrock_model_id(#[case] saved: &str, #[case] supplied: Option<&str>) {
    let backend = format!("'bedrock/amazon.titan-embed-text-*', model_id: '{saved}'");
    let (router, upstream) = bedrock(&backend);
    let id = serde_json::to_string(&supplied).unwrap();
    let body = format!(r#"{{"model":"emb-v2:0","input":"hello","model_id":{id}}}"#);
    assert_no_request(router, &body, upstream).await;
}

#[tokio::test]
async fn bedrock_quotes_override_once() {
    let (router, upstream) = bedrock("'bedrock/amazon.titan-embed-text-*', model_id: 'a/../b'");
    let body = r#"{"model":"emb-v2:0","input":"hello","model_id":"target:0"}"#;
    let _answer = exchange(router, body, StatusCode::OK).await;
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /model/target%3A0/invoke HTTP/1.1"
    );
}

#[tokio::test]
async fn bedrock_quotes_model_once() {
    let line = "POST /model/amazon.titan-embed-text-v2%3A0/invoke HTTP/1.1";
    assert_bedrock_line("'bedrock/amazon.titan-embed-text-*'", "emb-v2:0", line).await;
}

#[tokio::test]
async fn bedrock_infers_a_fixed_model() {
    let line = "POST /model/amazon.titan-embed-text-v1/invoke HTTP/1.1";
    assert_bedrock_line("amazon.titan-embed-text-v1", "emb-any", line).await;
}

async fn sagemaker_head(model: &str) -> String {
    let list = format!("- {{model_name: emb-*, litellm_params: {{model: sagemaker/*, {AWS}}}}}");
    let body = format!(r#"{{"model":"{model}","input":"hello"}}"#);
    let head = tls_head(&list, "", SAGEMAKER, &body).await;
    assert!(head.contains("authorization: AWS4-HMAC-SHA256 Credential=route-access/"));
    head
}

#[tokio::test]
async fn sagemaker_quotes_endpoint() {
    let head = sagemaker_head("emb-team/model").await;
    let line = "POST /endpoints/team%2Fmodel/invocations HTTP/1.1";
    assert!(head.starts_with(line), "{head}");
}

#[rstest]
#[case::prefix("emb-sagemaker/team", "/endpoints/sagemaker%2Fteam/invocations")]
#[case::delimiters("emb-team/..#v", "/endpoints/team%2F..%23v/invocations")]
#[tokio::test]
async fn sagemaker_keeps_captured_text(#[case] model: &str, #[case] path: &str) {
    let head = sagemaker_head(model).await;
    assert!(head.starts_with(&format!("POST {path} HTTP/1.1")), "{head}");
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
    let router = adapters::routes(serving(list, "", &hosts));
    let call = exchange(router, body, StatusCode::OK);
    let tag = r#"{"pipeline_tag":"feature-extraction"}"#;
    let described = sagemaker_request(lookup, reply("200 OK", &[], tag));
    let served = sagemaker_request(inference, reply("200 OK", &[], VECTOR));
    let upstream = join(described, served);
    let (((asked, _), (posted, _)), _) = timeout(LIMIT, join(upstream, call)).await.unwrap();
    let lookup_line = "GET /api/models/org/embed HTTP/1.1";
    assert!(asked.starts_with(lookup_line), "{asked}");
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
#[case::fixed_root(
    "- {model_name: emb-*, litellm_params: {model: 'huggingface/https://hf.example', api_key: own}}",
    "emb-x",
    "POST / HTTP/1.1"
)]
#[case::spaced_dots(TEMPLATE, "emb-.. ?rev=1", "POST /models/..%20?rev=1 HTTP/1.1")]
#[tokio::test]
async fn model_url_precedes_base(#[case] list: &str, #[case] model: &str, #[case] line: &str) {
    let body =
        format!(r#"{{"model":"{model}","input":"hello","input_type":"feature-extraction"}}"#);
    let head = tls_head(list, ALLOWED, "hf.example", &body).await;
    assert!(head.starts_with(line), "{head}");
}

// every host a refused request could reach points at one listener that must stay unasked
async fn assert_refused<F>(list: &str, settings: &str, model: &str, gateway: F) -> String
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
    assert_no_request(router, &body, upstream).await
}

async fn assert_no_request(router: Router, body: &str, upstream: Serving) -> String {
    let answer = post(router, body, StatusCode::BAD_REQUEST).await;
    let ErrorEnvelope { error } = serde_json::from_slice(&answer).unwrap();
    assert_eq!(error.error_type, "invalid_request_error");
    assert_eq!(error.code, "400");
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
    error.message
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

#[rstest]
#[case::team("")]
#[case::global_beside_team(
    "\n- {model_name: 'tm-*', litellm_params: {model: huggingface/*, api_key: own}}"
)]
#[case::starred_member(
    "\n- {model_name: 'tm-*', model_info: {team_id: red, team_public_model_name: served}, litellm_params: {model: huggingface/*, api_key: own}}"
)]
#[tokio::test]
async fn team_patterns_are_checked(#[case] global: &str) {
    let list = format!(
        "- {{model_name: internal, model_info: {{team_id: red, team_public_model_name: 'tm-*'}}, litellm_params: {{model: huggingface/*, api_key: own, api_base: 'https://hf.example/fallback'}}}}{global}"
    );
    let key = caller_through_key_stage(r#"{"team_id":"red"}"#);
    assert_refused(&list, BOTH, "tm-https://other.example/x", |state| {
        adapters::routes(state).layer(Extension(key))
    })
    .await;
}
