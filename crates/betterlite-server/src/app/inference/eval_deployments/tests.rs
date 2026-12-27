#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;

use crate::api::eval_call_route::{EvalCallKind, EvalDeployments as _};
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

use super::{RouterEvalDeployments, eval_call_route};

const CONFIG: &str = r#"
model_list:
  - model_name: eval-group
    litellm_params:
      model: openai/gpt-4o-mini
      api_base: https://eval.example/v1
      api_key: sk-eval
      api_version: "2024-02-01"
    model_info:
      id: eval-deployment-id
  - model_name: blocked-group
    litellm_params:
      model: openai/gpt-4o
      api_base: https://blocked.example/v1
      api_key: sk-blocked
"#;

fn text(value: &str) -> JsonValue {
    JsonValue::String(value.to_owned())
}

fn map(entries: &[(&str, JsonValue)]) -> JsonMap {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

fn data_for(model: &str) -> JsonMap {
    map(&[("model", text(model))])
}

fn fixture_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(CONFIG)
    .unwrap()
}

fn state_with_deployments() -> Arc<ServerState> {
    let config = fixture_config();
    let state = state_for(&config);
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    for entry in &mut parts.entries {
        if entry.model_name == "blocked-group" {
            entry
                .model_info
                .insert("blocked".to_owned(), Json::Bool(true));
            entry
                .model_info
                .insert("team_id".to_owned(), Json::Text("team-a".to_owned()));
        }
    }
    let router = ProxyRouter::build(parts).unwrap();
    assert!(state.shared.router.install(router));
    state
}

fn state_with_empty_router() -> Arc<ServerState> {
    let config = empty_config();
    let state = state_for(&config);
    let parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    let router = ProxyRouter::build(parts).unwrap();
    assert!(state.shared.router.install(router));
    state
}

fn blocked_deployment_id(state: &ServerState) -> String {
    let router = state.shared.router.get().unwrap();
    let snapshot = router.catalog_snapshot();
    snapshot
        .models
        .iter()
        .find(|spec| spec.model_name == "blocked-group")
        .and_then(|spec| spec.id())
        .unwrap()
        .to_owned()
}

fn id_credentials() -> JsonMap {
    map(&[
        ("api_key", text("sk-eval")),
        ("api_base", text("https://eval.example/v1")),
        ("api_version", text("2024-02-01")),
    ])
}

fn group_params_expected() -> JsonMap {
    let mut expected = map(&[
        ("model", text("openai/gpt-4o-mini")),
        ("api_key", text("sk-eval")),
        ("api_base", text("https://eval.example/v1")),
        ("api_version", text("2024-02-01")),
    ]);
    for flag in [
        "allow_client_keepalive_override",
        "use_in_pass_through",
        "use_litellm_proxy",
        "use_xai_oauth",
        "merge_reasoning_content_in_choices",
    ] {
        expected.insert(flag.to_owned(), JsonValue::Bool(false));
    }
    expected
}

#[test]
fn credentials_for_id_reads_the_exact_deployment() {
    let state = state_with_deployments();
    let adapter = RouterEvalDeployments {
        views: Arc::clone(&state.shared.router_views),
    };
    assert_eq!(
        adapter.credentials_for_id("eval-deployment-id"),
        Some(id_credentials())
    );
    assert_eq!(adapter.credentials_for_id("eval-group"), None);
    assert_eq!(adapter.credentials_for_id("missing-id"), None);
}

#[test]
fn credentials_for_id_returns_none_for_a_blocked_deployment() {
    let state = state_with_deployments();
    let blocked_id = blocked_deployment_id(&state);
    let adapter = RouterEvalDeployments {
        views: Arc::clone(&state.shared.router_views),
    };
    assert_eq!(adapter.credentials_for_id(&blocked_id), None);
}

#[test]
fn group_params_reads_the_whole_deployment_without_nulls() {
    let state = state_with_deployments();
    let adapter = RouterEvalDeployments {
        views: Arc::clone(&state.shared.router_views),
    };
    assert_eq!(
        adapter.group_params("eval-group"),
        Some(group_params_expected())
    );
    assert_eq!(adapter.group_params("blocked-group"), None);
    assert_eq!(adapter.group_params("missing-group"), None);
}

#[test]
fn reads_return_none_without_an_installed_router() {
    let state = state_for(&empty_config());
    let adapter = RouterEvalDeployments {
        views: Arc::clone(&state.shared.router_views),
    };
    assert_eq!(adapter.credentials_for_id("eval-deployment-id"), None);
    assert_eq!(adapter.group_params("eval-group"), None);
}

#[test]
fn eval_call_route_with_model_list_merges_group_params() {
    let state = state_with_deployments();
    let call_route = eval_call_route(&state);
    let data = map(&[("model", text("eval-group")), ("input", text("kept"))]);
    let prepared = call_route
        .prepare(EvalCallKind::CreateEval, data, None)
        .unwrap();
    assert_eq!(prepared.get("model"), Some(&text("openai/gpt-4o-mini")));
    assert_eq!(prepared.get("api_key"), Some(&text("sk-eval")));
    assert_eq!(
        prepared.get("api_base"),
        Some(&text("https://eval.example/v1"))
    );
    assert_eq!(prepared.get("api_version"), Some(&text("2024-02-01")));
    assert_eq!(prepared.get("input"), Some(&text("kept")));
}

#[test]
fn eval_call_route_with_model_list_merges_id_credentials() {
    let state = state_with_deployments();
    let call_route = eval_call_route(&state);
    let prepared = call_route
        .prepare(EvalCallKind::GetEval, data_for("eval-deployment-id"), None)
        .unwrap();
    assert_eq!(prepared.get("model"), Some(&text("eval-deployment-id")));
    assert_eq!(prepared.get("api_key"), Some(&text("sk-eval")));
    assert_eq!(
        prepared.get("api_base"),
        Some(&text("https://eval.example/v1"))
    );
    assert_eq!(prepared.get("api_version"), Some(&text("2024-02-01")));
}

#[test]
fn eval_call_route_with_model_list_blocks_the_blocked_deployments_team() {
    let state = state_with_deployments();
    let call_route = eval_call_route(&state);
    let error = call_route
        .prepare(
            EvalCallKind::CreateEval,
            data_for("blocked-group"),
            Some("team-a"),
        )
        .unwrap_err();
    assert_eq!(error.status(), 403);
    assert_eq!(error.to_string(), "Model is blocked");
    let allowed = call_route
        .prepare(
            EvalCallKind::CreateEval,
            data_for("blocked-group"),
            Some("team-b"),
        )
        .unwrap();
    assert_eq!(allowed.get("model"), Some(&text("blocked-group")));
    assert_eq!(allowed.get("api_key"), None);
}

#[test]
fn eval_call_route_without_model_list_leaves_data_unchanged() {
    let state = state_with_empty_router();
    let call_route = eval_call_route(&state);
    let data = data_for("eval-group");
    let prepared = call_route
        .prepare(EvalCallKind::CreateEval, data.clone(), None)
        .unwrap();
    assert_eq!(prepared, data);
}

#[test]
fn eval_call_route_without_an_installed_router_is_not_found() {
    let state = state_for(&empty_config());
    let call_route = eval_call_route(&state);
    let error = call_route
        .prepare(EvalCallKind::CreateEval, data_for("eval-group"), None)
        .unwrap_err();
    assert_eq!(error.status(), 400);
    assert!(
        error
            .to_string()
            .starts_with("/evals: Invalid model name passed in model=eval-group.")
    );
}
