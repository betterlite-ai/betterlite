use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::str;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::http::StatusCode;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::search::records::SearchResponse;
use betterlite_router::search_tool_routing::attempt::select_attempt;
use betterlite_router::search_tool_routing::entry::SearchToolList;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Number;

use super::{
    RESTRICTED_KEY, SEARCH_HEADERS, SearchFailure, TeamAnswer, install_tools, mounted, search_tool,
    send, team_app,
};
use crate::app::inference::router_completion::tests::state_from;
use crate::auth_context::testing::{caller_through_key_stage, master_caller};
use crate::routes::rerank;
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

const WEB: &str = r#"{"search_tool_name":"web","litellm_params":{"search_provider":"serper","api_key":"sk-user","max_results":3}}"#;

async fn serper_base(state: &ServerState, address: SocketAddr) {
    state.shared.live_secrets.environment.lock().await.insert(
        "SERPER_API_BASE".to_owned(),
        format!("http://{address}/user"),
    );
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
    serper_base(&state, user.address).await;
    let body = format!(
        r#"{{"query":"rust","search_tool_name":"other","search_provider":"other","user_config":{{"search_tools":[{WEB}]}}}}"#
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
#[case::omitted("{}", "not found in router.search_tools")]
#[case::empty(r#"{"search_tools":[]}"#, "not found in router.search_tools")]
#[case::no_provider(
    r#"{"search_tools":[{"search_tool_name":"web"}]}"#,
    "search_provider not found in litellm_params"
)]
#[case::default_base(
    r#"{"default_litellm_params":{"base_url":"https://example.org"}}"#,
    "base_url"
)]
#[case::fallback_base(
    r#"{"fallbacks":[{"web":[{"model":"backup","api_base":"https://example.org"}]}]}"#,
    "api_base"
)]
#[case::group_and_override(
    r#"{"fallbacks":[{"api_base":[{"model":"web","base_url":"https://example.org"}]}]}"#,
    "through base_url"
)]
#[case::group_and_url(
    r#"{"fallbacks":[{"api_base":["openai/https://example.org"]}]}"#,
    "through model"
)]
#[case::fallback_model(
    r#"{"default_fallbacks":[{"model":"openai/https://example.org"}]}"#,
    "through model"
)]
#[case::file_url(
    r#"{"default_litellm_params":{"file_id":"https://example.org/file"}}"#,
    "through file_id"
)]
#[case::invalid(r#"{"search_tools":{}}"#, "search_tools")]
#[case::bad_entry(r#"{"search_tools":[false]}"#, "search_tools")]
#[case::misplaced_key(r#"{"search_tools":[{"api_key":"sk-hidden"}]}"#, "api_key")]
#[case::env(
    r#"{"search_tools":[{"litellm_params":{"api_key":"os.environ/SECRET"}}]}"#,
    "Environment variable references"
)]
#[case::list_outside_fallbacks(
    r#"{"default_litellm_params":{"api_base":["backup"]}}"#,
    "through api_base"
)]
#[case::nested_fallback(
    r#"{"fallbacks":[{"web":[{"model":"backup","fallbacks":[{"api_base":[{"model":"last","base_url":"https://example.org"}]}]}]}]}"#,
    "through base_url"
)]
#[tokio::test]
async fn user_search_failure_never_uses_proxy_tools(#[case] config: &str, #[case] detail: &str) {
    let proxy = upstream(SERPER);
    let state = proxy_web(proxy.address);
    let body = format!(r#"{{"query":"rust","num_retries":0,"user_config":{config}}}"#);
    let app = mounted(&state, master_caller());
    let (status, bytes) = send(app, "/search/web", Some(&body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bytes:?}");
    let answer: SearchFailure = serde_json::from_slice(&bytes).unwrap();
    assert!(
        answer.error.message.contains(detail),
        "{}",
        answer.error.message
    );
    assert_eq!(answer.error.code, "400");
    assert!(matches!(proxy.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn metadata_fallbacks_are_not_routing_targets() {
    let user = upstream(SERPER);
    let state = state_for(&empty_config());
    serper_base(&state, user.address).await;
    let metadata = r#"{"fallbacks":["https://example.org"]}"#;
    let body = format!(
        r#"{{"query":"rust","num_retries":0,"user_config":{{
            "default_litellm_params":{{"metadata":{metadata}}},
            "fallbacks":[{{"primary":[{{"model":"web","metadata":{metadata}}}]}}],
            "search_tools":[{WEB}]
        }}}}"#
    );
    let app = mounted(&state, master_caller());
    let (status, bytes) = send(app, "/search/primary", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let sent = user.finish().unwrap();
    assert!(sent.head.to_lowercase().contains("x-api-key: sk-user"));
}

#[tokio::test]
async fn user_search_requires_a_name() {
    let state = state_for(&empty_config());
    let app = mounted(&state, master_caller());
    let body = r#"{"query":"rust","user_config":{}}"#;
    let (status, bytes) = send(app, "/search", Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bytes:?}");
    let answer: SearchFailure = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer.error.code, "400");
    assert!(answer.error.message.contains("search_tool_name or model"));
}

#[tokio::test]
async fn user_search_accepts_model_as_the_tool_name() {
    let user = upstream(SERPER);
    let state = state_for(&empty_config());
    serper_base(&state, user.address).await;
    let app = mounted(&state, master_caller());
    let body = format!(
        r#"{{"model":"web","query":"rust","max_results":2,"user_config":{{"search_tools":[{WEB}]}}}}"#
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
    let state = state_for(&empty_config());
    serper_base(&state, user.address).await;
    let key = r#"{"api_key":"hashed-key","spend":4,"object_permission":{"object_permission_id":"perm-key","search_tools":["web"]}}"#;
    let app = mounted(&state, caller_through_key_stage(key));
    let body = format!(
        r#"{{"query":"rust","metadata":{{"model_group":"analytics"}},"user_config":{{"search_tools":[{WEB}]}}}}"#
    );
    let (status, bytes) = send(app, "/v1/search/web", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    assert_eq!(user.finish().unwrap().line, "POST /user/search HTTP/1.1");
}

#[rstest]
#[case::absent("default", None)]
#[case::present("web", Some("provider-model"))]
#[case::null("other", None)]
fn search_hop_restores_only_the_selected_provider_model(
    #[case] name: &str,
    #[case] expected: Option<&str>,
) {
    let mut web = search_tool("web");
    let model = Json::Text("provider-model".to_owned());
    web.litellm_params.extra.insert("model".to_owned(), model);
    let mut other = search_tool("other");
    other
        .litellm_params
        .extra
        .insert("model".to_owned(), Json::Null);
    let tools = SearchToolList::new(vec![search_tool("default"), web, other]);
    let mut random = StdRng::seed_from_u64(42);
    let picked = select_attempt(&tools, name, &JsonObject::new(), &mut random).unwrap();
    assert_eq!(
        picked.params.get("model").cloned(),
        expected.map(|value| Json::Text(value.to_owned()))
    );
}

#[tokio::test]
async fn parameterized_fallback_ignores_unrelated_metadata_with_matching_count() {
    let user = upstream(SERPER);
    let state = state_for(&empty_config());
    serper_base(&state, user.address).await;
    let key = r#"{"api_key":"hashed-key","spend":4,"object_permission":{"object_permission_id":"perm-key","search_tools":["missing","web"]}}"#;
    let app = mounted(&state, caller_through_key_stage(key));
    let target =
        r#"{"model":"web","litellm_metadata":{"model_group":"analytics","attempted_fallbacks":1}}"#;
    let body = format!(
        r#"{{"query":"rust","num_retries":0,"user_config":{{"fallbacks":[{{"missing":[{target}]}}],"search_tools":[{{"search_tool_name":"analytics"}},{WEB}]}}}}"#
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
#[case::nested(r#"{"model":"allowed-tool","fallbacks":["web"]}"#)]
#[case::denied_then_allowed(r#""web",{"model":"allowed-tool","query":"later"}"#)]
#[case::first_denial(r#""web","another""#)]
#[tokio::test]
async fn user_fallback_cannot_bypass_tool_permissions(#[case] target: &str) {
    let user = upstream(SERPER);
    let state = state_for(&empty_config());
    serper_base(&state, user.address).await;
    let app = team_app(&state, TeamAnswer::Granted);
    let body = format!(
        r#"{{"query":"rust","num_retries":0,"user_config":{{"fallbacks":[{{"allowed-tool":[{target}]}}],"search_tools":[{WEB}]}}}}"#
    );
    let (status, bytes) = send(app, "/search/allowed-tool", Some(&body)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{bytes:?}");
    let answer: SearchFailure = serde_json::from_slice(&bytes).unwrap();
    assert!(
        answer.error.message.contains("search tool: web"),
        "{bytes:?}"
    );
    assert!(matches!(user.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::nested(2, false, StatusCode::OK)]
#[case::exhausted(1, false, StatusCode::BAD_REQUEST)]
#[case::disabled(2, true, StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn nested_search_fallback_shares_depth(
    #[case] limit: u8,
    #[case] disabled: bool,
    #[case] expected: StatusCode,
) {
    let user = upstream(SERPER);
    let state = state_for(&empty_config());
    serper_base(&state, user.address).await;
    let target =
        format!(r#"{{"model":"secondary","fallbacks":["web"],"disable_fallbacks":{disabled}}}"#);
    let body = format!(
        r#"{{"query":"rust","num_retries":0,"max_fallbacks":{limit},"user_config":{{
            "fallbacks":[{{"primary":[{target}]}}],"search_tools":[{WEB}]
        }}}}"#
    );
    let app = mounted(&state, master_caller());
    let (status, bytes) = send(app, "/search/primary", Some(&body)).await;
    assert_eq!(status, expected, "{bytes:?}");
    if expected == StatusCode::OK {
        assert_eq!(user.finish().unwrap().line, "POST /user/search HTTP/1.1");
    } else {
        assert!(matches!(user.finish(), Err(FixtureError::NoRequest)));
    }
}

#[rstest]
#[case::absent("")]
#[case::no_provider(r#"{"search_tool_name":"missing"},"#)]
#[tokio::test]
async fn user_search_uses_its_own_fallback_chain(#[case] primary: &str) {
    let user = upstream(SERPER);
    let state = state_for(&empty_config());
    serper_base(&state, user.address).await;
    let app = mounted(&state, master_caller());
    let body = format!(
        r#"{{"query":"rust","num_retries":0,"user_config":{{"fallbacks":[{{"missing":["web"]}}],"search_tools":[{primary}{WEB}]}}}}"#
    );
    let (status, bytes) = send(app, "/search/missing", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    assert_eq!(user.finish().unwrap().line, "POST /user/search HTTP/1.1");
}

#[rstest]
#[case::mixed(r#"["missing",{"primary":["web"]}]"#)]
#[case::unmatched_object(r#"["web",{"model":"missing"}]"#)]
#[case::nested(r#"[{"primary":[{"model":"secondary","fallbacks":[{"secondary":["web"]}]}]}]"#)]
#[case::ignored_messages(
    r#"[{"model":"web","fallbacks":[{"other":[],"messages":[{"role":"user","content":"q"}]}]}]"#
)]
#[case::ignored_window_messages(
    r#"[{"model":"web","context_window_fallbacks":[{"other":[],"messages":[{"role":"user","content":"q"}]}]}]"#
)]
#[case::ignored_policy_messages(
    r#"[{"model":"web","content_policy_fallbacks":[{"other":[],"messages":[{"role":"user","content":"q"}]}]}]"#
)]
#[tokio::test]
async fn request_mapping_resolves_the_selected_group(#[case] fallbacks: &str) {
    let user = upstream(SERPER);
    let state = state_for(&empty_config());
    serper_base(&state, user.address).await;
    let body = format!(
        r#"{{"query":"rust","num_retries":0,"fallbacks":{fallbacks},
            "user_config":{{"search_tools":[{WEB}]}}}}"#
    );
    let app = mounted(&state, master_caller());
    let (status, bytes) = send(app, "/search/primary", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    assert_eq!(user.finish().unwrap().line, "POST /user/search HTTP/1.1");
}

#[tokio::test]
async fn next_deployment_order_runs_after_a_rate_limit_without_retries() {
    let user = serve_each(vec![
        reply("429 Too Many Requests", &SEARCH_HEADERS, "try next order"),
        reply("200 OK", &SEARCH_HEADERS, SERPER),
    ])
    .unwrap();
    let state = state_for(&empty_config());
    serper_base(&state, user.address).await;
    let body = format!(
        r#"{{"query":"rust","num_retries":0,"user_config":{{
            "num_retries":0,"search_tools":[{WEB}],"model_list":[
                {{"model_name":"web","litellm_params":{{"model":"openai/gpt-4o","order":1}}}},
                {{"model_name":"web","litellm_params":{{"model":"openai/gpt-4o-mini","order":2}}}}
            ]
        }}}}"#
    );
    let app = mounted(&state, master_caller());
    let (status, bytes) = send(app, "/search/web", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let requests = user.finish().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(!requests.last().unwrap().body.contains("_target_order"));
}

#[tokio::test]
async fn nested_chain_skips_the_already_attempted_web_target() {
    let user = serve_each(vec![
        reply("429 Too Many Requests", &SEARCH_HEADERS, "throttled"),
        reply("200 OK", &SEARCH_HEADERS, SERPER),
    ])
    .unwrap();
    let state = state_for(&empty_config());
    serper_base(&state, user.address).await;
    let nested =
        r#"{"model":"secondary","fallbacks":[{"model":"web"},{"model":"web","query":"second"}]}"#;
    let body = format!(
        r#"{{"query":"first","num_retries":0,"user_config":{{
            "fallbacks":[{{"primary":["web",{nested}]}}],"search_tools":[{WEB}]
        }}}}"#
    );
    let app = mounted(&state, master_caller());
    let (status, bytes) = send(app, "/search/primary", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let sent = user.finish().unwrap();
    let [first, second] = sent.as_slice() else {
        panic!("expected two distinct web attempts");
    };
    assert!(first.body.contains("first"));
    let payload: JsonObject = serde_json::from_str(&second.body).unwrap();
    assert_eq!(payload.get("q"), Some(&Json::Text("second".to_owned())));
}

#[tokio::test]
async fn api_base_is_a_valid_fallback_group_name() {
    let user = upstream(SERPER);
    let state = state_for(&empty_config());
    serper_base(&state, user.address).await;
    let body = format!(
        r#"{{"query":"rust","num_retries":0,"user_config":{{"fallbacks":[{{"api_base":["web"]}}],"search_tools":[{WEB}]}}}}"#
    );
    let (status, bytes) = send(
        mounted(&state, master_caller()),
        "/search/api_base",
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    assert_eq!(user.finish().unwrap().line, "POST /user/search HTTP/1.1");
}

#[tokio::test]
async fn missing_fallback_preserves_primary_model_denial() {
    let user = upstream(SERPER);
    let state = state_for(&empty_config());
    serper_base(&state, user.address).await;
    let app = team_app(&state, TeamAnswer::Granted);
    let body = format!(
        r#"{{"model":"web","query":"rust","num_retries":0,"user_config":{{"fallbacks":[{{"web":["missing"]}}],"search_tools":[{WEB}]}}}}"#
    );
    let (status, bytes) = send(app, "/search", Some(&body)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{bytes:?}");
    assert!(matches!(user.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn missing_fallback_preserves_primary_rate_limit() {
    let wire = reply(
        "429 Too Many Requests",
        &SEARCH_HEADERS,
        "primary throttled",
    );
    let user = serve(wire, Duration::ZERO).unwrap();
    let state = state_for(&empty_config());
    serper_base(&state, user.address).await;
    let body = format!(
        r#"{{"query":"rust","num_retries":0,"user_config":{{"fallbacks":[{{"web":["missing"]}}],"search_tools":[{WEB}]}}}}"#
    );
    let (status, bytes) = send(mounted(&state, master_caller()), "/search/web", Some(&body)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{bytes:?}");
    let answer: SearchFailure = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer.error.code, "429");
    assert!(
        answer.error.message.contains("primary throttled"),
        "{bytes:?}"
    );
    assert_eq!(user.finish().unwrap().line, "POST /user/search HTTP/1.1");
}

#[rstest]
#[case::failed(
    "500 Internal Server Error",
    "backup failed",
    StatusCode::TOO_MANY_REQUESTS
)]
#[case::success("200 OK", SERPER, StatusCode::OK)]
#[tokio::test]
async fn same_group_fallback_after_rate_limit(
    #[case] status_line: &str,
    #[case] answer: &str,
    #[case] expected: StatusCode,
) {
    let user = serve_each(vec![
        reply(
            "429 Too Many Requests",
            &SEARCH_HEADERS,
            "primary throttled",
        ),
        reply(status_line, &SEARCH_HEADERS, answer),
    ])
    .unwrap();
    let state = state_for(&empty_config());
    serper_base(&state, user.address).await;
    let body = format!(
        r#"{{"query":"rust","num_retries":0,"fallback_depth":1,"max_fallbacks":3,"user_config":{{"fallbacks":[{{"web":[{{"model":"web","query":"https://example.org/retry"}}]}}],"search_tools":[{WEB}]}}}}"#
    );
    let (status, bytes) = send(mounted(&state, master_caller()), "/search/web", Some(&body)).await;
    assert_eq!(status, expected, "{bytes:?}");
    let sent = user.finish().unwrap();
    let [first, second] = sent.as_slice() else {
        panic!("expected two search attempts");
    };
    assert!(first.body.contains("rust"));
    let payload: JsonObject = serde_json::from_str(&second.body).unwrap();
    assert_eq!(
        payload.get("q"),
        Some(&Json::Text("https://example.org/retry".to_owned()))
    );
}

#[rstest]
#[case::absent("", r#""web""#, "Search tool 'primary' not found")]
#[case::throttled_then_denied("", r#""web","denied""#, "Search tool 'primary' not found")]
#[case::denied_then_throttled("", r#""denied","another","web""#, "Search tool 'primary' not found")]
#[case::incomplete(
    r#"{"search_tool_name":"primary"},"#,
    r#""web""#,
    "search_provider not found in litellm_params for search tool 'primary'"
)]
#[tokio::test]
async fn failed_provider_fallback_preserves_primary_selection_error(
    #[case] primary: &str,
    #[case] targets: &str,
    #[case] detail: &str,
) {
    let wire = reply("429 Too Many Requests", &SEARCH_HEADERS, "backup throttled");
    let user = serve(wire, Duration::ZERO).unwrap();
    let state = state_for(&empty_config());
    serper_base(&state, user.address).await;
    let body = format!(
        r#"{{"query":"rust","num_retries":0,"user_config":{{"fallbacks":[{{"primary":[{targets}]}}],"search_tools":[{primary}{WEB}]}}}}"#
    );
    let key = r#"{"api_key":"hashed-key","object_permission":{"object_permission_id":"perm-key","search_tools":["primary","web"]}}"#;
    let app = mounted(&state, caller_through_key_stage(key));
    let (status, bytes) = send(app, "/search/primary", Some(&body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bytes:?}");
    let answer: SearchFailure = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer.error.code, "400");
    assert!(answer.error.message.contains(detail), "{bytes:?}");
    assert_eq!(user.finish().unwrap().line, "POST /user/search HTTP/1.1");
}

#[tokio::test]
async fn search_exhausts_retries_once_before_switching_tools() {
    let user = serve_each(vec![
        reply("429 Too Many Requests", &SEARCH_HEADERS, "first"),
        reply("429 Too Many Requests", &SEARCH_HEADERS, "retry"),
        reply("200 OK", &SEARCH_HEADERS, SERPER),
    ])
    .unwrap();
    let state = state_for(&empty_config());
    serper_base(&state, user.address).await;
    let body = format!(
        r#"{{"query":"rust","num_retries":1,"user_config":{{
            "model_list":[{{"model_name":"primary","litellm_params":{{"model":"openai/gpt-4o","api_key":"unused"}}}}],
            "fallbacks":[{{"primary":["web"]}}],
            "search_tools":[
                {{"search_tool_name":"primary","litellm_params":{{"search_provider":"serper","api_key":"sk-primary"}}}},
                {WEB}
            ]
        }}}}"#
    );
    let (status, bytes) = send(
        mounted(&state, master_caller()),
        "/search/primary",
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let sent = user.finish().unwrap();
    let [first, retry, fallback] = sent.as_slice() else {
        panic!("expected initial attempt, retry and backup");
    };
    assert!(first.head.to_lowercase().contains("x-api-key: sk-primary"));
    assert!(retry.head.to_lowercase().contains("x-api-key: sk-primary"));
    assert!(fallback.head.to_lowercase().contains("x-api-key: sk-user"));
}

#[tokio::test]
async fn parameterized_backup_runs_its_own_search_retries() {
    let user = serve_each(vec![
        reply("429 Too Many Requests", &SEARCH_HEADERS, "try again"),
        reply("200 OK", &SEARCH_HEADERS, SERPER),
    ])
    .unwrap();
    let state = state_for(&empty_config());
    serper_base(&state, user.address).await;
    let body = format!(
        r#"{{"query":"rust","num_retries":0,"user_config":{{
            "fallbacks":[{{"primary":[{{"model":"web","num_retries":1}}]}}],
            "search_tools":[{WEB}]
        }}}}"#
    );
    let app = mounted(&state, master_caller());
    let (status, bytes) = send(app, "/search/primary", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let sent = user.finish().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(
        sent.iter()
            .all(|call| call.head.to_lowercase().contains("x-api-key: sk-user"))
    );
}

#[tokio::test]
async fn context_failure_before_selection_survives_throttled_fallback() {
    let wire = reply("429 Too Many Requests", &SEARCH_HEADERS, "backup throttled");
    let backup = serve(wire, Duration::ZERO).unwrap();
    let state = state_from(
        "general_settings: {dangerously_allow_mock_testing_request_params: true}",
        &BTreeMap::new(),
    );
    serper_base(&state, backup.address).await;
    let body = format!(
        r#"{{"query":"rust","mock_testing_context_fallbacks":true,"num_retries":0,
            "user_config":{{
                "context_window_fallbacks":[{{"primary":["web"]}}],
                "search_tools":[
                    {{"search_tool_name":"primary","litellm_params":{{"search_provider":"serper","api_key":"sk-primary"}}}},
                    {WEB}
                ]
            }}
        }}"#
    );
    let app = mounted(&state, master_caller());
    let (status, bytes) = send(app, "/search/primary", Some(&body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bytes:?}");
    let answer: SearchFailure = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer.error.code, "400");
    assert!(
        answer.error.message.contains("Context_Window_Fallbacks"),
        "{bytes:?}"
    );
    let sent = backup.finish().unwrap();
    assert!(sent.head.to_lowercase().contains("x-api-key: sk-user"));
}

#[tokio::test]
async fn missing_tools_report_the_primary_name() {
    let state = state_for(&empty_config());
    let body =
        r#"{"query":"rust","num_retries":0,"user_config":{"fallbacks":[{"primary":["missing"]}]}}"#;
    let (status, bytes) = send(
        mounted(&state, master_caller()),
        "/search/primary",
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bytes:?}");
    let answer: SearchFailure = serde_json::from_slice(&bytes).unwrap();
    assert!(
        answer
            .error
            .message
            .contains("Search tool 'primary' not found"),
        "{bytes:?}"
    );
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

fn proxy_decider(address: SocketAddr, variables: &BTreeMap<String, String>) -> Arc<ServerState> {
    let config = format!(
        "model_list:\n  - model_name: judge\n    litellm_params: {{model: openai/jev-oracle, api_key: sk-config, api_base: 'http://{address}'}}\n"
    );
    let state = state_from(&config, variables);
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
    let variables = BTreeMap::from([(
        "OPENAI_BASE_URL".to_owned(),
        format!("http://{}", user.address),
    )]);
    let state = if installed {
        proxy_decider(proxy.address, &variables)
    } else {
        state_from("model_list: []", &variables)
    };
    let body = format!(
        r#"{{"model":"judge",{fields},"user_config":{{"model_list":[{{"model_name":"judge","litellm_params":{{"model":"openai/jev-oracle","api_key":"sk-user"}}}}]}}}}"#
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

#[rstest]
#[case::search(
    "/search/web",
    r#""query":"rust""#,
    "search_tools",
    r#""search_tool_name":"web""#,
    r#""search_provider":"serper","api_key":"caller""#
)]
#[case::decisions(
    "/decisions",
    QUESTIONS,
    "model_list",
    r#""model_name":"judge""#,
    r#""model":"openai/jev-oracle""#
)]
#[tokio::test]
async fn rejects_user_destinations(
    #[case] path: &str,
    #[case] fields: &str,
    #[case] list: &str,
    #[case] name: &str,
    #[case] params: &str,
) {
    let target = upstream(DECISION);
    let variables = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "proxy-key".to_owned())]);
    let state = state_from(
        "general_settings: {allow_client_side_credentials: true}",
        &variables,
    );
    let body = format!(
        r#"{{"model":"judge",{fields},"user_config":{{"{list}":[{{{name},"litellm_params":{{{params},"api_base":"http://{}"}}}}]}}}}"#,
        target.address
    );
    let (status, bytes) = send(mounted(&state, master_caller()), path, Some(&body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bytes:?}");
    assert!(str::from_utf8(&bytes).unwrap().contains("api_base"));
    assert!(matches!(target.finish(), Err(FixtureError::NoRequest)));
}

const NARROW: &str = r#"{"api_key":"hashed-key","models":["primary"]}"#;
const SPENT: &str = r#"{"api_key":"hashed-key","spend":10,"max_budget":5}"#;
const ALLOWED: &str = r#"{"api_key":"hashed-key","models":["primary","backup"]}"#;

#[rstest]
#[case::access(
    "enforce_fallback_model_access: true, enforce_fallback_budget: false",
    NARROW,
    false
)]
#[case::budget(
    "enforce_fallback_model_access: false, enforce_fallback_budget: true",
    SPENT,
    false
)]
#[case::allowed(
    "enforce_fallback_model_access: true, enforce_fallback_budget: true",
    ALLOWED,
    true
)]
#[tokio::test]
async fn fallback_checks_the_caller(
    #[case] settings: &str,
    #[case] key: &str,
    #[case] allowed: bool,
    #[values("/decisions", "/systemone", "/v1/rerank")] path: &str,
) {
    let primary = serve(
        reply("500 fixture", &SEARCH_HEADERS, r#"{"error":"unavailable"}"#),
        Duration::ZERO,
    )
    .unwrap();
    let backup = upstream(if path == "/v1/rerank" {
        r#"{"id":"backup","results":[{"index":0,"relevance_score":0.9}]}"#
    } else {
        DECISION
    });
    let state = fallback_state(settings, primary.address, backup.address).await;
    let caller = caller_through_key_stage(key);
    let app = if path == "/v1/rerank" {
        rerank::routes(&state).layer(Extension(caller))
    } else {
        mounted(&state, caller)
    };
    let (status, bytes) = send(app, path, Some(&fallback_body(path))).await;
    assert!(!primary.finish().unwrap().body.is_empty());
    if allowed {
        assert_eq!(status, StatusCode::OK, "{bytes:?}");
        assert!(!backup.finish().unwrap().body.is_empty());
    } else {
        assert!(status.is_server_error(), "{bytes:?}");
        assert!(matches!(backup.finish(), Err(FixtureError::NoRequest)));
    }
}

async fn fallback_state(
    settings: &str,
    primary: SocketAddr,
    backup: SocketAddr,
) -> Arc<ServerState> {
    let config = format!("general_settings: {{{settings}}}\nmodel_list: []");
    let variables = BTreeMap::from([
        (
            "HOSTED_VLLM_API_BASE".to_owned(),
            format!("http://{primary}"),
        ),
        ("OPENAI_BASE_URL".to_owned(), format!("http://{backup}")),
        ("COHERE_API_BASE".to_owned(), format!("http://{backup}")),
    ]);
    let state = state_from(&config, &variables);
    state
        .shared
        .live_secrets
        .environment
        .lock()
        .await
        .extend(variables);
    state
}

fn fallback_body(path: &str) -> String {
    let (fields, model) = match path {
        "/v1/rerank" => (
            r#""query":"q","documents":["a"]"#,
            "cohere/rerank-english-v3.0",
        ),
        "/systemone" => (STATE, "openai/jev-oracle"),
        _ => (QUESTIONS, "openai/jev-oracle"),
    };
    format!(
        r#"{{"model":"primary",{fields},"user_config":{{
            "num_retries":0,"fallbacks":[{{"primary":["backup"]}}],
            "model_list":[
                {{"model_name":"primary","litellm_params":{{"model":"hosted_vllm/first"}}}},
                {{"model_name":"backup","litellm_params":{{"model":"{model}","api_key":"caller"}}}}
            ]
        }}}}"#
    )
}
