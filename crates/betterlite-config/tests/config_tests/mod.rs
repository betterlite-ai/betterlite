#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "insta uses Into internally to normalize its snapshot name"
)]

use std::collections::BTreeMap;
use std::fs::{read, read_dir, read_to_string};
use std::path::PathBuf;
use std::str::from_utf8;

use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use rstest::rstest;

// one empty file per unsupported key, so tasks that add different keys delete different files
fn unsupported_files(snapshot: &str) -> Vec<String> {
    let mut names: Vec<String> = read_dir(format!("tests/fixtures/unsupported/{snapshot}"))
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

macro_rules! fixture_test {
    ($test:ident, $fixture:literal, $snapshot:literal) => {
        #[test]
        fn $test() {
            let path = format!("tests/fixtures/litellm/{}", $fixture);
            let source = read_to_string(path).unwrap();
            let result = ConfigLoader {
                lookup: BTreeMap::<String, String>::new(),
            }
            .load(&source);
            let unsupported = unsupported_files($snapshot);

            match result {
                Err(ConfigError::Unsupported { paths }) => assert_eq!(paths, unsupported),
                other => {
                    assert_eq!(unsupported, Vec::<String>::new());
                    insta::assert_debug_snapshot!($snapshot, other);
                }
            }
        }
    };
}

fixture_test!(
    adaptive_router_example,
    "adaptive_router_example.yaml",
    "adaptive_router_example_yaml"
);
fixture_test!(
    agentcore_websearch_config,
    "agentcore_websearch_config.yaml",
    "agentcore_websearch_config_yaml"
);
fixture_test!(aliases_config, "aliases_config.yaml", "aliases_config_yaml");
fixture_test!(azure_config, "azure_config.yaml", "azure_config_yaml");
fixture_test!(
    bing_grounding_websearch_config,
    "bing_grounding_websearch_config.yaml",
    "bing_grounding_websearch_config_yaml"
);
fixture_test!(
    code_interpreter_interception_config,
    "code_interpreter_interception_config.yaml",
    "code_interpreter_interception_config_yaml"
);
fixture_test!(
    disable_schema_update,
    "disable_schema_update.yaml",
    "disable_schema_update_yaml"
);
fixture_test!(
    enterprise_config,
    "enterprise_config.yaml",
    "enterprise_config_yaml"
);
fixture_test!(
    health_check_test_config,
    "_health_check_test_config.yaml",
    "_health_check_test_config_yaml"
);
fixture_test!(
    langfuse_config,
    "langfuse_config.yaml",
    "langfuse_config_yaml"
);
fixture_test!(load_balancer, "load_balancer.yaml", "load_balancer_yaml");
fixture_test!(
    multi_instance_simple_config,
    "multi_instance_simple_config.yaml",
    "multi_instance_simple_config_yaml"
);
fixture_test!(
    oai_misc_config,
    "oai_misc_config.yaml",
    "oai_misc_config_yaml"
);
fixture_test!(
    opentelemetry_config,
    "opentelemetry_config.yaml",
    "opentelemetry_config_yaml"
);
fixture_test!(
    otel_test_config,
    "otel_test_config.yaml",
    "otel_test_config_yaml"
);
fixture_test!(
    pass_through_config,
    "pass_through_config.yaml",
    "pass_through_config_yaml"
);
fixture_test!(
    reject_clientside_metadata_tags_config,
    "reject_clientside_metadata_tags_config.yaml",
    "reject_clientside_metadata_tags_config_yaml"
);
fixture_test!(simple_config, "simple_config.yaml", "simple_config_yaml");
fixture_test!(
    spend_tracking_config,
    "spend_tracking_config.yaml",
    "spend_tracking_config_yaml"
);
fixture_test!(
    store_model_db_config,
    "store_model_db_config.yaml",
    "store_model_db_config_yaml"
);
fixture_test!(
    pipeline_config,
    "test_pipeline_config.yaml",
    "test_pipeline_config_yaml"
);
fixture_test!(
    websearch_interception_config,
    "websearch_interception_config.yaml",
    "websearch_interception_config_yaml"
);

#[test]
fn tool_permission_example() {
    let lookup = BTreeMap::from([
        ("ANTHROPIC_API_KEY".to_owned(), "test-provider".to_owned()),
        ("LITELLM_MASTER_KEY".to_owned(), "test-master".to_owned()),
    ]);
    let config = ConfigLoader { lookup }
        .load(include_str!(
            "../fixtures/litellm/tool_permission_example.yaml"
        ))
        .unwrap();
    let settings = &config.sections.guardrail_params;
    assert!(settings.rejected.is_empty());
    assert_eq!(settings.guardrails.len(), 1);
    let params = &settings.guardrails[0].litellm_params;
    assert_eq!(params.guardrail, "tool_permission");
    let expected: OpaqueParams = serde_json::from_str(
        r#"{
            "rules": [
                {"id": "allow_bash", "tool_name": "Bash", "decision": "allow"},
                {"id": "allow_github_mcp", "tool_name": "mcp__github_*", "decision": "allow"},
                {"id": "allow_aws_documentation", "tool_name": "mcp__aws-documentation_*_documentation", "decision": "allow"},
                {"id": "deny_read_commands", "tool_name": "Read", "decision": "Deny"}
            ],
            "default_action": "deny",
            "on_disallowed_action": "block"
        }"#,
    )
    .unwrap();
    assert_eq!(params.base.extra.0, expected.0);
}

#[rstest]
fn replays_the_config_yaml_corpus(#[files("fuzz/corpus/config_yaml/*")] path: PathBuf) {
    let bytes = read(path).unwrap();
    let Ok(source) = from_utf8(&bytes) else {
        return;
    };
    drop(
        ConfigLoader {
            lookup: BTreeMap::<String, String>::new(),
        }
        .load(source),
    );
}
