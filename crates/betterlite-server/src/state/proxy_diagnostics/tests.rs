#![cfg(test)]

use std::collections::BTreeMap;
use std::path::PathBuf;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_reporting::safe_proxy_config::{ProxyConfigSnapshot, safe_config_lines};
use rstest::rstest;

use super::Slot;

fn load(variables: &[(&str, &str)]) -> Config {
    let environment: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader {
        lookup: environment,
    }
    .load("{}")
    .unwrap()
}

fn load_source(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
}

#[rstest]
#[case::unset(&[], true)]
#[case::false_value(&[("LITELLM_DISABLE_BUG_REPORT_LINK", "false")], true)]
#[case::empty(&[("LITELLM_DISABLE_BUG_REPORT_LINK", "")], true)]
#[case::true_value(&[("LITELLM_DISABLE_BUG_REPORT_LINK", "True")], false)]
fn the_slot_follows_the_disable_flag(#[case] variables: &[(&str, &str)], #[case] enabled: bool) {
    let slot = Slot::new(&load(variables));
    assert_eq!(slot.notices.enabled, enabled);
}

#[test]
fn the_slot_reads_the_dockerenv_marker() {
    let slot = Slot::new(&load(&[]));
    assert_eq!(slot.notices.dockerenv, PathBuf::from("/.dockerenv"));
}

#[test]
fn the_slot_starts_with_an_empty_config_snapshot() {
    let slot = Slot::new(&load(&[]));
    assert_eq!(slot.notices.snapshot, ProxyConfigSnapshot::default());
}

#[test]
fn the_slot_carries_the_loaded_document_into_the_config_snapshot() {
    let config = load_source(
        "general_settings:\n  master_key: oracle-master\n  enforce_fallback_model_access: true\nlitellm_settings:\n  drop_params: true\n",
    );
    let slot = Slot::new(&config);
    assert_eq!(
        safe_config_lines(
            &slot.notices.snapshot.config,
            &slot.notices.snapshot.general_settings,
        ),
        vec![
            String::from("general_settings.enforce_fallback_model_access = true"),
            String::from("litellm_settings.drop_params = true"),
        ]
    );
}
