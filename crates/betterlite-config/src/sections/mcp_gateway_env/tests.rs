#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_env::EnvError;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use rstest::rstest;

use super::{
    INCLUDE_CLIENT_ID_VARIABLE, SERVER_DESCRIPTION_VARIABLE, SERVER_NAME_VARIABLE,
    SHORT_PREFIX_VARIABLE, Settings,
};
use crate::loader::{ConfigError, ConfigLoader};

fn load(environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    Ok(ConfigLoader { lookup }.load("{}")?.sections.mcp_gateway_env)
}

#[test]
fn unset_values_take_litellm_defaults() {
    let settings = load(&[]).unwrap();
    assert_eq!(settings.server_name, "litellm-mcp-server");
    assert_eq!(settings.server_description, "MCP Server for LiteLLM");
    assert!(!settings.short_tool_prefix);
    assert!(!settings.include_client_id);
    assert_eq!(settings, Settings::default());
}

#[test]
fn set_values_are_read_as_given() {
    let settings = load(&[
        (SERVER_NAME_VARIABLE, "corp-mcp"),
        (SERVER_DESCRIPTION_VARIABLE, "Corp tools"),
        (SHORT_PREFIX_VARIABLE, "true"),
        (INCLUDE_CLIENT_ID_VARIABLE, "true"),
    ])
    .unwrap();
    assert_eq!(settings.server_name, "corp-mcp");
    assert_eq!(settings.server_description, "Corp tools");
    assert!(settings.short_tool_prefix);
    assert!(settings.include_client_id);
}

#[test]
fn empty_values_count_as_unset() {
    let settings = load(&[
        (SERVER_NAME_VARIABLE, ""),
        (SERVER_DESCRIPTION_VARIABLE, ""),
        (SHORT_PREFIX_VARIABLE, ""),
        (INCLUDE_CLIENT_ID_VARIABLE, ""),
    ])
    .unwrap();
    assert_eq!(settings, Settings::default());
}

#[rstest]
#[case::short_one(SHORT_PREFIX_VARIABLE, "1")]
#[case::short_upper(SHORT_PREFIX_VARIABLE, "TRUE")]
#[case::short_padded(SHORT_PREFIX_VARIABLE, " yes ")]
#[case::short_on(SHORT_PREFIX_VARIABLE, "On")]
#[case::include_lower(INCLUDE_CLIENT_ID_VARIABLE, "true")]
#[case::include_mixed(INCLUDE_CLIENT_ID_VARIABLE, "True")]
fn flags_read_true_spellings(#[case] name: &str, #[case] value: &str) {
    let settings = load(&[(name, value)]).unwrap();
    assert_eq!(settings.short_tool_prefix, name == SHORT_PREFIX_VARIABLE);
    assert_eq!(
        settings.include_client_id,
        name == INCLUDE_CLIENT_ID_VARIABLE
    );
}

#[rstest]
#[case::short_zero(SHORT_PREFIX_VARIABLE, "0")]
#[case::short_off(SHORT_PREFIX_VARIABLE, "off")]
#[case::include_false(INCLUDE_CLIENT_ID_VARIABLE, "false")]
#[case::include_no(INCLUDE_CLIENT_ID_VARIABLE, "no")]
fn flags_read_false_spellings(#[case] name: &str, #[case] value: &str) {
    let settings = load(&[(name, value)]).unwrap();
    assert_eq!(settings, Settings::default());
}

#[rstest]
#[case::short_word(SHORT_PREFIX_VARIABLE, "enabled")]
#[case::include_word(INCLUDE_CLIENT_ID_VARIABLE, "maybe")]
fn a_flag_outside_the_bool_spellings_names_its_variable(#[case] name: &str, #[case] value: &str) {
    let error = load(&[(name, value)]).unwrap_err();
    assert!(
        matches!(
            &error,
            ConfigError::Environment { source: EnvError::Bool { name: failed } } if failed == name
        ),
        "{error}"
    );
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/mcp_gateway_env*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let lookup = BTreeMap::from([(SERVER_NAME_VARIABLE.to_owned(), "corp-mcp".to_owned())]);
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every corpus seed loads");
    assert_eq!(config.sections.mcp_gateway_env.server_name, "corp-mcp");
}

#[test]
fn the_two_flags_and_identity_fields_load_independently() {
    let settings = load(&[
        ("LITELLM_MCP_SERVER_NAME", ""),
        ("LITELLM_MCP_SERVER_DESCRIPTION", "Read only"),
        ("LITELLM_USE_SHORT_MCP_TOOL_PREFIX", "false"),
        ("GENERIC_INCLUDE_CLIENT_ID", "true"),
    ])
    .unwrap();
    assert_eq!(settings.server_name, "litellm-mcp-server");
    assert_eq!(settings.server_description, "Read only");
    assert!(!settings.short_tool_prefix);
    assert!(settings.include_client_id);
}

#[test]
fn server_settings_stay_in_the_document_without_admitting_unknown_root_keys() {
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    let source = "mcp_servers:\n  docs:\n    static_headers: {X-Region: west}\n    auth_type: oauth2_id_jag\n";
    let config = loader.load(source).unwrap();
    assert!(config.document.values.contains_key("mcp_servers"));
    let error = loader
        .load(&format!("{source}mcp_serverz: {{}}\n"))
        .unwrap_err();
    assert!(matches!(error, ConfigError::Unsupported { paths } if paths == ["mcp_serverz"]));
}

#[test]
fn servers_must_be_named_in_a_mapping() {
    let lookup = BTreeMap::new();
    let error = ConfigLoader { lookup }
        .load("mcp_servers: [docs]")
        .unwrap_err();
    assert!(matches!(error, ConfigError::Yaml { .. }));
}

#[test]
fn aliases_survive_loading_for_the_registry() {
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    let source = "litellm_settings:\n  mcp_aliases: {gh: github, wiki: docs}\n";
    let config = loader.load(source).unwrap();
    let Some(ConfigValue::Object(settings)) = config.document.values.get("litellm_settings") else {
        panic!("missing litellm_settings");
    };
    let Some(ConfigValue::Object(aliases)) = settings.get("mcp_aliases") else {
        panic!("missing mcp_aliases");
    };
    assert_eq!(
        aliases.get("gh"),
        Some(&ConfigValue::Text("github".to_owned()))
    );
    assert_eq!(
        aliases.get("wiki"),
        Some(&ConfigValue::Text("docs".to_owned()))
    );
    let error = loader
        .load(&format!("{source}  mcp_alias: {{}}"))
        .unwrap_err();
    assert!(
        matches!(error, ConfigError::Unsupported { paths } if paths == ["litellm_settings.mcp_alias"])
    );
}

#[test]
fn aliases_require_a_mapping() {
    let lookup = BTreeMap::new();
    let error = ConfigLoader { lookup }
        .load("litellm_settings:\n  mcp_aliases: [github]")
        .unwrap_err();
    assert!(matches!(error, ConfigError::Yaml { .. }));
}
