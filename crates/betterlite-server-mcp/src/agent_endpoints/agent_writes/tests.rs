#![cfg(test)]

pub(crate) mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::agents::AgentResponse;
use betterlite_core::agents::json::AgentJson;
use betterlite_server_base::caller_identity::PROXY_ADMIN_ROLE;
use betterlite_server_base::management_rbac::AGENTS_DISABLED;
use betterlite_server_management::key_management::flow::DATABASE_MESSAGE;
use rstest::rstest;

use self::support::FakeFeature;
use self::support::FakeReads;
use self::support::FakeRegistry;
use self::support::FakeStore;
use self::support::FakeUrls;
use self::support::Reply;
use self::support::caller;
use self::support::core_agent;
use self::support::send;
use self::support::state;
use super::ProxyUrls;
use super::proxy_urls;

const POST_PATH: &str = "/v1/agents";
const AGENT_PATH: &str = "/v1/agents/agent-1";
const CREATE_BODY: &str = r#"{"agent_name":"writer"}"#;
const REPLACE_BODY: &str = r#"{"agent_name":"writer"}"#;
const PATCH_BODY: &str = "{}";
const CARD_BODY: &str = r#"{"agent_name":"writer","agent_card_params":{"protocolVersion":"1.0","name":"Card Agent","description":"d","url":"http://upstream.test/","version":"1.0.0","defaultInputModes":["text"],"defaultOutputModes":["text"],"capabilities":{"streaming":true},"skills":[]}}"#;
const ADMIN: &str = PROXY_ADMIN_ROLE;
const USER: &str = "internal_user";
const PRISMA_TEXT: &str = "Prisma client not initialized";

fn store() -> Arc<FakeStore> {
    Arc::new(FakeStore::answering(core_agent("agent-1", "writer")))
}

fn reads(existing: Option<AgentResponse>) -> Arc<FakeReads> {
    Arc::new(FakeReads::over(existing))
}

fn no_database() -> Arc<FakeReads> {
    Arc::new(FakeReads::without_database())
}

fn registry() -> Arc<FakeRegistry> {
    Arc::new(FakeRegistry::empty())
}

fn urls() -> Arc<FakeUrls> {
    Arc::new(FakeUrls::new())
}

fn allow() -> FakeFeature {
    FakeFeature { denial: false }
}

fn deny() -> FakeFeature {
    FakeFeature { denial: true }
}

#[derive(serde::Deserialize)]
struct ErrorBody {
    detail: TestDetail,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum TestDetail {
    Text(String),
    Object { error: String },
}

fn detail_text(reply: &Reply) -> String {
    match reply.json::<ErrorBody>().detail {
        TestDetail::Text(text) => text,
        TestDetail::Object { error } => panic!("the detail is a string, got {error}"),
    }
}

fn detail_object(reply: &Reply) -> String {
    match reply.json::<ErrorBody>().detail {
        TestDetail::Object { error } => error,
        TestDetail::Text(text) => panic!("the detail is an object, got {text}"),
    }
}

#[rstest]
#[case::post("POST", POST_PATH)]
#[case::put("PUT", AGENT_PATH)]
#[case::patch("PATCH", AGENT_PATH)]
#[case::delete("DELETE", AGENT_PATH)]
#[tokio::test]
async fn every_write_route_requires_an_authenticated_caller(
    #[case] method: &str,
    #[case] path: &str,
) {
    let reply = send(
        state(store(), reads(None), urls(), registry(), allow()),
        method,
        path,
        None,
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{method} {path}");
}

#[tokio::test]
async fn a_body_that_does_not_fit_answers_422_before_the_feature_check() {
    let admin = caller(ADMIN, Some("admin-1"));
    let reply = send(
        state(store(), reads(None), urls(), registry(), deny()),
        "POST",
        POST_PATH,
        Some(r#"{"agent_name":5}"#),
        Some(&admin),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let patch_reply = send(
        state(store(), reads(None), urls(), registry(), deny()),
        "PATCH",
        AGENT_PATH,
        Some(r#"{"agent_name":5}"#),
        Some(&admin),
    )
    .await;
    assert_eq!(patch_reply.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[rstest]
#[case::post("POST", POST_PATH, Some(CREATE_BODY))]
#[case::put("PUT", AGENT_PATH, Some(REPLACE_BODY))]
#[case::patch("PATCH", AGENT_PATH, Some(PATCH_BODY))]
#[case::delete("DELETE", AGENT_PATH, None)]
#[tokio::test]
async fn the_feature_check_answers_before_the_admin_check(
    #[case] method: &str,
    #[case] path: &str,
    #[case] body: Option<&str>,
) {
    let user = caller(USER, Some("user-1"));
    let reply = send(
        state(store(), reads(None), urls(), registry(), deny()),
        method,
        path,
        body,
        Some(&user),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{method} {path}");
    assert_eq!(detail_object(&reply), AGENTS_DISABLED, "{method} {path}");
}

#[tokio::test]
async fn a_non_admin_answers_the_management_denial_before_the_database_check() {
    let user = caller(USER, Some("user-1"));
    let reply = send(
        state(store(), no_database(), urls(), registry(), allow()),
        "POST",
        POST_PATH,
        Some(CREATE_BODY),
        Some(&user),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        detail_object(&reply),
        "Only proxy admins can create, update, or delete agents. Your role=internal_user"
    );
}

#[rstest]
#[case::post("POST", POST_PATH, Some(CREATE_BODY))]
#[case::delete("DELETE", AGENT_PATH, None)]
#[tokio::test]
async fn post_and_delete_without_a_database_answer_the_prisma_text(
    #[case] method: &str,
    #[case] path: &str,
    #[case] body: Option<&str>,
) {
    let admin = caller(ADMIN, Some("admin-1"));
    let reply = send(
        state(store(), no_database(), urls(), registry(), allow()),
        method,
        path,
        body,
        Some(&admin),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR, "{method}");
    assert_eq!(detail_text(&reply), PRISMA_TEXT, "{method}");
}

#[rstest]
#[case::put("PUT", Some(REPLACE_BODY))]
#[case::patch("PATCH", Some(PATCH_BODY))]
#[tokio::test]
async fn put_and_patch_without_a_database_answer_the_db_not_connected_text(
    #[case] method: &str,
    #[case] body: Option<&str>,
) {
    let admin = caller(ADMIN, Some("admin-1"));
    let reply = send(
        state(store(), no_database(), urls(), registry(), allow()),
        method,
        AGENT_PATH,
        body,
        Some(&admin),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR, "{method}");
    assert_eq!(detail_text(&reply), DATABASE_MESSAGE, "{method}");
}

#[tokio::test]
async fn the_proxy_url_comes_from_the_request_host_and_root_path() {
    let admin = caller(ADMIN, Some("admin-1"));
    let fake_urls = urls();
    let fake_store = store();
    let reply = send(
        state(
            Arc::clone(&fake_store),
            reads(None),
            Arc::clone(&fake_urls),
            registry(),
            allow(),
        ),
        "POST",
        POST_PATH,
        Some(CARD_BODY),
        Some(&admin),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        *fake_urls.calls(),
        vec![(String::from("http://proxy.test:4000/"), String::new())]
    );
    let records = fake_store.records();
    let added = records.added.first().unwrap();
    let card = added.agent.agent_card_params.as_ref().unwrap();
    let value = serde_json::to_value(card).unwrap();
    let provider_url = value
        .pointer("/provider/url")
        .and_then(AgentJson::as_str)
        .unwrap();
    assert_eq!(provider_url, "http://proxy.test:4000");
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(records);
}

fn config_with_proxy_base_url(value: Option<&str>) -> Config {
    let mut lookup = BTreeMap::new();
    if let Some(base_url) = value {
        lookup.insert(String::from("PROXY_BASE_URL"), base_url.to_owned());
    }
    ConfigLoader { lookup }.load("{}").expect("a valid config")
}

#[test]
fn the_proxy_base_url_setting_wins_and_a_set_but_empty_value_stays_empty() {
    let request_base = "http://localhost:4000/api/";
    let root = "/api";
    let unset = proxy_urls(&config_with_proxy_base_url(None));
    assert_eq!(
        ProxyUrls::custom_url(&unset, request_base, root),
        "http://localhost:4000/api"
    );
    let empty = proxy_urls(&config_with_proxy_base_url(Some("")));
    assert_eq!(ProxyUrls::custom_url(&empty, request_base, root), "/api");
    let set = proxy_urls(&config_with_proxy_base_url(Some(
        "https://proxy.example.com",
    )));
    assert_eq!(
        ProxyUrls::custom_url(&set, request_base, root),
        "https://proxy.example.com/api"
    );
}
