#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_db::mcp_stored_contracts::JsonValue as StoredJson;
use betterlite_models::decisions::Json;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::search_tool_routing::entry::{SearchToolEntry, SearchToolParams};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::config::{ConfigSearchTool, ConfigSearchToolParams};
use super::error::SearchToolsError;
use super::merge::{MergedSearchTool, merge_search_tools, router_entries};
use super::parse::parse_search_tools;
use crate::config_boot::test_support::capture_logs;
use crate::db_object_sync::tests::support::{
    config_map, fixture, fixture_without_router, general_settings, json, stored_tool,
};

fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

async fn parse(
    text: &str,
    env: &[(&str, &str)],
) -> Result<Option<Vec<ConfigSearchTool>>, SearchToolsError> {
    let config = config_map(text);
    let lookup = SecretLookup::environment_only();
    parse_search_tools(&config, &lookup, &environment(env)).await
}

fn decision(text: &str) -> Json {
    serde_json::from_str(text).expect("decision json")
}

fn json_map(text: &str) -> JsonMap {
    serde_json::from_str(text).expect("json map")
}

fn config_tool(name: &str) -> ConfigSearchTool {
    ConfigSearchTool {
        search_tool_id: None,
        search_tool_name: name.to_owned(),
        litellm_params: ConfigSearchToolParams {
            search_provider: String::from("p"),
            api_key: None,
            api_base: None,
            extra: JsonMap::new(),
        },
        search_tool_info: None,
    }
}

#[tokio::test]
async fn the_top_level_list_is_parsed_and_environment_values_resolved() {
    let (logs, _guard) = capture_logs();
    let tools = parse(
        r#"{"search_tools": [{"search_tool_name": "s1", "litellm_params": {"search_provider": "tavily", "api_key": "os.environ/TAVILY_KEY"}}]}"#,
        &[("TAVILY_KEY", "secret")],
    ).await
    .expect("parsed")
    .expect("configured");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].search_tool_name, "s1");
    assert_eq!(tools[0].litellm_params.search_provider, "tavily");
    assert_eq!(
        tools[0]
            .litellm_params
            .api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some(String::from("secret"))
    );
    let text = logs.contents();
    assert!(text.contains("LiteLLM: Proxy initialized with Search Tools:"));
    assert!(text.contains("    s1 (tavily)"));
}

#[rstest]
#[case::general_settings(
    r#"{"general_settings": {"search_tools": [{"search_tool_name": "s1", "litellm_params": {"search_provider": "p"}}]}}"#
)]
#[case::empty_top_level(
    r#"{"search_tools": [], "general_settings": {"search_tools": [{"search_tool_name": "s1", "litellm_params": {"search_provider": "p"}}]}}"#
)]
#[tokio::test]
async fn general_settings_answer_when_the_top_level_list_is_empty(#[case] text: &str) {
    let tools = parse(text, &[]).await.expect("parsed").expect("configured");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].search_tool_name, "s1");
}

#[tokio::test]
async fn the_top_level_list_wins_over_general_settings() {
    let tools = parse(
        r#"{"search_tools": [{"search_tool_name": "top", "litellm_params": {"search_provider": "p"}}], "general_settings": {"search_tools": [{"search_tool_name": "general", "litellm_params": {"search_provider": "p"}}]}}"#,
        &[],
    ).await
    .expect("parsed")
    .expect("configured");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].search_tool_name, "top");
}

#[rstest]
#[case::nothing("{}")]
#[case::empty_list(r#"{"search_tools": []}"#)]
#[case::null_list(r#"{"search_tools": null, "general_settings": {}}"#)]
#[case::empty_general_list(r#"{"general_settings": {"search_tools": []}}"#)]
#[tokio::test]
async fn an_unconfigured_search_tools_key_parses_to_nothing(#[case] text: &str) {
    assert!(parse(text, &[]).await.expect("parsed").is_none());
}

#[tokio::test]
async fn a_search_tools_value_that_is_not_a_list_is_refused() {
    let error = parse(r#"{"search_tools": {"a": 1}}"#, &[])
        .await
        .expect_err("not a list");
    assert_eq!(error.to_string(), "search_tools must be a list");
}

#[tokio::test]
async fn general_settings_that_are_not_an_object_are_refused() {
    let error = parse(r#"{"general_settings": []}"#, &[])
        .await
        .expect_err("not an object");
    assert_eq!(error.to_string(), "general_settings must be an object");
}

#[rstest]
#[case::entry_not_object(
    r#"{"search_tools": [5, {"search_tool_name": "ok", "litellm_params": {"search_provider": "p"}}]}"#,
    "search_tools[0] must be an object"
)]
#[case::name_missing(
    r#"{"search_tools": [{"litellm_params": {"search_provider": "p"}}, {"search_tool_name": "ok", "litellm_params": {"search_provider": "p"}}]}"#,
    "search_tool_name is required"
)]
#[case::name_not_text(
    r#"{"search_tools": [{"search_tool_name": 5, "litellm_params": {"search_provider": "p"}}, {"search_tool_name": "ok", "litellm_params": {"search_provider": "p"}}]}"#,
    "search_tool_name must be a string"
)]
#[case::params_missing(
    r#"{"search_tools": [{"search_tool_name": "bad"}, {"search_tool_name": "ok", "litellm_params": {"search_provider": "p"}}]}"#,
    "litellm_params is required"
)]
#[case::params_not_object(
    r#"{"search_tools": [{"search_tool_name": "bad", "litellm_params": []}, {"search_tool_name": "ok", "litellm_params": {"search_provider": "p"}}]}"#,
    "litellm_params must be an object"
)]
#[case::provider_missing(
    r#"{"search_tools": [{"search_tool_name": "bad", "litellm_params": {}}, {"search_tool_name": "ok", "litellm_params": {"search_provider": "p"}}]}"#,
    "search_provider is required"
)]
#[case::provider_not_text(
    r#"{"search_tools": [{"search_tool_name": "bad", "litellm_params": {"search_provider": 5}}, {"search_tool_name": "ok", "litellm_params": {"search_provider": "p"}}]}"#,
    "search_provider must be a string"
)]
#[case::api_key_not_text(
    r#"{"search_tools": [{"search_tool_name": "bad", "litellm_params": {"search_provider": "p", "api_key": 5}}, {"search_tool_name": "ok", "litellm_params": {"search_provider": "p"}}]}"#,
    "api_key must be a string or null"
)]
#[case::api_base_not_text(
    r#"{"search_tools": [{"search_tool_name": "bad", "litellm_params": {"search_provider": "p", "api_base": []}}, {"search_tool_name": "ok", "litellm_params": {"search_provider": "p"}}]}"#,
    "api_base must be a string or null"
)]
#[case::search_tool_id_not_text(
    r#"{"search_tools": [{"search_tool_name": "bad", "search_tool_id": 7, "litellm_params": {"search_provider": "p"}}, {"search_tool_name": "ok", "litellm_params": {"search_provider": "p"}}]}"#,
    "search_tool_id must be a string or null"
)]
#[case::info_not_object(
    r#"{"search_tools": [{"search_tool_name": "bad", "search_tool_info": "text", "litellm_params": {"search_provider": "p"}}, {"search_tool_name": "ok", "litellm_params": {"search_provider": "p"}}]}"#,
    "search_tool_info must be an object"
)]
#[case::secret_unresolvable(
    r#"{"search_tools": [{"search_tool_name": "bad", "litellm_params": {"search_provider": "p", "api_key": "os.environ/oidc/token"}}, {"search_tool_name": "ok", "litellm_params": {"search_provider": "p"}}]}"#,
    "could not resolve the secret in api_key"
)]
#[tokio::test]
async fn a_broken_tool_is_logged_and_the_next_one_still_parses(
    #[case] text: &str,
    #[case] message: &str,
) {
    let (logs, _guard) = capture_logs();
    let tools = parse(text, &[]).await.expect("parsed").expect("configured");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].search_tool_name, "ok");
    let logged = logs.contents();
    assert!(logged.contains("Error parsing search tool"));
    assert!(logged.contains(message));
}

#[tokio::test]
async fn a_list_whose_only_tool_fails_parses_to_nothing() {
    let (logs, _guard) = capture_logs();
    let tools = parse(r#"{"search_tools": [{"search_tool_name": "bad"}]}"#, &[])
        .await
        .expect("parsed");
    assert!(tools.is_none());
    assert!(logs.contents().contains("Error parsing search tool bad:"));
}

#[tokio::test]
async fn every_other_parameter_is_kept_as_it_was_sent() {
    let tools = parse(
        r#"{"search_tools": [{"search_tool_name": "s1", "search_tool_id": "db-1", "search_tool_info": {"description": "d"}, "litellm_params": {"search_provider": "p", "api_base": "https://x", "timeout": 30, "max_results": 5, "max_retries": 2}}]}"#,
        &[],
    ).await
    .expect("parsed")
    .expect("configured");
    let tool = &tools[0];
    assert_eq!(tool.search_tool_id, Some(String::from("db-1")));
    assert_eq!(
        tool.litellm_params.api_base,
        Some(String::from("https://x"))
    );
    assert_eq!(
        tool.search_tool_info,
        Some(decision(r#"{"description": "d"}"#))
    );
    assert_eq!(
        tool.litellm_params.extra,
        json_map(r#"{"timeout": 30, "max_results": 5, "max_retries": 2}"#)
    );
}

#[tokio::test]
async fn an_environment_boolean_resolves_to_a_json_boolean() {
    let tools = parse(
        r#"{"search_tools": [{"search_tool_name": "s1", "litellm_params": {"search_provider": "p", "enabled": "os.environ/ENABLED"}}]}"#,
        &[("ENABLED", "true")],
    ).await
    .expect("parsed")
    .expect("configured");
    assert_eq!(
        tools[0].litellm_params.extra,
        json_map(r#"{"enabled": true}"#)
    );
}

#[tokio::test]
async fn a_missing_environment_name_resolves_to_null() {
    let tools = parse(
        r#"{"search_tools": [{"search_tool_name": "s1", "litellm_params": {"search_provider": "p", "missing": "os.environ/NOT_SET"}}]}"#,
        &[],
    ).await
    .expect("parsed")
    .expect("configured");
    assert_eq!(
        tools[0].litellm_params.extra,
        json_map(r#"{"missing": null}"#)
    );
}

#[test]
fn a_database_row_wins_over_a_same_named_config_tool_and_comes_after_the_rest() {
    let config = vec![config_tool("shared"), config_tool("config-only")];
    let database = vec![stored_tool(json!({
        "search_tool_name": "shared",
        "litellm_params": {"search_provider": "p"}
    }))];
    let merged = merge_search_tools(&config, &database);
    assert_eq!(merged.len(), 2);
    let names: Vec<&str> = merged
        .iter()
        .map(|tool| match tool {
            MergedSearchTool::Config(entry) => entry.search_tool_name.as_str(),
            MergedSearchTool::Database(entry) => entry.search_tool_name.as_str(),
        })
        .collect();
    assert_eq!(names, vec!["config-only", "shared"]);
    assert!(matches!(&merged[0], MergedSearchTool::Config(_)));
    assert!(matches!(&merged[1], MergedSearchTool::Database(_)));
}

#[test]
fn every_database_row_follows_the_config_tools() {
    let config = vec![config_tool("config-only")];
    let database = vec![
        stored_tool(
            json!({"search_tool_name": "db-one", "litellm_params": {"search_provider": "p"}}),
        ),
        stored_tool(
            json!({"search_tool_name": "db-two", "litellm_params": {"search_provider": "p"}}),
        ),
    ];
    let merged = merge_search_tools(&config, &database);
    assert_eq!(merged.len(), 3);
    assert!(matches!(&merged[0], MergedSearchTool::Config(_)));
    assert!(matches!(&merged[1], MergedSearchTool::Database(_)));
    assert!(matches!(&merged[2], MergedSearchTool::Database(_)));
}

#[test]
fn merging_nothing_yields_nothing() {
    assert!(merge_search_tools(&[], &[]).is_empty());
}

#[test]
fn every_database_value_type_becomes_the_decision_enum() {
    let source = r#"{
        "text": "value",
        "flag": true,
        "count": 3,
        "nothing": null,
        "list": ["a", false, null],
        "nested": {"inner": 1}
    }"#;
    let stored: StoredJson = serde_json::from_str(source).expect("a stored search tool value");
    let expected: Json = serde_json::from_str(source).expect("the value is decision JSON");
    assert_eq!(super::merge::stored_json(&stored), expected);
}

fn database_entries() -> Vec<SearchToolEntry> {
    let database = vec![stored_tool(json!({
        "search_tool_id": "row-1",
        "search_tool_name": "db",
        "litellm_params": {
            "search_provider": "tavily",
            "api_base": "https://db",
            "api_key": "sk-db",
            "timeout": 30.5,
            "max_retries": 2
        },
        "search_tool_info": {"description": "db tool"}
    }))];
    router_entries(merge_search_tools(&[], &database))
}

#[test]
fn a_database_entry_carries_its_connection_fields() {
    let entries = database_entries();
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.search_tool_id, Some(String::from("row-1")));
    assert_eq!(entry.search_tool_name, Some(String::from("db")));
    assert_eq!(
        entry.litellm_params.search_provider,
        Some(String::from("tavily"))
    );
    assert_eq!(
        entry.litellm_params.api_base,
        Some(String::from("https://db"))
    );
    assert_eq!(
        entry
            .litellm_params
            .api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some(String::from("sk-db"))
    );
}

#[test]
fn a_database_entry_carries_its_timeout_retries_and_info() {
    let entries = database_entries();
    let entry = &entries[0];
    assert_eq!(
        entry.litellm_params.extra,
        json_map(r#"{"timeout": 30.5, "max_retries": 2}"#)
    );
    assert_eq!(
        entry.search_tool_info,
        Some(decision(r#"{"description": "db tool"}"#))
    );
}

#[test]
fn a_config_entry_carries_its_secret_and_info() {
    let config = vec![ConfigSearchTool {
        search_tool_id: Some(String::from("cfg-1")),
        search_tool_name: String::from("cfg"),
        litellm_params: ConfigSearchToolParams {
            search_provider: String::from("tavily"),
            api_key: Some(SecretString::from("sk-cfg")),
            api_base: None,
            extra: json_map(r#"{"max_results": 5}"#),
        },
        search_tool_info: Some(decision(r#"{"description": "cfg tool"}"#)),
    }];
    let entries = router_entries(merge_search_tools(&config, &[]));
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.search_tool_id, Some(String::from("cfg-1")));
    assert_eq!(
        entry
            .litellm_params
            .api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some(String::from("sk-cfg"))
    );
    assert_eq!(
        entry.litellm_params.extra,
        json_map(r#"{"max_results": 5}"#)
    );
    assert_eq!(
        entry.search_tool_info,
        Some(decision(r#"{"description": "cfg tool"}"#))
    );
}

#[tokio::test]
async fn a_reload_merges_config_and_database_tools_into_the_router() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture.store.seed_search_tools(vec![stored_tool(json!({
        "search_tool_name": "db-tool",
        "litellm_params": {"search_provider": "tavily", "api_key": "sk-db"}
    }))]);
    fixture
        .set_snapshot(config_map(
            r#"{"search_tools": [{"search_tool_name": "config-tool", "litellm_params": {"search_provider": "tavily", "api_key": "os.environ/SEARCH_KEY"}}]}"#,
        ))
        .await;
    fixture
        .set_environment(environment(&[("SEARCH_KEY", "sk-config")]))
        .await;
    fixture.sync.reload_search_tools_from_db().await;
    assert_eq!(
        fixture.router_names(),
        vec![String::from("config-tool"), String::from("db-tool")]
    );
    let text = logs.contents();
    assert!(text.contains("Loading 2 search tool(s) into router (1 from config, 1 from database)"));
    assert!(text.contains("Successfully loaded 2 search tool(s) into router"));
}

#[tokio::test]
async fn a_load_without_a_router_logs_the_deferred_message() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture_without_router(&general_settings("{}"));
    fixture.store.seed_search_tools(vec![stored_tool(json!({
        "search_tool_name": "db-tool",
        "litellm_params": {"search_provider": "p"}
    }))]);
    fixture.sync.reload_search_tools_from_db().await;
    let text = logs.contents();
    assert!(
        text.contains(
            "Router not initialized yet, search tools will be added when router is created"
        )
    );
    assert!(!text.contains("Successfully loaded 1 search tool(s) into router"));
}

#[tokio::test]
async fn a_failing_row_read_stops_the_load() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture.store.fail("search_tools");
    fixture.sync.reload_search_tools_from_db().await;
    assert!(fixture.router_names().is_empty());
    let text = logs.contents();
    assert!(text.contains("_init_search_tools_in_db - search_tools failed"));
    assert!(!text.contains("Loading"));
}

#[tokio::test]
async fn an_unusable_config_list_stops_the_load() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture
        .set_snapshot(config_map(r#"{"search_tools": {"not": "a list"}}"#))
        .await;
    fixture.store.seed_search_tools(vec![stored_tool(json!({
        "search_tool_name": "db-tool",
        "litellm_params": {"search_provider": "p"}
    }))]);
    fixture.sync.reload_search_tools_from_db().await;
    assert!(fixture.router_names().is_empty());
    assert!(
        logs.contents()
            .contains("_init_search_tools_in_db - search_tools must be a list")
    );
}

#[tokio::test]
async fn an_empty_reload_clears_the_router() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    let router = fixture.router.as_ref().expect("router");
    router.replace(vec![SearchToolEntry {
        search_tool_id: None,
        search_tool_name: Some(String::from("stale")),
        litellm_params: SearchToolParams {
            search_provider: None,
            api_key: None,
            api_base: None,
            extra: JsonMap::new(),
        },
        search_tool_info: None,
    }]);
    fixture.sync.reload_search_tools_from_db().await;
    assert!(fixture.router_names().is_empty());
    assert!(
        logs.contents()
            .contains("Loading 0 search tool(s) into router (0 from config, 0 from database)")
    );
}
