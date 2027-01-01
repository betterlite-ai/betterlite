#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::prompt_hook_dispatch::CompatibleLoggerFactory as _;
use rstest::rstest;
use tracing::Level;

use crate::health_readiness::tests::support::capture_logs;
use crate::routes::tests::state_for;

const DIRECTORY: &str = "/srv/prompt-fixtures";

fn loaded(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
}

#[tokio::test]
async fn the_slot_factory_keeps_one_manager_per_arm() {
    let state = state_for(&loaded("litellm_settings:\n  callbacks: [dotprompt]\n"));
    let factory = &state.callback_loggers.prompt_factory;
    let first = factory.init("dotprompt").unwrap();
    let again = factory.configured(&["dotprompt".to_owned()]);
    let [kept] = again.as_slice() else {
        panic!("dotprompt builds one manager");
    };
    assert!(Arc::ptr_eq(&first, kept));
}

#[rstest]
#[case::set(
    "litellm_settings:\n  global_prompt_directory: /srv/prompt-fixtures\n",
    1
)]
#[case::unset("litellm_settings: {}\n", 0)]
#[tokio::test]
async fn the_directory_setting_logs_once_without_its_path(
    #[case] source: &str,
    #[case] expected: usize,
) {
    let config = loaded(source);
    let (logs, guard) = capture_logs(Level::INFO);
    let _state = state_for(&config);
    drop(guard);
    let contents = logs.contents();
    assert_eq!(
        contents
            .matches("the global prompt directory is set")
            .count(),
        expected
    );
    assert!(!contents.contains(DIRECTORY), "{contents}");
}
