use axum::http::StatusCode;
use betterlite_config::loader::startup::process_environment;

use super::support::{
    CredentialCall, FACTORY_BODY, Recorded, TEST_KEY, TestDeps, auth_json, call, detail_text,
    header_text, request, rerun_test_with_environment, text,
};
use crate::pass_through_logging::tinyfish::settings::API_BASE_VARIABLE;
use crate::pass_through_logging::tinyfish::{TINYFISH_TIMEOUT_SECONDS, resolve_tinyfish_api_base};

const MISSING_KEY_DETAIL: &str = "TinyFish API key not found. Set the TINYFISH_API_KEY environment variable or add a deployment with use_in_pass_through: true.";
const AUTHENTICATED_RUNS_DETAIL: &str = "Request fields [profile_id, use_profile, use_vault] run with the shared TinyFish account's saved credentials and are disabled on this proxy. Ask the proxy admin to set TINYFISH_ALLOW_AUTHENTICATED_RUNS=true to allow them.";
const CHILD_MARKER: &str = "B3626_TINYFISH_BASE_CHILD";
const OVERRIDE: &str = "https://agent.override.test";

#[tokio::test]
async fn tinyfish_route_forwards_a_run_with_the_key_and_the_run_allowance() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, body) = call(
        &app,
        request(
            "POST",
            "/tinyfish/v1/automation/run",
            Some("application/json"),
            br#"{"goal": "open the page"}"#,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(text(&body), FACTORY_BODY);
    let calls = deps.routes.calls();
    assert_eq!(calls.len(), 1);
    assert_run_call(&calls[0]);
    assert_eq!(
        deps.credentials.calls(),
        vec![CredentialCall {
            provider: "tinyfish".to_owned(),
            region: None,
        }]
    );
}

// the factory call the run forwards: its target, provider, allowance and key
fn assert_run_call(recorded: &Recorded) {
    let base = resolve_tinyfish_api_base();
    assert_eq!(recorded.endpoint, "v1/automation/run");
    assert_eq!(recorded.target, format!("{base}/v1/automation/run"));
    assert_eq!(recorded.custom_llm_provider.as_deref(), Some("tinyfish"));
    assert_eq!(recorded.is_streaming_request, None);
    assert_eq!(
        recorded.timeout.map(f64::to_bits),
        Some(TINYFISH_TIMEOUT_SECONDS.to_bits())
    );
    assert_eq!(
        header_text(&recorded.headers, "x-api-key"),
        Some(TEST_KEY.to_owned())
    );
    assert_eq!(header_text(&recorded.headers, "authorization"), None);
    assert_eq!(recorded.auth, auth_json());
    assert_eq!(recorded.subpath, None);
}

#[tokio::test]
async fn tinyfish_route_answers_401_without_a_key() {
    let mut deps = TestDeps::default();
    deps.key = None;
    let app = deps.app();
    let (status, body) = call(
        &app,
        request("GET", "/tinyfish/v1/runs/run-1", None, b"", None),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(detail_text(&body), MISSING_KEY_DETAIL);
    assert!(deps.routes.calls().is_empty());
    assert_eq!(
        deps.credentials.calls(),
        vec![CredentialCall {
            provider: "tinyfish".to_owned(),
            region: None,
        }]
    );
}

#[tokio::test]
async fn tinyfish_route_answers_403_for_authenticated_run_fields() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, body) = call(
        &app,
        request(
            "POST",
            "/tinyfish/v1/automation/run",
            Some("application/json"),
            br#"{"goal": "x", "use_profile": true, "use_vault": true, "profile_id": "p1"}"#,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(detail_text(&body), AUTHENTICATED_RUNS_DETAIL);
    assert!(deps.credentials.calls().is_empty());
    assert!(deps.routes.calls().is_empty());
}

#[tokio::test]
async fn tinyfish_route_checks_the_authenticated_fields_before_the_key() {
    let mut deps = TestDeps::default();
    deps.key = None;
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "POST",
            "/tinyfish/v1/automation/run-async",
            Some("application/json"),
            br#"{"profile_id": "p1"}"#,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(deps.credentials.calls().is_empty());
}

#[tokio::test]
async fn tinyfish_route_forwards_authenticated_run_fields_when_allowed() {
    let mut deps = TestDeps::default();
    deps.allow_authenticated_runs = true;
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "POST",
            "/tinyfish/v1/automation/run-sse",
            Some("application/json"),
            br#"{"use_vault": true, "credential_item_ids": ["item-1"]}"#,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(deps.routes.calls().len(), 1);
}

#[tokio::test]
async fn tinyfish_route_does_not_gate_the_authenticated_fields_off_the_automation_paths() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "POST",
            "/tinyfish/v1/runs/run-1/cancel",
            Some("application/json"),
            br#"{"profile_id": "p1"}"#,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(deps.routes.calls().len(), 1);
}

#[tokio::test]
async fn tinyfish_route_drops_the_query_from_the_target() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "GET",
            "/tinyfish/v1/runs/run-1?expand=steps",
            None,
            b"",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let calls = deps.routes.calls();
    let base = resolve_tinyfish_api_base();
    assert_eq!(calls[0].target, format!("{base}/v1/runs/run-1"));
    assert_eq!(calls[0].uri, "/tinyfish/v1/runs/run-1?expand=steps");
}

// The child runs this test again with the base in its own environment, so the route resolves it fresh.
#[tokio::test]
async fn tinyfish_route_targets_the_agent_api_base_from_the_environment() {
    if process_environment().contains_key(CHILD_MARKER) {
        assert_eq!(resolve_tinyfish_api_base(), OVERRIDE);
        let deps = TestDeps::default();
        let app = deps.app();
        let (status, _) = call(
            &app,
            request(
                "POST",
                "/tinyfish/v1/automation/run",
                Some("application/json"),
                b"{}",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(
            deps.routes.calls()[0].target,
            format!("{OVERRIDE}/v1/automation/run")
        );
        println!("{CHILD_MARKER}");
        return;
    }
    let this_test = module_path!()
        .split_once("::")
        .map(|(_crate_name, path)| {
            format!("{path}::tinyfish_route_targets_the_agent_api_base_from_the_environment")
        })
        .expect("the module path has a crate prefix");
    rerun_test_with_environment(&this_test, API_BASE_VARIABLE, OVERRIDE, CHILD_MARKER);
}
