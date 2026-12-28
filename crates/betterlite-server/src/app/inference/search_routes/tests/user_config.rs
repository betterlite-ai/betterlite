use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::str;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::search::records::SearchResponse;
use betterlite_router::search_tool_routing::entry::SearchToolList;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Number;

use super::super::access::SearchTargets;
use super::{
    RESTRICTED_KEY, SEARCH_HEADERS, SearchFailure, TeamAnswer, install_tools, mounted, search_tool,
    send, team_app,
};
use crate::app::inference::router_completion::tests::state_from;
use crate::auth_context::testing::{caller_through_key_stage, master_caller};
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

const SERPER: &str = r#"{"organic":[{"title":"Rust","link":"https://example.org/rust","snippet":"Found","position":1}]}"#;
const DECISION: &str = r#"{"model":"jev-oracle","answers":[{"type":"predicate","name":"first","probability":0.9}],"usage":{"input_tokens":3,"output_tokens":5,"total_tokens":8}}"#;
const QUESTIONS: &str = r#""input":"Blue sky","questions":[{"type":"predicate","name":"first","instructions":"Is it true?"}]"#;
const STATE: &str =
    r#""state":"Blue sky","questions":{"first":{"type":"noul","instructions":"Is it true?"}}"#;

fn upstream(answer: &str) -> Serving {
    let wire = reply("200 OK", &SEARCH_HEADERS, answer);
    serve(wire, Duration::ZERO).unwrap()
}

fn proxy_web(address: SocketAddr) -> Arc<ServerState> {
    let state = state_for(&empty_config());
    let mut web = search_tool("web");
    web.litellm_params.search_provider = Some("serper".to_owned());
    web.litellm_params.api_base = Some(format!("http://{address}"));
    web.litellm_params.api_key = Some(SecretString::from("sk-config"));
    install_tools(&state, vec![web]);
    state
}

fn web_tool(address: SocketAddr) -> String {
    format!(
        r#"{{"search_tool_name":"web","litellm_params":{{"search_provider":"serper","api_key":"sk-user","api_base":"http://{address}/user","max_results":3}}}}"#
    )
}

#[rstest]
#[case::configured(true)]
#[case::absent(false)]
#[tokio::test]
async fn user_search_only_contacts_the_users_web_tool(#[case] installed: bool) {
    let user = upstream(SERPER);
    let proxy = upstream(SERPER);
    let state = if installed {
        proxy_web(proxy.address)
    } else {
        state_for(&empty_config())
    };
    let tool = web_tool(user.address);
    let body = format!(
        r#"{{"query":"rust","search_tool_name":"other","search_provider":"other","user_config":{{"search_tools":[{tool}]}}}}"#
    );
    let app = mounted(&state, master_caller());
    let (status, bytes) = send(app, "/v1/search/web", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let answer: SearchResponse = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer.results.first().unwrap().snippet, "Found");
    assert!(!answer.extra.contains_key("_hidden_params"));
    let sent = user.finish().unwrap();
    assert_eq!(sent.line, "POST /user/search HTTP/1.1");
    assert!(sent.head.to_lowercase().contains("x-api-key: sk-user"));
    let payload: JsonObject = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(payload.get("q"), Some(&Json::Text("rust".to_owned())));
    assert_eq!(payload.get("num"), Some(&Json::Number(Number::from(3_u8))));
    assert!(!payload.contains_key("user_config"));
    assert!(matches!(proxy.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::omitted("{}", 500, "not found in router.search_tools")]
#[case::empty(r#"{"search_tools":[]}"#, 500, "not found in router.search_tools")]
#[case::no_provider(
    r#"{"search_tools":[{"search_tool_name":"web"}]}"#,
    500,
    "search_provider not found in litellm_params"
)]
#[case::invalid(r#"{"search_tools":{}}"#, 400, "search_tools")]
#[case::bad_entry(r#"{"search_tools":[false]}"#, 400, "search_tools")]
#[case::misplaced_key(r#"{"search_tools":[{"api_key":"sk-hidden"}]}"#, 400, "api_key")]
#[case::env(
    r#"{"search_tools":[{"litellm_params":{"api_key":"os.environ/SECRET"}}]}"#,
    400,
    "Environment variable references"
)]
#[tokio::test]
async fn user_search_failure_never_uses_proxy_tools(
    #[case] config: &str,
    #[case] code: u16,
    #[case] detail: &str,
) {
    let proxy = upstream(SERPER);
    let state = proxy_web(proxy.address);
    let body = format!(r#"{{"query":"rust","num_retries":0,"user_config":{config}}}"#);
    let app = mounted(&state, master_caller());
    let (status, bytes) = send(app, "/search/web", Some(&body)).await;
    assert_eq!(status, code, "{bytes:?}");
    let answer: SearchFailure = serde_json::from_slice(&bytes).unwrap();
    assert!(
        answer.error.message.contains(detail),
        "{}",
        answer.error.message
    );
    assert_eq!(answer.error.code, code.to_string());
    assert!(matches!(proxy.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn user_search_accepts_model_as_the_tool_name() {
    let user = upstream(SERPER);
    let tool = web_tool(user.address);
    let state = state_for(&empty_config());
    let app = mounted(&state, master_caller());
    let body = format!(
        r#"{{"model":"web","query":"rust","max_results":2,"user_config":{{"search_tools":[{tool}]}}}}"#
    );
    let (status, bytes) = send(app, "/search", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let sent = user.finish().unwrap();
    let payload: JsonObject = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(payload.get("num"), Some(&Json::Number(Number::from(2_u8))));
}

#[tokio::test]
async fn user_search_checks_key_before_building_router() {
    let state = state_for(&empty_config());
    let app = mounted(&state, caller_through_key_stage(RESTRICTED_KEY));
    let body = r#"{"query":"rust","user_config":{"search_tools":false}}"#;
    let (status, bytes) = send(app, "/search/web", Some(body)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{bytes:?}");
    assert!(str::from_utf8(&bytes).unwrap().contains("Key not allowed"));
}

#[tokio::test]
async fn unrelated_metadata_is_not_a_search_target() {
    let user = upstream(SERPER);
    let tool = web_tool(user.address);
    let state = state_for(&empty_config());
    let key = r#"{"api_key":"hashed-key","spend":4,"object_permission":{"object_permission_id":"perm-key","search_tools":["web"]}}"#;
    let app = mounted(&state, caller_through_key_stage(key));
    let body = format!(
        r#"{{"query":"rust","metadata":{{"model_group":"analytics"}},"user_config":{{"search_tools":[{tool}]}}}}"#
    );
    let (status, bytes) = send(app, "/v1/search/web", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    assert_eq!(user.finish().unwrap().line, "POST /user/search HTTP/1.1");
}

#[test]
fn search_hop_restores_only_the_selected_provider_model() {
    let mut web = search_tool("web");
    let model = Json::Text("provider-model".to_owned());
    web.litellm_params
        .extra
        .insert("model".to_owned(), model.clone());
    let mut other = search_tool("other");
    other
        .litellm_params
        .extra
        .insert("model".to_owned(), Json::Null);
    let tools = SearchToolList::new(vec![search_tool("web"), web, other]);
    let targets = SearchTargets::bind(&tools);
    let snapshot = tools.entries();
    let mut entries = snapshot
        .iter()
        .map(|tool| tool.litellm_params.extra.clone());
    let mut first = entries.next().unwrap();
    assert_eq!(targets.current_tool(&mut first).unwrap(), "web");
    assert!(!first.contains_key("model"));
    let missing = targets.current_tool(&mut first).unwrap_err();
    assert!(missing.to_string().contains("missing search tool"));
    let mut second = entries.next().unwrap();
    assert_eq!(targets.current_tool(&mut second).unwrap(), "web");
    assert_eq!(second.get("model"), Some(&model));
    let mut third = entries.next().unwrap();
    assert_eq!(targets.current_tool(&mut third).unwrap(), "other");
    assert!(!third.contains_key("model"));
}

#[tokio::test]
async fn parameterized_fallback_ignores_unrelated_metadata_with_matching_count() {
    let user = upstream(SERPER);
    let tool = web_tool(user.address);
    let state = state_for(&empty_config());
    let key = r#"{"api_key":"hashed-key","spend":4,"object_permission":{"object_permission_id":"perm-key","search_tools":["missing","web"]}}"#;
    let app = mounted(&state, caller_through_key_stage(key));
    let target =
        r#"{"model":"web","litellm_metadata":{"model_group":"analytics","attempted_fallbacks":1}}"#;
    let body = format!(
        r#"{{"query":"rust","num_retries":0,"user_config":{{"fallbacks":[{{"missing":[{target}]}}],"search_tools":[{{"search_tool_name":"analytics"}},{tool}]}}}}"#
    );
    let (status, bytes) = send(app, "/v1/search/missing", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    assert_eq!(user.finish().unwrap().line, "POST /user/search HTTP/1.1");
}

#[rstest]
#[case::bare(r#""web""#)]
#[case::parameterized(
    r#"{"model":"web","litellm_metadata":{"model_group":"allowed-tool","attempted_fallbacks":1}}"#
)]
#[tokio::test]
async fn user_fallback_cannot_bypass_tool_permissions(#[case] target: &str) {
    let user = upstream(SERPER);
    let tool = web_tool(user.address);
    let state = state_for(&empty_config());
    let app = team_app(&state, TeamAnswer::Granted);
    let body = format!(
        r#"{{"query":"rust","num_retries":0,"user_config":{{"fallbacks":[{{"allowed-tool":[{target}]}}],"search_tools":[{tool}]}}}}"#
    );
    let (status, bytes) = send(app, "/search/allowed-tool", Some(&body)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{bytes:?}");
    assert!(matches!(user.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn user_search_uses_its_own_fallback_chain() {
    let user = upstream(SERPER);
    let tool = web_tool(user.address);
    let state = state_for(&empty_config());
    let app = mounted(&state, master_caller());
    let body = format!(
        r#"{{"query":"rust","num_retries":0,"user_config":{{"fallbacks":[{{"missing":["web"]}}],"search_tools":[{tool}]}}}}"#
    );
    let (status, bytes) = send(app, "/search/missing", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    assert_eq!(user.finish().unwrap().line, "POST /user/search HTTP/1.1");
}

#[rstest]
#[case::key("api_key")]
#[case::base("api_base")]
#[tokio::test]
async fn explicit_credentials_skip_the_invalid_search_config(#[case] name: &str) {
    let proxy = upstream(SERPER);
    let state = proxy_web(proxy.address);
    let body = format!(r#"{{"query":"rust","{name}":"provided","user_config":false}}"#);
    let app = mounted(&state, master_caller());
    let (status, bytes) = send(app, "/search/web", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    assert!(
        proxy
            .finish()
            .unwrap()
            .head
            .to_lowercase()
            .contains("x-api-key: sk-config")
    );
}

fn proxy_decider(address: SocketAddr) -> Arc<ServerState> {
    let config = format!(
        "model_list:\n  - model_name: judge\n    litellm_params: {{model: openai/jev-oracle, api_key: sk-config, api_base: 'http://{address}'}}\n"
    );
    let state = state_from(&config, &BTreeMap::new());
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    state
}

#[rstest]
#[case::decisions("/v1/decisions", QUESTIONS, true)]
#[case::systemone("/systemone", STATE, false)]
#[tokio::test]
async fn decisions_run_the_requested_method_on_the_user_router(
    #[case] path: &str,
    #[case] fields: &str,
    #[case] installed: bool,
) {
    let user = upstream(DECISION);
    let proxy = upstream(DECISION);
    let state = if installed {
        proxy_decider(proxy.address)
    } else {
        state_for(&empty_config())
    };
    let body = format!(
        r#"{{"model":"judge",{fields},"user_config":{{"model_list":[{{"model_name":"judge","litellm_params":{{"model":"openai/jev-oracle","api_key":"sk-user","api_base":"http://{}"}}}}]}}}}"#,
        user.address
    );
    let app = mounted(&state, master_caller());
    let (status, bytes) = send(app, path, Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let answer: JsonObject = serde_json::from_slice(&bytes).unwrap();
    assert!(!answer.contains_key("_hidden_params"));
    assert_eq!(
        matches!(answer.get("answers"), Some(Json::List(_))),
        path == "/v1/decisions"
    );
    let sent = user.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/decisions HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer sk-user")
    );
    assert!(!sent.body.contains("user_config"));
    assert!(matches!(proxy.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn explicit_credentials_keep_decisions_on_the_direct_route() {
    let direct = upstream(DECISION);
    let state = state_for(&empty_config());
    let body = format!(
        r#"{{"model":"openai/jev-oracle",{QUESTIONS},"api_key":"sk-direct","api_base":"http://{}","user_config":false}}"#,
        direct.address
    );
    let app = mounted(&state, master_caller());
    let (status, bytes) = send(app, "/decisions", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    assert!(
        direct
            .finish()
            .unwrap()
            .head
            .to_lowercase()
            .contains("authorization: bearer sk-direct")
    );
}

#[tokio::test]
async fn decisions_report_router_refusal() {
    let state = state_for(&empty_config());
    let body = format!(r#"{{"model":"judge",{QUESTIONS},"user_config":{{"search_tools":false}}}}"#);
    let app = mounted(&state, master_caller());
    let (status, bytes) = send(app, "/decisions", Some(&body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bytes:?}");
    assert!(str::from_utf8(&bytes).unwrap().contains("search_tools"));
}
