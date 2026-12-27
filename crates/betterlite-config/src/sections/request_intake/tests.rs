#![cfg(test)]

mod loads_settings {
    use std::collections::BTreeMap;

    use crate::loader::{ConfigError, ConfigLoader};
    use crate::sections::request_intake::{ForwardingSettings, LoggingSettings, Settings};

    fn load(yaml: &str) -> Result<Settings, ConfigError> {
        ConfigLoader {
            lookup: BTreeMap::from([
                ("FLAG".to_owned(), "true".to_owned()),
                ("EMPTY".to_owned(), String::new()),
                ("KEY_HEADER".to_owned(), "x-custom-key".to_owned()),
                ("MAX_PARALLEL".to_owned(), "250".to_owned()),
            ]),
        }
        .load(yaml)
        .map(|config| config.sections.request_intake)
    }

    fn defaults() -> Settings {
        Settings::default()
    }

    fn assert_invalid_scalar(yaml: &str, expected_path: &str) {
        assert!(matches!(
            load(yaml),
            Err(ConfigError::InvalidScalar { path, .. }) if path == expected_path
        ));
    }

    fn assert_invalid_integer(yaml: &str, expected_path: &str) {
        assert!(matches!(
            load(yaml),
            Err(ConfigError::InvalidInteger { path, .. }) if path == expected_path
        ));
    }

    fn assert_yaml_error(yaml: &str) {
        assert!(
            matches!(load(yaml), Err(ConfigError::Yaml { .. })),
            "{yaml}"
        );
    }

    fn assert_environment_error(yaml: &str, expected_path: &str) {
        assert!(
            matches!(
                load(yaml),
                Err(ConfigError::Environment {
                    source: betterlite_env::EnvError::Bool { name }
                }) if name == expected_path
            ),
            "{yaml}"
        );
    }

    #[test]
    fn omitted_keys_take_defaults() {
        assert_eq!(load("{}").unwrap(), defaults());
        assert_eq!(load("general_settings: {}").unwrap(), defaults());
        assert_eq!(load("litellm_settings: {}").unwrap(), defaults());
        let nulls = "general_settings: {forward_llm_provider_auth_headers: null, litellm_key_header_name: null, global_max_parallel_requests: null, use_x_forwarded_for: null}\n\
litellm_settings: {forward_llm_provider_auth_headers: null, overwrite_user_with_key_hash: null, turn_off_message_logging: null}";
        assert_eq!(load(nulls).unwrap(), defaults());
    }

    #[test]
    fn every_key_overrides() {
        let yaml = concat!(
            "general_settings:\n",
            "  forward_llm_provider_auth_headers: true\n",
            "  litellm_key_header_name: x-custom-key\n",
            "  global_max_parallel_requests: 120\n",
            "  use_x_forwarded_for: true\n",
            "litellm_settings:\n",
            "  forward_llm_provider_auth_headers: true\n",
            "  overwrite_user_with_key_hash: true\n",
            "  turn_off_message_logging: true"
        );
        assert_eq!(
            load(yaml).unwrap(),
            Settings {
                forwarding: ForwardingSettings {
                    general: true,
                    module: true,
                },
                logging: LoggingSettings {
                    overwrite_user_with_key_hash: true,
                    turn_off_message_logging: true,
                },
                litellm_key_header_name: Some("x-custom-key".to_owned()),
                global_max_parallel_requests: Some(120),
                use_x_forwarded_for: true,
            }
        );
    }

    #[test]
    fn explicit_false_stays_false() {
        let yaml = "general_settings: {forward_llm_provider_auth_headers: false, use_x_forwarded_for: false}\n\
litellm_settings: {forward_llm_provider_auth_headers: false, overwrite_user_with_key_hash: false, turn_off_message_logging: false}";
        assert_eq!(load(yaml).unwrap(), defaults());
    }

    #[test]
    fn environment_references_are_resolved() {
        let yaml = concat!(
            "general_settings:\n",
            "  forward_llm_provider_auth_headers: os.environ/FLAG\n",
            "  litellm_key_header_name: os.environ/KEY_HEADER\n",
            "  global_max_parallel_requests: os.environ/MAX_PARALLEL\n",
            "  use_x_forwarded_for: true\n",
            "litellm_settings:\n",
            "  forward_llm_provider_auth_headers: os.environ/EMPTY\n",
            "  overwrite_user_with_key_hash: os.environ/FLAG\n",
            "  turn_off_message_logging: os.environ/FLAG"
        );
        assert_eq!(
            load(yaml).unwrap(),
            Settings {
                forwarding: ForwardingSettings {
                    general: true,
                    module: false,
                },
                logging: LoggingSettings {
                    overwrite_user_with_key_hash: true,
                    turn_off_message_logging: true,
                },
                litellm_key_header_name: Some("x-custom-key".to_owned()),
                global_max_parallel_requests: Some(250),
                use_x_forwarded_for: true,
            }
        );
    }

    #[test]
    fn invalid_values_report_named_diagnostics() {
        assert_invalid_scalar(
            "general_settings: {forward_llm_provider_auth_headers: 1}",
            "general_settings.forward_llm_provider_auth_headers",
        );
        assert_invalid_scalar(
            "litellm_settings: {overwrite_user_with_key_hash: []}",
            "litellm_settings.overwrite_user_with_key_hash",
        );
        assert_yaml_error("general_settings: {litellm_key_header_name: {nested: value}}");
        assert_environment_error(
            "general_settings: {use_x_forwarded_for: \"true\"}",
            "general_settings.use_x_forwarded_for",
        );
        assert_yaml_error("litellm_settings: {turn_off_message_logging: {nested: value}}");
        assert_invalid_integer(
            "general_settings: {global_max_parallel_requests: many}",
            "general_settings.global_max_parallel_requests",
        );
        assert_invalid_scalar(
            "general_settings: {global_max_parallel_requests: true}",
            "general_settings.global_max_parallel_requests",
        );
    }

    #[test]
    fn accepted_keys_are_not_unsupported() {
        let yaml = concat!(
            "general_settings:\n",
            "  forward_llm_provider_auth_headers: true\n",
            "  litellm_key_header_name: x-key\n",
            "  global_max_parallel_requests: 3\n",
            "  use_x_forwarded_for: true\n",
            "litellm_settings:\n",
            "  forward_llm_provider_auth_headers: true\n",
            "  overwrite_user_with_key_hash: true\n",
            "  turn_off_message_logging: true\n",
            "  request_intake_unknown_key: 1"
        );
        match load(yaml) {
            Err(ConfigError::Unsupported { paths }) => {
                assert_eq!(paths, vec!["litellm_settings.request_intake_unknown_key"]);
            }
            other => panic!("expected only the unknown key to be rejected: {other:?}"),
        }
    }
}

mod stored_flag {
    use std::collections::BTreeMap;

    use rstest::rstest;

    use crate::loader::ConfigError;
    use crate::sections::request_intake::parse_turn_off_message_logging;
    use crate::sections::settings::JsonValue;

    fn lookup() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("FLAG".to_owned(), "true".to_owned()),
            ("EMPTY".to_owned(), String::new()),
        ])
    }

    #[rstest]
    #[case::literal_true("true", true)]
    #[case::literal_false("false", false)]
    #[case::environment_reference(r#""os.environ/FLAG""#, true)]
    #[case::empty_environment(r#""os.environ/EMPTY""#, false)]
    #[case::null_reads_as_unset("null", false)]
    fn a_stored_flag_reads_like_the_config_flag(#[case] stored: &str, #[case] expected: bool) {
        let value: JsonValue = serde_json::from_str(stored).unwrap();
        assert_eq!(
            parse_turn_off_message_logging(&value, &lookup()).unwrap(),
            expected
        );
    }

    #[rstest]
    #[case::number("1")]
    #[case::object(r#"{"nested": "value"}"#)]
    fn a_stored_value_of_another_type_names_the_setting(#[case] stored: &str) {
        let value: JsonValue = serde_json::from_str(stored).unwrap();
        let error = parse_turn_off_message_logging(&value, &lookup()).unwrap_err();
        assert!(matches!(
            error,
            ConfigError::InvalidScalar { path, .. } if path == "litellm_settings.turn_off_message_logging"
        ));
    }

    #[test]
    fn a_stored_plain_string_is_not_a_flag() {
        let value: JsonValue = serde_json::from_str(r#""yes""#).unwrap();
        let error = parse_turn_off_message_logging(&value, &lookup()).unwrap_err();
        assert!(matches!(error, ConfigError::Environment { .. }));
    }
}
