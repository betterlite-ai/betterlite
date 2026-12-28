#![cfg(test)]

pub(crate) mod support;

use std::time::Duration;

use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_mcp::search_tool_refresh::RouterSearchRefresh as _;
use rstest::rstest;
use tokio::time::timeout;

use self::support::{
    Fixture, agent_response, fixture, fixture_without_database, fixture_without_router,
    general_settings, json, stored_tool, values_map,
};
use crate::config_boot::test_support::capture_logs;
use crate::db_config_overlay::state::RuntimeEffect;

#[tokio::test]
async fn loaders_run_in_litellm_order_and_finish_with_safe_overrides() {
    let fixture = fixture(&general_settings("{}"));
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    assert_eq!(
        fixture.calls(),
        vec![
            "guardrails",
            "policies",
            "attachments",
            "vector_stores",
            "vector_store_indexes",
            "mcp_flows",
            "mcp_issuers",
            "mcp_rows",
            "agents",
            "pass_through",
            "prompts",
            "search_tools",
            "tool_policy",
            "beta_headers",
            "sso",
            "cache",
            "semantic",
            "websearch",
            "vault",
            "cyberark",
            "config_param",
        ]
    );
    assert_eq!(
        fixture.store.param_names(),
        vec![String::from("litellm_settings")]
    );
}

#[tokio::test]
async fn a_closed_gate_skips_every_loader_but_the_ungated_overrides() {
    let fixture = fixture(&general_settings(r#"{"supported_db_objects": []}"#));
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    assert_eq!(fixture.calls(), vec!["config_param"]);
}

#[tokio::test]
async fn a_listed_gate_runs_only_the_listed_loaders() {
    let fixture = fixture(&general_settings(
        r#"{"supported_db_objects": ["policies", "prompts"]}"#,
    ));
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    assert_eq!(
        fixture.calls(),
        vec!["policies", "attachments", "prompts", "config_param"]
    );
}

#[tokio::test]
async fn a_failing_policy_sync_skips_the_attachments_and_the_rest_still_run() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture.store.fail("policies");
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    let calls = fixture.calls();
    assert!(!calls.contains(&"attachments"));
    assert!(calls.contains(&"agents"));
    assert!(logs.contents().contains(
        "litellm.proxy.proxy_server.py::ProxyConfig:_init_policies_in_db - policies failed"
    ));
}

#[tokio::test]
async fn a_successful_policy_and_tool_sync_logs_success() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    let text = logs.contents();
    assert!(text.contains("Successfully synced policies and attachments from DB"));
    assert!(text.contains("Successfully synced tool policy from DB"));
}

#[tokio::test]
async fn a_failing_agent_read_is_logged_and_the_pass_through_still_runs() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture.store.fail("agents");
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    assert!(fixture.calls().contains(&"pass_through"));
    assert!(
        logs.contents().contains(
            "litellm.proxy.proxy_server.py::ProxyConfig:_init_agents_in_db - agents failed"
        )
    );
}

#[tokio::test]
async fn a_failing_agent_load_logs_the_registry_error() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture.store.seed_agents(vec![agent_response(json!({
        "agent_id": "agent-1",
        "agent_name": "alpha",
        "agent_card_params": {}
    }))]);
    fixture.poison_agent_config();
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    assert!(fixture.calls().contains(&"pass_through"));
    assert!(logs.contents().contains(
        "litellm.proxy.proxy_server.py::ProxyConfig:_init_agents_in_db - config agent entry field `agent_name` must be a string"
    ));
}

#[tokio::test]
async fn the_agent_sync_waits_for_the_agent_reconcile_lock() {
    let fixture = fixture(&general_settings("{}"));
    let held = fixture.sync.agents.reconcile().await;
    let mut sync = Box::pin(fixture.sync.sync_non_llm_objects(&fixture.store));
    let blocked = timeout(Duration::from_millis(1), &mut sync).await;
    let _elapsed = blocked.expect_err("the agent sync must wait for the agent reconcile lock");
    assert!(!fixture.calls().contains(&"agents"));
    drop(held);
    sync.await;
    assert!(fixture.calls().contains(&"agents"));
}

#[tokio::test]
async fn a_failing_pass_through_is_logged_and_the_tool_policy_still_runs() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture.store.fail("pass_through");
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    assert!(fixture.calls().contains(&"tool_policy"));
    assert!(logs.contents().contains(
        "litellm.proxy.proxy_server.py::ProxyConfig:_init_pass_through_endpoints_in_db - pass_through failed"
    ));
}

#[tokio::test]
async fn a_failing_tool_policy_is_logged() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture.store.fail("tool_policy");
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    assert!(logs.contents().contains(
        "litellm.proxy.proxy_server.py::ProxyConfig:_init_tool_policy_in_db - tool_policy failed"
    ));
}

#[tokio::test]
async fn safe_overrides_apply_the_stored_row_and_scrub_remote_modules() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture.store.set_config_param(Some(json!({
        "turn_off_message_logging": true,
        "callbacks": ["s3://bucket/handler.py", "kept"]
    })));
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    assert_eq!(
        fixture.litellm_setting("turn_off_message_logging").await,
        Some(JsonValue::Bool(true))
    );
    assert_eq!(
        fixture.litellm_setting("callbacks").await,
        Some(json!(["kept"]))
    );
    assert!(
        fixture
            .runtime
            .effects()
            .contains(&RuntimeEffect::LitellmSetting {
                key: "turn_off_message_logging",
                value: JsonValue::Bool(true),
            })
    );
    assert!(
        logs.contents()
            .contains("Refused 1 remote-URL entries from DB-overlay litellm_settings.callbacks")
    );
}

#[tokio::test]
async fn a_null_litellm_settings_row_leaves_the_stored_settings_alone() {
    let fixture = fixture(&general_settings("{}"));
    fixture
        .seed_litellm_row(values_map(r#"{"turn_off_message_logging": false}"#))
        .await;
    fixture.store.set_config_param(Some(JsonValue::Null));
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    assert_eq!(
        fixture.litellm_setting("turn_off_message_logging").await,
        Some(JsonValue::Bool(false))
    );
    assert!(fixture.runtime.effects().is_empty());
}

#[tokio::test]
async fn a_failing_litellm_settings_read_is_logged_and_keeps_the_stored_settings() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture
        .seed_litellm_row(values_map(r#"{"turn_off_message_logging": false}"#))
        .await;
    fixture.store.fail("config_param");
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    assert_eq!(
        fixture.litellm_setting("turn_off_message_logging").await,
        Some(JsonValue::Bool(false))
    );
    assert!(logs.contents().contains(
        "litellm.proxy.proxy_server.py::ProxyConfig:_apply_safe_litellm_settings_overrides_from_db - config_param failed"
    ));
}

#[tokio::test]
async fn mcp_db_init_backfills_before_reading_rows() {
    let fixture = fixture(&general_settings(r#"{"supported_db_objects": ["mcp"]}"#));
    fixture.sync.init_mcp_servers_from_db().await;
    assert_eq!(fixture.calls(), ["mcp_flows", "mcp_issuers", "mcp_rows"]);
}

#[tokio::test]
async fn mcp_db_failures_are_independent() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture.store.fail("mcp_flows");
    fixture.store.fail("mcp_issuers");
    fixture.store.fail("mcp_rows");
    fixture.sync.init_mcp_servers_from_db().await;
    assert_eq!(fixture.calls(), ["mcp_flows", "mcp_issuers", "mcp_rows"]);
    let text = logs.contents();
    assert!(text.contains("litellm.proxy.proxy_server.py::ProxyConfig:_init_mcp_servers_in_db backfill - mcp_flows failed"));
    assert!(text.contains("litellm.proxy.proxy_server.py::ProxyConfig:_init_mcp_servers_in_db issuer stamp backfill - mcp_issuers failed"));
    assert!(text.contains(
        "litellm.proxy.proxy_server.py::ProxyConfig:_init_mcp_servers_in_db - mcp_rows failed"
    ));
}

#[tokio::test]
async fn mcp_db_periodic_retries_only_the_read() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture.store.fail("mcp_rows");
    fixture.sync.reload_mcp_servers_from_db().await;
    assert_eq!(fixture.calls(), ["mcp_rows"]);
    assert!(logs.contents().contains(
        "litellm.proxy.proxy_server.py::ProxyConfig:reload_mcp_servers_from_db - mcp_rows failed"
    ));
}

#[tokio::test]
async fn mcp_db_closed_gate_skips_both_jobs() {
    let fixture = fixture(&general_settings(r#"{"supported_db_objects": ["agents"]}"#));
    fixture.sync.init_mcp_servers_from_db().await;
    fixture.sync.reload_mcp_servers_from_db().await;
    assert!(fixture.calls().is_empty());
}

#[tokio::test]
async fn mcp_db_gate_is_independent_of_search_tools() {
    let fixture = fixture(&general_settings(
        r#"{"supported_db_objects": ["search_tools"]}"#,
    ));
    fixture.sync.init_mcp_servers_from_db().await;
    fixture.sync.reload_mcp_servers_from_db().await;
    fixture.sync.reload_search_tools_from_db().await;
    assert_eq!(fixture.calls(), ["search_tools"]);
}

#[tokio::test]
async fn mcp_db_sync_uses_its_database_argument() {
    let fixture =
        fixture_without_database(&general_settings(r#"{"supported_db_objects": ["mcp"]}"#));
    let (logs, _guard) = capture_logs();
    fixture.sync.init_mcp_servers_from_db().await;
    fixture.sync.reload_mcp_servers_from_db().await;
    assert!(fixture.calls().is_empty());
    assert_eq!(logs.contents(), "");
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    assert_eq!(
        fixture.calls(),
        ["mcp_flows", "mcp_issuers", "mcp_rows", "config_param"]
    );
}

#[tokio::test]
async fn reload_search_tools_waits_for_the_model_reconcile_lock() {
    let fixture = fixture(&general_settings("{}"));
    fixture.store.seed_search_tools(vec![stored_tool(json!({
        "search_tool_name": "db-tool",
        "litellm_params": {"search_provider": "tavily"}
    }))]);
    let held = fixture.sync.reconcile_lock.lock().await;
    let mut reload = Box::pin(fixture.sync.reload_search_tools_from_db());
    let blocked = timeout(Duration::from_millis(1), &mut reload).await;
    let _elapsed = blocked.expect_err("the reload must wait for the reconcile lock");
    assert!(fixture.router_names().is_empty());
    drop(held);
    reload.await;
    assert_eq!(fixture.router_names(), vec![String::from("db-tool")]);
}

#[tokio::test]
async fn the_startup_search_tool_load_does_not_take_the_model_reconcile_lock() {
    let fixture = fixture(&general_settings("{}"));
    fixture.store.seed_search_tools(vec![stored_tool(json!({
        "search_tool_name": "db-tool",
        "litellm_params": {"search_provider": "tavily"}
    }))]);
    let held = fixture.sync.reconcile_lock.lock().await;
    let outcome = timeout(
        Duration::from_secs(1),
        fixture.sync.sync_non_llm_objects(&fixture.store),
    )
    .await;
    drop(held);
    outcome.expect("the startup load must not wait for the model reconcile lock");
    assert_eq!(fixture.router_names(), vec![String::from("db-tool")]);
}

#[tokio::test]
async fn reload_search_tools_skips_when_the_gate_is_closed() {
    let fixture = fixture(&general_settings(r#"{"supported_db_objects": []}"#));
    fixture.store.seed_search_tools(vec![stored_tool(json!({
        "search_tool_name": "db-tool",
        "litellm_params": {"search_provider": "tavily"}
    }))]);
    fixture.sync.reload_search_tools_from_db().await;
    assert!(fixture.calls().is_empty());
    assert!(fixture.router_names().is_empty());
}

#[tokio::test]
async fn reload_search_tools_without_a_database_reads_nothing() {
    let fixture = fixture_without_database(&general_settings("{}"));
    let (logs, _guard) = capture_logs();
    fixture.sync.reload_search_tools_from_db().await;
    assert!(fixture.router_names().is_empty());
    assert_eq!(logs.contents(), "");
}

// the routes' refresh after a write: a reload into the router when there is one, and nothing installed without one
#[rstest]
#[case::with_a_router(fixture, &["db-tool"])]
#[case::without_a_router(fixture_without_router, &[])]
#[tokio::test]
async fn the_refresh_port_reports_a_completed_reload(
    #[case] build: fn(&JsonValue) -> Fixture,
    #[case] installed: &[&str],
) {
    let fixture = build(&general_settings("{}"));
    fixture.store.seed_search_tools(vec![stored_tool(json!({
        "search_tool_name": "db-tool",
        "litellm_params": {"search_provider": "tavily"}
    }))]);
    fixture.sync.refresh().await.expect("refresh");
    assert_eq!(fixture.calls(), vec!["search_tools"]);
    assert_eq!(fixture.router_names(), installed);
}
