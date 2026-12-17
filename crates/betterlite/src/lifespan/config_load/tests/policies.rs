use std::sync::PoisonError;

use betterlite_reporting::safe_proxy_config::ConfigValue;

use super::super::error::ConfigLoadError;
use super::super::policies::{InitializedPolicies, init_policies};
use crate::lifespan::router_boot::tests::support::{
    boolean, config_from, inject, list, number, object, text,
};

const MESSAGE: &str = "no policy engine is installed for 'policies'";

fn assert_empty(policies: &InitializedPolicies) {
    let registry = policies
        .registry
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert!(registry.policies.is_empty());
    assert!(registry.config_policies.is_empty());
    assert!(!registry.initialized);
    drop(registry);
    let attachments = policies
        .attachments
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert!(attachments.attachments.is_empty());
    assert!(!attachments.initialized);
    drop(attachments);
}

async fn refused(value: ConfigValue) -> ConfigLoadError {
    let mut config = config_from("model_list: []\n");
    inject(&mut config, "policies", value);
    init_policies(&config)
        .await
        .err()
        .expect("the policy engine refuses the configured policies")
}

async fn assert_skipped(value: ConfigValue) {
    let mut config = config_from("model_list: []\n");
    inject(&mut config, "policies", value);
    let policies = init_policies(&config).await.expect("an inert value skips");
    assert_empty(&policies);
}

#[tokio::test]
async fn a_non_empty_policies_list_stops_startup_with_the_missing_engine_error() {
    let error = refused(list(vec![object(vec![("policy_name", text("pii"))])])).await;
    assert!(matches!(
        &error,
        ConfigLoadError::MissingPolicyEngine { .. }
    ));
    assert_eq!(error.to_string(), MESSAGE);
}

#[tokio::test]
async fn a_non_empty_policies_mapping_stops_startup_with_the_missing_engine_error() {
    let error = refused(object(vec![("pii", object(Vec::new()))])).await;
    assert_eq!(error.to_string(), MESSAGE);
}

#[tokio::test]
async fn a_non_empty_policies_scalar_stops_startup_with_the_missing_engine_error() {
    let text_error = refused(text("pii")).await;
    assert_eq!(text_error.to_string(), MESSAGE);
    let number_error = refused(number(1)).await;
    assert_eq!(number_error.to_string(), MESSAGE);
}

#[tokio::test]
async fn a_missing_policies_key_skips_the_policy_engine() {
    let config = config_from("model_list: []\n");
    let policies = init_policies(&config)
        .await
        .expect("no policies configured");
    assert_empty(&policies);
}

#[tokio::test]
async fn empty_or_inert_policies_values_skip_the_policy_engine() {
    let empty_list = {
        let mut config = config_from("model_list: []\n");
        inject(&mut config, "policies", list(Vec::new()));
        config
    };
    assert_empty(
        &init_policies(&empty_list)
            .await
            .expect("an empty list skips"),
    );
    let empty_object = {
        let mut config = config_from("model_list: []\n");
        inject(&mut config, "policies", object(Vec::new()));
        config
    };
    assert_empty(
        &init_policies(&empty_object)
            .await
            .expect("an empty object skips"),
    );
    assert_skipped(ConfigValue::Null).await;
    assert_skipped(boolean(false)).await;
    assert_skipped(text("")).await;
    assert_skipped(number(0)).await;
}

#[tokio::test]
async fn policies_with_attachments_still_stop_startup_when_the_policies_are_configured() {
    let mut config = config_from("model_list: []\n");
    inject(
        &mut config,
        "policies",
        list(vec![object(vec![("policy_name", text("pii"))])]),
    );
    inject(
        &mut config,
        "policy_attachments",
        list(vec![object(vec![("policy_name", text("pii"))])]),
    );
    let error = init_policies(&config)
        .await
        .err()
        .expect("the policy engine refuses");
    assert_eq!(error.to_string(), MESSAGE);
}
