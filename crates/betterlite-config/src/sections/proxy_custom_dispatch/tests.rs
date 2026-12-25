#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::{CustomProviderItem, DEFAULT_ALEPH_ALPHA_BASE, Settings};
use crate::loader::{ConfigError, ConfigLoader};

fn key(secret: &SecretString) -> &str {
    secret.expose_secret()
}

fn configured_settings() -> Settings {
    Settings {
        aleph_alpha_key: Some(SecretString::from("yaml-aleph-key")),
        aleph_alpha_api_key: None,
        alephalpha_api_key: None,
        aleph_alpha_api_base: Some(String::from("https://env.example/complete")),
        custom_provider_map: Vec::new(),
    }
}

#[test]
fn legacy_provider_loads_keys() {
    let environment = BTreeMap::from([
        (
            "CONFIGURED_ALEPH_KEY".to_owned(),
            "yaml-aleph-key".to_owned(),
        ),
        ("ALEPH_ALPHA_API_KEY".to_owned(), "env-aleph-key".to_owned()),
        ("ALEPHALPHA_API_KEY".to_owned(), "env-tight-key".to_owned()),
        (
            "ALEPH_ALPHA_API_BASE".to_owned(),
            "https://env.example/complete".to_owned(),
        ),
    ]);
    let config = ConfigLoader {
        lookup: environment,
    }
    .load("litellm_settings:\n  aleph_alpha_key: os.environ/CONFIGURED_ALEPH_KEY\n")
    .expect("settings load");
    let settings = config.sections.proxy_custom_dispatch;
    assert_eq!(
        key(settings.aleph_alpha_key.as_ref().expect("yaml key")),
        "yaml-aleph-key"
    );
    assert_eq!(
        key(settings.aleph_alpha_api_key.as_ref().expect("env key")),
        "env-aleph-key"
    );
    assert_eq!(
        key(settings.alephalpha_api_key.as_ref().expect("tight env key")),
        "env-tight-key"
    );
    assert_eq!(
        settings.aleph_alpha_api_base.as_deref(),
        Some("https://env.example/complete")
    );
}

#[test]
fn the_resolve_key_chain_prefers_the_supplied_and_yaml_keys() {
    let settings = configured_settings();
    let supplied = SecretString::from("supplied-key");
    let global = SecretString::from("global-key");
    assert_eq!(
        key(settings
            .resolve_aleph_alpha_key(Some(&supplied), Some(&global))
            .as_ref()
            .expect("supplied key wins")),
        "supplied-key"
    );
    assert_eq!(
        key(settings
            .resolve_aleph_alpha_key(None, Some(&global))
            .as_ref()
            .expect("configured key beats the global")),
        "yaml-aleph-key"
    );
}

#[test]
fn the_resolve_base_chain_prefers_the_supplied_and_global_bases() {
    let settings = configured_settings();
    assert_eq!(
        settings.resolve_aleph_alpha_base(
            Some("https://supplied.example/complete"),
            Some("https://global.example/complete")
        ),
        "https://supplied.example/complete"
    );
    assert_eq!(
        settings.resolve_aleph_alpha_base(None, Some("https://global.example/complete")),
        "https://global.example/complete"
    );
    assert_eq!(
        settings.resolve_aleph_alpha_base(None, None),
        "https://env.example/complete"
    );
}

#[test]
fn the_environment_spellings_answer_in_order() {
    let environment = BTreeMap::from([
        ("ALEPH_ALPHA_API_KEY".to_owned(), "env-aleph-key".to_owned()),
        ("ALEPHALPHA_API_KEY".to_owned(), "env-tight-key".to_owned()),
    ]);
    let settings = empty_config(environment);
    assert_eq!(
        key(settings
            .resolve_aleph_alpha_key(None, None)
            .as_ref()
            .expect("the first spelling answers")),
        "env-aleph-key"
    );

    let tight_only =
        BTreeMap::from([("ALEPHALPHA_API_KEY".to_owned(), "env-tight-key".to_owned())]);
    let tight_settings = empty_config(tight_only);
    assert_eq!(
        key(tight_settings
            .resolve_aleph_alpha_key(None, None)
            .as_ref()
            .expect("the second spelling answers")),
        "env-tight-key"
    );
}

#[test]
fn the_generic_global_key_comes_last() {
    let settings = empty_config(BTreeMap::new());
    let global = SecretString::from("global-key");
    assert_eq!(
        key(settings
            .resolve_aleph_alpha_key(None, Some(&global))
            .as_ref()
            .expect("the global key answers")),
        "global-key"
    );
    assert!(settings.resolve_aleph_alpha_key(None, None).is_none());
}

#[test]
fn an_empty_spelling_falls_through_to_the_next_source() {
    let environment = BTreeMap::from([
        ("ALEPH_ALPHA_API_KEY".to_owned(), String::new()),
        ("ALEPHALPHA_API_KEY".to_owned(), "env-tight-key".to_owned()),
    ]);
    let settings = empty_config(environment);
    let empty = SecretString::from("");
    let global = SecretString::from("global-key");
    assert_eq!(
        key(settings
            .resolve_aleph_alpha_key(Some(&empty), Some(&global))
            .as_ref()
            .expect("the tight spelling answers before the global")),
        "env-tight-key"
    );
    assert_eq!(
        settings.resolve_aleph_alpha_base(Some(""), Some("https://global.example/complete")),
        "https://global.example/complete"
    );
}

#[test]
fn an_empty_yaml_key_leaves_the_global_to_answer() {
    // an empty litellm_settings.aleph_alpha_key is skipped like every other source
    let settings = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  aleph_alpha_key: \"\"\n")
    .expect("settings load")
    .sections
    .proxy_custom_dispatch;
    let global = SecretString::from("global-key");
    assert_eq!(
        key(settings
            .resolve_aleph_alpha_key(None, Some(&global))
            .as_ref()
            .expect("the global key answers after the empty yaml key")),
        "global-key"
    );
}

#[test]
fn an_empty_environment_spelling_leaves_the_global_to_answer() {
    let settings = empty_config(BTreeMap::from([(
        "ALEPHALPHA_API_KEY".to_owned(),
        String::new(),
    )]));
    let global = SecretString::from("global-key");
    assert_eq!(
        key(settings
            .resolve_aleph_alpha_key(None, Some(&global))
            .as_ref()
            .expect("the global key answers after the empty spelling")),
        "global-key"
    );
}

#[test]
fn an_empty_global_key_is_no_key() {
    let settings = empty_config(BTreeMap::new());
    let empty = SecretString::from("");
    assert!(
        settings
            .resolve_aleph_alpha_key(None, Some(&empty))
            .is_none()
    );
}

#[test]
fn an_empty_base_leaves_the_provider_host_to_answer() {
    assert_eq!(
        Settings::default().resolve_aleph_alpha_base(None, Some("")),
        DEFAULT_ALEPH_ALPHA_BASE
    );
    let settings = empty_config(BTreeMap::from([(
        "ALEPH_ALPHA_API_BASE".to_owned(),
        String::new(),
    )]));
    assert_eq!(
        settings.resolve_aleph_alpha_base(None, None),
        DEFAULT_ALEPH_ALPHA_BASE
    );
}

#[test]
fn the_base_falls_back_to_the_provider_host() {
    let settings = Settings::default();
    assert_eq!(
        settings.resolve_aleph_alpha_base(None, None),
        DEFAULT_ALEPH_ALPHA_BASE
    );
}

#[test]
fn debug_hides_every_key_spelling() {
    let environment = BTreeMap::from([
        (
            "CONFIGURED_ALEPH_KEY".to_owned(),
            "marker-yaml-key".to_owned(),
        ),
        (
            "ALEPH_ALPHA_API_KEY".to_owned(),
            "marker-env-key".to_owned(),
        ),
        (
            "ALEPHALPHA_API_KEY".to_owned(),
            "marker-tight-key".to_owned(),
        ),
    ]);
    let config = ConfigLoader {
        lookup: environment,
    }
    .load("litellm_settings:\n  aleph_alpha_key: os.environ/CONFIGURED_ALEPH_KEY\n")
    .expect("settings load");
    let settings = config.sections.proxy_custom_dispatch;
    let debug = format!("{settings:?}");
    assert!(!debug.contains("marker-yaml-key"));
    assert!(!debug.contains("marker-env-key"));
    assert!(!debug.contains("marker-tight-key"));
}

// LiteLLM builds its list in config order and keeps duplicates, and item["provider"] fails on an entry without a key
#[rstest]
#[case::in_order_with_duplicates(
    "litellm_settings:\n  custom_provider_map:\n    - {provider: my-llm, custom_handler: handlers.first}\n    - {provider: other, custom_handler: handlers.other}\n    - {provider: my-llm, custom_handler: handlers.last}\n",
    Ok(vec![
        ("my-llm", "handlers.first"),
        ("other", "handlers.other"),
        ("my-llm", "handlers.last"),
    ])
)]
#[case::empty("litellm_settings:\n  custom_provider_map: []\n", Ok(Vec::new()))]
#[case::no_provider(
    "litellm_settings:\n  custom_provider_map:\n    - {provider: my-llm, custom_handler: handlers.first}\n    - {custom_handler: handlers.second}\n",
    Err("litellm_settings.custom_provider_map[1] needs both provider and custom_handler")
)]
#[case::no_handler(
    "litellm_settings:\n  custom_provider_map:\n    - {provider: my-llm}\n",
    Err("litellm_settings.custom_provider_map[0] needs both provider and custom_handler")
)]
fn custom_provider_map_loads(
    #[case] yaml: &str,
    #[case] expected: Result<Vec<(&str, &str)>, &str>,
) {
    let loaded = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml);
    match (loaded, expected) {
        (Ok(config), Ok(entries)) => {
            let items: Vec<CustomProviderItem> = entries
                .into_iter()
                .map(|(provider, custom_handler)| CustomProviderItem {
                    provider: provider.to_owned(),
                    custom_handler: custom_handler.to_owned(),
                })
                .collect();
            assert_eq!(
                config.sections.proxy_custom_dispatch.custom_provider_map,
                items
            );
        }
        (Err(error), Err(message)) => {
            assert!(matches!(error, ConfigError::Yaml { .. }));
            assert!(error.to_string().contains(message));
        }
        (Ok(_), Err(message)) => panic!("the map loaded where it fails with {message}"),
        (Err(error), Ok(_)) => panic!("the map failed to load: {error}"),
    }
}

fn empty_config(environment: BTreeMap<String, String>) -> Settings {
    ConfigLoader {
        lookup: environment,
    }
    .load("litellm_settings: {}\n")
    .expect("settings load")
    .sections
    .proxy_custom_dispatch
}
