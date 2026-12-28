use betterlite_reporting::safe_proxy_config::ConfigValue;

use crate::lifespan::error::LifespanError;

use super::{Harness, called, capture_logs};

#[tokio::test]
async fn a_missing_master_key_refuses_startup_with_the_fix_printed() {
    let outcome = Harness::new("model_list: []\n").run().await;
    assert!(outcome.stderr.contains("betterlite refused to start"));
    assert!(
        outcome
            .stderr
            .contains("Neither general_settings.master_key nor the LITELLM_MASTER_KEY")
    );
    assert!(!called(&outcome, "step Migrations"));
    let error = outcome.result.unwrap_err();
    assert!(matches!(&error, LifespanError::MasterKey(_)));
}

#[tokio::test]
async fn the_master_key_can_come_from_the_environment() {
    let mut harness = Harness::new("model_list: []\n");
    harness
        .environment
        .insert("LITELLM_MASTER_KEY".to_owned(), "sk-env-key".to_owned());
    let outcome = harness.run().await;
    assert!(called(&outcome, "serve 127.0.0.1:4000 models=0 azure=None"));
    outcome.result.unwrap();
}

#[tokio::test]
async fn a_boolean_master_key_environment_value_counts_as_unset() {
    let mut harness = Harness::new("model_list: []\n");
    harness
        .environment
        .insert("LITELLM_MASTER_KEY".to_owned(), "true".to_owned());
    let outcome = harness.run().await;
    assert!(outcome.stderr.contains(
        "Neither general_settings.master_key nor the LITELLM_MASTER_KEY environment variable is set."
    ));
    let error = outcome.result.unwrap_err();
    assert!(matches!(&error, LifespanError::MasterKey(_)));
}

#[tokio::test]
async fn the_override_environment_flag_allows_an_unset_master_key() {
    let (logs, _guard) = capture_logs();
    let mut harness = Harness::new("model_list: []\n");
    harness.environment.insert(
        "LITELLM_DANGEROUSLY_PERMIT_WEAK_OR_UNSET_MASTER_KEY".to_owned(),
        "true".to_owned(),
    );
    let outcome = harness.run().await;
    assert!(
        logs.contents()
            .contains("Never run this outside local development")
    );
    outcome.result.unwrap();
}

#[tokio::test]
async fn the_override_setting_allows_an_unset_master_key() {
    let (logs, _guard) = capture_logs();
    let mut harness = Harness::new("model_list: []\n");
    harness.config.document.general_settings.insert(
        "dangerously_permit_weak_or_unset_master_key".to_owned(),
        ConfigValue::Bool(true),
    );
    let outcome = harness.run().await;
    assert!(
        logs.contents()
            .contains("Never run this outside local development")
    );
    outcome.result.unwrap();
}
