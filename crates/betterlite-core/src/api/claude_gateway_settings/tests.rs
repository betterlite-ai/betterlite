#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::claude_gateway_policy::ManagedSettings;
use betterlite_models::decisions::Json;
use rstest::rstest;

use super::{
    ClaudeGatewaySettingsInput, ClaudeGatewaySettingsResult, ManagedSettingsRecord, checksum_text,
};

const PRESENT_CHECKSUM: &str =
    "sha256:97209060d6c0690a968faecaca9cd0bdaae0799518bed635288eaba212b18cd1";
const PRESENT_ETAG: &str =
    "\"sha256:97209060d6c0690a968faecaca9cd0bdaae0799518bed635288eaba212b18cd1\"";
const PRESENT_BODY: &str = r#"{"uuid":"sha256:97209060d6c0690a968faecaca9cd0bdaae0799518bed635288eaba212b18cd1","checksum":"sha256:97209060d6c0690a968faecaca9cd0bdaae0799518bed635288eaba212b18cd1","settings":{"permissions":{"deny":["Bash"]},"env":{"CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC":"1"}}}"#;
const EMPTY_CHECKSUM: &str =
    "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";
const UNICODE_CHECKSUM: &str =
    "sha256:ceb85efaeb506c3113947833ae17e1d4f86c5d30c77d92b28d432969a622ef33";

const PRESENT_YAML: &str = "general_settings:
  claude_code_gateway_managed_settings:
    permissions:
      deny:
        - Bash
    env:
      CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1'
";
const EMPTY_YAML: &str = "general_settings:
  claude_code_gateway_managed_settings: {}
";
// serde-saphyr reads a plain y key as a YAML 1.1 boolean, so the quoted key stays a string.
const NESTED_YAML: &str = "general_settings:
  claude_code_gateway_managed_settings:
    b:
      - 1
      - true
      - null
    a:
      z: x
      \"y\": 2
      f: 1.5
";

fn settings_from_yaml(yaml: &str) -> ManagedSettings {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .expect("the test config");
    config
        .sections
        .claude_gateway_policy
        .managed_settings
        .expect("the managed settings")
}

fn unicode_settings() -> ManagedSettings {
    let mut settings = ManagedSettings::new();
    settings.insert("z".to_owned(), Json::Text("\u{7f}".to_owned()));
    settings.insert("\u{e9}".to_owned(), Json::Text("\u{e9}".to_owned()));
    settings.insert("\u{1f642}".to_owned(), Json::Text("\u{1f642}".to_owned()));
    settings.insert("ctrl".to_owned(), Json::Text("\u{1}".to_owned()));
    settings
}

#[rstest]
#[case::present(PRESENT_YAML, PRESENT_CHECKSUM)]
#[case::empty(EMPTY_YAML, EMPTY_CHECKSUM)]
#[case::sorted_at_every_depth(
    NESTED_YAML,
    "sha256:6e48347a0e7feb4b6283e9f54e06a75186558e7f69173ee2886b9151cc92ab69"
)]
fn checksum_renders_python_json_dumps(#[case] yaml: &str, #[case] expected: &str) {
    assert_eq!(checksum_text(&settings_from_yaml(yaml)), expected);
}

#[test]
fn checksum_escapes_ascii_like_python() {
    assert_eq!(checksum_text(&unicode_settings()), UNICODE_CHECKSUM);
}

#[test]
fn record_body_keeps_configured_order_and_raw_utf8() {
    let present = ManagedSettingsRecord {
        uuid: PRESENT_CHECKSUM.to_owned(),
        checksum: PRESENT_CHECKSUM.to_owned(),
        settings: settings_from_yaml(PRESENT_YAML),
    };
    assert_eq!(present.json_text(), PRESENT_BODY);
    let unicode = ManagedSettingsRecord {
        uuid: "u".to_owned(),
        checksum: "u".to_owned(),
        settings: unicode_settings(),
    };
    assert_eq!(
        unicode.json_text(),
        "{\"uuid\":\"u\",\"checksum\":\"u\",\"settings\":{\"z\":\"\u{7f}\",\"\u{e9}\":\"\u{e9}\",\"\u{1f642}\":\"\u{1f642}\",\"ctrl\":\"\\u0001\"}}"
    );
}

#[test]
fn record_body_escapes_like_python_without_ascii_escapes() {
    let mut settings = ManagedSettings::new();
    settings.insert(
        "escape".to_owned(),
        Json::Text("\"\\\n\r\t\u{8}\u{c}\u{1}\u{1f}\u{7f}\u{e9} and space".to_owned()),
    );
    let record = ManagedSettingsRecord {
        uuid: "u".to_owned(),
        checksum: "u".to_owned(),
        settings,
    };
    let expected = format!(
        "{{\"uuid\":\"u\",\"checksum\":\"u\",\"settings\":{{\"escape\":\"{}\"}}}}",
        "\\\"\\\\\\n\\r\\t\\b\\f\\u0001\\u001f\u{7f}\u{e9} and space"
    );
    assert_eq!(record.json_text(), expected);
}

#[rstest]
#[case::no_header(None, false)]
#[case::matching(Some(PRESENT_ETAG), true)]
#[case::unquoted_checksum(Some(PRESENT_CHECKSUM), false)]
#[case::different(Some("\"sha256:0000\""), false)]
fn if_none_match_compares_the_quoted_etag(
    #[case] header: Option<&str>,
    #[case] not_modified: bool,
) {
    let settings = settings_from_yaml(PRESENT_YAML);
    let result = ClaudeGatewaySettingsInput {
        managed_settings: Some(&settings),
        if_none_match: header,
    }
    .run();
    match result {
        ClaudeGatewaySettingsResult::NotModified { etag } => {
            assert!(not_modified);
            assert_eq!(etag, PRESENT_ETAG);
        }
        ClaudeGatewaySettingsResult::Configured { body, etag } => {
            assert!(!not_modified);
            assert_eq!(etag, PRESENT_ETAG);
            assert_eq!(body, PRESENT_BODY);
        }
        ClaudeGatewaySettingsResult::NotConfigured => panic!("the settings are configured"),
    }
}

#[test]
fn absent_settings_answer_not_configured() {
    let result = ClaudeGatewaySettingsInput {
        managed_settings: None,
        if_none_match: Some(PRESENT_ETAG),
    }
    .run();
    assert!(matches!(result, ClaudeGatewaySettingsResult::NotConfigured));
}

#[test]
fn empty_settings_render_an_empty_object() {
    let settings = settings_from_yaml(EMPTY_YAML);
    let result = ClaudeGatewaySettingsInput {
        managed_settings: Some(&settings),
        if_none_match: None,
    }
    .run();
    let ClaudeGatewaySettingsResult::Configured { body, etag } = result else {
        panic!("the empty mapping is still configured");
    };
    assert_eq!(etag, format!("\"{EMPTY_CHECKSUM}\""));
    assert_eq!(
        body,
        format!(
            "{{\"uuid\":\"{EMPTY_CHECKSUM}\",\"checksum\":\"{EMPTY_CHECKSUM}\",\"settings\":{{}}}}"
        )
    );
}
