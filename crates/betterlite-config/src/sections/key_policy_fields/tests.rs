#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};

use super::{
    ALIAS_PATTERN_PATH, AliasRule, CONFIGURED_ALIAS_MESSAGE, GENERATE_HOOK_PATH, POLICY_HOOK_PATH,
    Settings, UPDATE_HOOK_PATH, VALIDATION_PATH,
};

fn lookup() -> BTreeMap<String, String> {
    BTreeMap::new()
}

fn settings(source: &str) -> Settings {
    ConfigLoader { lookup: lookup() }
        .load(source)
        .expect("the key policy settings load")
        .sections
        .key_policy_fields
}

#[test]
fn alias_defaults() {
    let loaded = settings("model_list: []\n");
    assert!(!loaded.alias_format_validation);
    assert!(loaded.alias_pattern.is_none());
    assert!(loaded.alias_rule().is_none());
}

#[test]
fn configured_pattern_overrides_toggle() {
    let loaded = settings(
        "litellm_settings:\n  enable_key_alias_format_validation: true\n  key_alias_pattern: 'key[+]v[0-9]'\n",
    );
    assert!(loaded.alias_format_validation);
    let Some(rule) = loaded.alias_rule() else {
        panic!("a configured pattern is a rule of its own");
    };
    assert!(matches!(&rule, AliasRule::Configured(_)));
    // the built-in rule rejects a plus, so accepting this alias proves the configured pattern ran
    assert!(rule.accepts("key+v1"));
    assert!(!rule.accepts("key-v1"));
    assert_eq!(
        rule.message(),
        format!("{CONFIGURED_ALIAS_MESSAGE}key[+]v[0-9]")
    );
}

// the toggle without a pattern installs the built-in character rule
#[test]
fn toggle_alone_installs_builtin() {
    let loaded = settings("litellm_settings:\n  enable_key_alias_format_validation: true\n");
    let Some(rule) = loaded.alias_rule() else {
        panic!("the toggle alone installs the built-in rule");
    };
    assert!(matches!(&rule, AliasRule::Builtin));
    assert!(rule.accepts("a_b"));
    assert!(!rule.accepts("a!b"));
    assert!(!rule.accepts("-ab"));
    assert!(!rule.accepts("ab-"));
    assert!(rule.accepts(&"a".repeat(255)));
    assert!(!rule.accepts(&"a".repeat(256)));
}

#[test]
fn empty_pattern_is_configured() {
    let loaded = settings(
        "litellm_settings:\n  enable_key_alias_format_validation: true\n  key_alias_pattern: \"\"\n",
    );
    let Some(rule) = loaded.alias_rule() else {
        panic!("an empty pattern is still a configured pattern");
    };
    assert!(matches!(&rule, AliasRule::Configured(_)));
    assert!(rule.accepts(""));
    assert!(!rule.accepts("sk-alias"));
    assert!(rule.message().ends_with("key_alias_pattern: "));
}

#[test]
fn nonstring_pattern_rejected() {
    let loaded =
        ConfigLoader { lookup: lookup() }.load("litellm_settings:\n  key_alias_pattern: 42\n");
    let error = match loaded {
        Ok(_config) => panic!("a numeric pattern must not load"),
        Err(error) => error,
    };
    match error {
        ConfigError::InvalidScalar { path, .. } => assert_eq!(path, ALIAS_PATTERN_PATH),
        other @ (ConfigError::CustomDimensions(_)
        | ConfigError::Environment { .. }
        | ConfigError::Yaml { .. }
        | ConfigError::Unsupported { .. }
        | ConfigError::MissingEnvironment { .. }
        | ConfigError::InvalidFloat { .. }
        | ConfigError::InvalidInteger { .. }
        | ConfigError::LoadThread { .. }) => {
            panic!("expected an invalid scalar, got: {other}")
        }
    }
}

#[test]
fn pattern_from_environment() {
    let loaded = ConfigLoader {
        lookup: BTreeMap::from([("KEY_ALIAS_PATTERN".to_owned(), "key[+]v[0-9]".to_owned())]),
    }
    .load("litellm_settings:\n  key_alias_pattern: os.environ/KEY_ALIAS_PATTERN\n")
    .expect("the env pattern loads")
    .sections
    .key_policy_fields;
    let Some(rule) = loaded.alias_rule() else {
        panic!("the resolved pattern is the rule");
    };
    // the built-in rule rejects a plus, so accepting this alias proves the resolved pattern ran
    assert!(rule.accepts("key+v1"));
    assert!(!rule.accepts("key-v1"));
    assert_eq!(
        rule.message(),
        format!("{CONFIGURED_ALIAS_MESSAGE}key[+]v[0-9]")
    );
    let missing = ConfigLoader { lookup: lookup() }
        .load("litellm_settings:\n  key_alias_pattern: os.environ/KEY_ALIAS_PATTERN\n");
    match missing {
        Ok(_config) => panic!("a missing variable must not load"),
        Err(ConfigError::MissingEnvironment { variable, path }) => {
            assert_eq!(variable, "KEY_ALIAS_PATTERN");
            assert_eq!(path, ALIAS_PATTERN_PATH);
        }
        Err(other) => panic!("expected a missing environment, got: {other}"),
    }
}

#[test]
fn validation_from_environment() {
    let source =
        "litellm_settings:\n  enable_key_alias_format_validation: os.environ/ALIAS_VALIDATION\n";
    // the shared bool parser trims the text and reads yes
    let enabled = ConfigLoader {
        lookup: BTreeMap::from([("ALIAS_VALIDATION".to_owned(), " YES ".to_owned())]),
    }
    .load(source)
    .expect("the env toggle loads");
    assert!(enabled.sections.key_policy_fields.alias_format_validation);
    // an empty variable counts as unset and takes the default
    let empty = ConfigLoader {
        lookup: BTreeMap::from([("ALIAS_VALIDATION".to_owned(), String::new())]),
    }
    .load(source)
    .expect("an empty env counts as unset");
    assert!(!empty.sections.key_policy_fields.alias_format_validation);
    let malformed = ConfigLoader {
        lookup: BTreeMap::from([("ALIAS_VALIDATION".to_owned(), "maybe".to_owned())]),
    }
    .load(source);
    assert!(matches!(malformed, Err(ConfigError::Environment { .. })));
    let missing = ConfigLoader { lookup: lookup() }.load(source);
    match missing {
        Ok(_config) => panic!("a missing variable must not load"),
        Err(ConfigError::MissingEnvironment { variable, path }) => {
            assert_eq!(variable, "ALIAS_VALIDATION");
            assert_eq!(path, VALIDATION_PATH);
        }
        Err(other) => panic!("expected a missing environment, got: {other}"),
    }
    // literal text where a bool is declared is still an error that names the field
    let literal = ConfigLoader { lookup: lookup() }
        .load("litellm_settings:\n  enable_key_alias_format_validation: 'true'\n");
    assert!(matches!(
        literal,
        Err(ConfigError::InvalidScalar { path, .. }) if path == VALIDATION_PATH
    ));
}

// "x)|(.*" only fails the bare compile; the anchored wrapper alone would accept it as a match-all
#[rstest]
#[case::unbalanced_paren("(")]
#[case::wrapper_alternation("x)|(.*")]
fn invalid_regex_rejected(#[case] source: &str) {
    let document = format!("litellm_settings:\n  key_alias_pattern: '{source}'\n");
    let loaded = ConfigLoader { lookup: lookup() }.load(&document);
    let error = match loaded {
        Ok(_config) => panic!("{source} must not load"),
        Err(error) => error,
    };
    match error {
        ConfigError::InvalidScalar { path, .. } => assert_eq!(path, ALIAS_PATTERN_PATH),
        other @ (ConfigError::CustomDimensions(_)
        | ConfigError::Environment { .. }
        | ConfigError::Yaml { .. }
        | ConfigError::Unsupported { .. }
        | ConfigError::MissingEnvironment { .. }
        | ConfigError::InvalidFloat { .. }
        | ConfigError::InvalidInteger { .. }
        | ConfigError::LoadThread { .. }) => {
            panic!("expected an invalid scalar, got: {other}")
        }
    }
}

#[test]
fn stored_rotation_alias() {
    let default = ConfigLoader { lookup: lookup() }
        .load("model_list: []\n")
        .expect("the default config loads");
    assert!(!default.sections.key_management_settings.store_virtual_keys);
    let configured = ConfigLoader {
        lookup: BTreeMap::from([("STORE_VIRTUAL_KEYS".to_owned(), "true".to_owned())]),
    }
    .load(
        "general_settings:\n  key_management_settings:\n    store_virtual_keys: os.environ/STORE_VIRTUAL_KEYS\n",
    )
    .expect("the stored-key config loads");
    assert!(
        configured
            .sections
            .key_management_settings
            .store_virtual_keys
    );
    let misplaced = ConfigLoader { lookup: lookup() }
        .load("litellm_settings:\n  key_management_settings:\n    store_virtual_keys: true\n");
    match misplaced {
        Ok(_config) => panic!("the setting belongs under general_settings"),
        Err(ConfigError::Unsupported { paths }) => assert_eq!(
            paths,
            ["litellm_settings.key_management_settings".to_owned()]
        ),
        Err(other) => panic!("expected an unsupported key, got: {other}"),
    }
}

fn load_with(source: &str, lookup: BTreeMap<String, String>) -> Result<Settings, ConfigError> {
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.key_policy_fields)
}

fn assert_invalid_hook(result: Result<Settings, ConfigError>, expected: &str) {
    let error = match result {
        Ok(_config) => panic!("{expected} must not load"),
        Err(error) => error,
    };
    match error {
        ConfigError::InvalidScalar { path, .. } => assert_eq!(path, expected),
        other @ (ConfigError::CustomDimensions(_)
        | ConfigError::Environment { .. }
        | ConfigError::Yaml { .. }
        | ConfigError::Unsupported { .. }
        | ConfigError::MissingEnvironment { .. }
        | ConfigError::InvalidFloat { .. }
        | ConfigError::InvalidInteger { .. }
        | ConfigError::LoadThread { .. }) => {
            panic!("expected an invalid scalar, got: {other}")
        }
    }
}

#[test]
fn hook_defaults() {
    let loaded = settings("model_list: []\n");
    assert!(loaded.update_hook.is_none());
    assert!(loaded.policy_hook.is_none());
    assert!(loaded.generate_hook.is_none());
}

#[test]
fn generate_hook_absent_is_none() {
    let loaded = settings("model_list: []\n");
    assert!(loaded.generate_hook.is_none());
}

#[test]
fn generate_hook_loads_as_text() {
    let loaded = settings("general_settings:\n  custom_key_generate: hooks.on_generate\n");
    assert_eq!(loaded.generate_hook.as_deref(), Some("hooks.on_generate"));
}

#[test]
fn generate_hook_resolves_environment() {
    let loaded = load_with(
        "general_settings:\n  custom_key_generate: os.environ/KEY_GENERATE_HOOK\n",
        BTreeMap::from([(
            "KEY_GENERATE_HOOK".to_owned(),
            "hooks.env_generate".to_owned(),
        )]),
    )
    .expect("the env-backed generate hook loads");
    assert_eq!(loaded.generate_hook.as_deref(), Some("hooks.env_generate"));
}

#[test]
fn null_hooks_are_absent() {
    let loaded = settings(
        "general_settings:\n  custom_key_update: null\n  custom_key_policy: null\n  custom_key_generate: null\n",
    );
    assert!(loaded.update_hook.is_none());
    assert!(loaded.policy_hook.is_none());
    assert!(loaded.generate_hook.is_none());
}

#[test]
fn configured_hooks() {
    let loaded = settings(
        "general_settings:\n  custom_key_update: hooks.on_update\n  custom_key_policy: hooks.on_policy\n  custom_key_generate: hooks.on_generate\n",
    );
    assert_eq!(loaded.update_hook.as_deref(), Some("hooks.on_update"));
    assert_eq!(loaded.policy_hook.as_deref(), Some("hooks.on_policy"));
    assert_eq!(loaded.generate_hook.as_deref(), Some("hooks.on_generate"));
}

#[test]
fn hooks_are_independent() {
    let loaded = settings("general_settings:\n  custom_key_update: hooks.on_update\n");
    assert_eq!(loaded.update_hook.as_deref(), Some("hooks.on_update"));
    assert!(loaded.policy_hook.is_none());
    assert!(loaded.generate_hook.is_none());
    let policy = settings("general_settings:\n  custom_key_policy: hooks.on_policy\n");
    assert!(policy.update_hook.is_none());
    assert_eq!(policy.policy_hook.as_deref(), Some("hooks.on_policy"));
    assert!(policy.generate_hook.is_none());
    let generate = settings("general_settings:\n  custom_key_generate: hooks.on_generate\n");
    assert!(generate.update_hook.is_none());
    assert!(generate.policy_hook.is_none());
    assert_eq!(generate.generate_hook.as_deref(), Some("hooks.on_generate"));
}

#[test]
fn hooks_from_environment() {
    let loaded = load_with(
        "general_settings:\n  custom_key_update: os.environ/KEY_UPDATE_HOOK\n  custom_key_policy: os.environ/KEY_POLICY_HOOK\n  custom_key_generate: os.environ/KEY_GENERATE_HOOK\n",
        BTreeMap::from([
            ("KEY_UPDATE_HOOK".to_owned(), "hooks.env_update".to_owned()),
            ("KEY_POLICY_HOOK".to_owned(), "hooks.env_policy".to_owned()),
            (
                "KEY_GENERATE_HOOK".to_owned(),
                "hooks.env_generate".to_owned(),
            ),
        ]),
    )
    .expect("the env-backed hooks load");
    assert_eq!(loaded.update_hook.as_deref(), Some("hooks.env_update"));
    assert_eq!(loaded.policy_hook.as_deref(), Some("hooks.env_policy"));
    assert_eq!(loaded.generate_hook.as_deref(), Some("hooks.env_generate"));
}

#[test]
fn empty_environment_hook_is_unset() {
    let loaded = load_with(
        "general_settings:\n  custom_key_update: os.environ/KEY_UPDATE_HOOK\n",
        BTreeMap::from([("KEY_UPDATE_HOOK".to_owned(), String::new())]),
    )
    .expect("an empty env hook counts as unset");
    assert!(loaded.update_hook.is_none());
    let generated = load_with(
        "general_settings:\n  custom_key_generate: os.environ/KEY_GENERATE_HOOK\n",
        BTreeMap::from([("KEY_GENERATE_HOOK".to_owned(), String::new())]),
    )
    .expect("an empty env generate hook counts as unset");
    assert!(generated.generate_hook.is_none());
}

#[rstest]
#[case::update("general_settings:\n  custom_key_update: ''\n", UPDATE_HOOK_PATH)]
#[case::policy("general_settings:\n  custom_key_policy: ''\n", POLICY_HOOK_PATH)]
#[case::generate("general_settings:\n  custom_key_generate: ''\n", GENERATE_HOOK_PATH)]
fn empty_literal_hook_rejected(#[case] source: &str, #[case] path: &str) {
    assert_invalid_hook(load_with(source, lookup()), path);
}

#[rstest]
#[case::update(
    "general_settings:\n  custom_key_update: os.environ/KEY_UPDATE_HOOK\n",
    UPDATE_HOOK_PATH,
    "KEY_UPDATE_HOOK"
)]
#[case::policy(
    "general_settings:\n  custom_key_policy: os.environ/KEY_POLICY_HOOK\n",
    POLICY_HOOK_PATH,
    "KEY_POLICY_HOOK"
)]
#[case::generate(
    "general_settings:\n  custom_key_generate: os.environ/KEY_GENERATE_HOOK\n",
    GENERATE_HOOK_PATH,
    "KEY_GENERATE_HOOK"
)]
fn missing_hook_environment(#[case] source: &str, #[case] path: &str, #[case] variable: &str) {
    match load_with(source, lookup()) {
        Ok(_config) => panic!("a missing variable must not load"),
        Err(ConfigError::MissingEnvironment {
            variable: named,
            path: named_path,
        }) => assert_eq!((named.as_str(), named_path.as_str()), (variable, path)),
        Err(other) => panic!("expected a missing environment, got: {other}"),
    }
}

#[rstest]
#[case::boolean("custom_key_policy", "true", POLICY_HOOK_PATH)]
#[case::number("custom_key_policy", "42", POLICY_HOOK_PATH)]
#[case::list("custom_key_policy", "[hooks.on_policy]", POLICY_HOOK_PATH)]
#[case::map("custom_key_policy", "{name: hooks.on_policy}", POLICY_HOOK_PATH)]
#[case::update_number("custom_key_update", "42", UPDATE_HOOK_PATH)]
#[case::generate_number("custom_key_generate", "42", GENERATE_HOOK_PATH)]
fn nonstring_hook_rejected(#[case] field: &str, #[case] value: &str, #[case] path: &str) {
    let source = format!("general_settings:\n  {field}: {value}\n");
    assert_invalid_hook(load_with(&source, lookup()), path);
}

#[rstest]
#[case::update("custom_key_update", "litellm_settings.custom_key_update")]
#[case::policy("custom_key_policy", "litellm_settings.custom_key_policy")]
#[case::generate("custom_key_generate", "litellm_settings.custom_key_generate")]
fn misplaced_hook_is_unsupported(#[case] field: &str, #[case] path: &str) {
    let source = format!("litellm_settings:\n  {field}: hooks.run\n");
    match load_with(&source, lookup()) {
        Ok(_config) => panic!("{field} belongs under general_settings"),
        Err(ConfigError::Unsupported { paths }) => assert_eq!(paths, [path.to_owned()]),
        Err(other) => panic!("expected an unsupported key, got: {other}"),
    }
}
