use std::sync::{Arc, PoisonError};

use betterlite_config::types::Config;
use betterlite_guardrails::guardrail_registry::build::GuardrailFactories;
use betterlite_guardrails::guardrail_registry::handler::{
    HandlerSettings, InMemoryGuardrailHandler,
};
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_guardrails::guardrail_registry::registry::GuardrailRegistry;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_policy::registry::PolicySource;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_secret_managers::secret_lookup::{SecretLookup, live::LiveSecrets};
use betterlite_server_guardrails::guardrail_ports::tool_policy::{
    AuthToolNames, StoreToolPolicies,
};
use betterlite_server_ops::policy_runtime::PolicyRuntime;

use super::super::error::ConfigLoadError;
use super::super::policies::init_policies;
use crate::lifespan::router_boot::tests::support::{boolean, config_from, inject, number, text};

const CONFIGURED: &str = "model_list: []\npolicies:\n  baseline:\n    description: base\n  strict:\n    inherit: baseline\npolicy_attachments:\n  - policy: strict\n    teams: [eng]\n";

fn no_guardrails() -> Arc<GuardrailRuntime<DatabaseGuardrailRows>> {
    let policies = Arc::new(StoreToolPolicies {
        registry: Arc::default(),
    });
    let names = Arc::new(AuthToolNames::new().expect("the tool routes parse"));
    let handler = InMemoryGuardrailHandler::new(
        GuardrailFactories::new(policies, names),
        LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::default(),
        },
        HandlerSettings::default(),
    );
    let rows = DatabaseGuardrailRows::new(
        Arc::default(),
        Arc::default(),
        Arc::default(),
        redis_config_change_publisher(None),
    );
    Arc::new(GuardrailRuntime::new(handler, GuardrailRegistry::new(rows)))
}

async fn initialized(config: &Config) -> Result<PolicyRuntime, ConfigLoadError> {
    init_policies(config, no_guardrails(), None).await
}

fn assert_untouched(runtime: &PolicyRuntime) {
    let registry = runtime
        .policies
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert!(registry.policies.is_empty());
    assert!(!registry.initialized);
    drop(registry);
    let attachments = runtime
        .attachments
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert!(attachments.attachments.is_empty());
    assert!(!attachments.initialized);
    drop(attachments);
}

async fn assert_skipped(value: ConfigValue) {
    let mut config = config_from("model_list: []\n");
    inject(&mut config, "policies", value);
    let runtime = initialized(&config).await.expect("an inert value skips");
    assert_untouched(&runtime);
}

#[tokio::test]
async fn a_missing_policies_key_skips_the_policy_engine() {
    let runtime = initialized(&config_from("model_list: []\n"))
        .await
        .expect("no policies configured");
    assert!(runtime.persistence.is_none());
    assert_untouched(&runtime);
}

#[tokio::test]
async fn empty_or_inert_policies_values_skip_the_policy_engine() {
    let runtime = initialized(&config_from("model_list: []\npolicies: {}\n"))
        .await
        .expect("an empty mapping skips");
    assert_untouched(&runtime);
    assert_skipped(ConfigValue::Null).await;
    assert_skipped(boolean(false)).await;
    assert_skipped(text("")).await;
    assert_skipped(number(0)).await;
}

#[tokio::test]
async fn configured_policies_load_into_the_returned_runtime() {
    let runtime = initialized(&config_from(CONFIGURED))
        .await
        .expect("the policies load");
    let registry = runtime
        .policies
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let names: Vec<&str> = registry.policies.keys().map(String::as_str).collect();
    assert_eq!(names, ["baseline", "strict"]);
    let strict = registry.policies.get("strict").expect("strict loads");
    assert_eq!(strict.inherit.as_deref(), Some("baseline"));
    assert_eq!(registry.sources.get("strict"), Some(&PolicySource::Config));
    drop(registry);
    let attachments = runtime
        .attachments
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(attachments.attachments.len(), 1);
    let attachment = attachments.attachments.first().expect("one attachment");
    assert_eq!(attachment.policy, "strict");
    assert_eq!(attachment.teams, Some(vec!["eng".to_owned()]));
    drop(attachments);
}

#[tokio::test]
async fn a_failed_validation_stops_startup() {
    let config = config_from("model_list: []\npolicies:\n  strict:\n    inherit: missing\n");
    let error = initialized(&config)
        .await
        .map(drop)
        .expect_err("the unknown parent fails validation");
    assert!(
        matches!(error, ConfigLoadError::Policies { .. }),
        "{error:?}"
    );
    assert!(
        error
            .to_string()
            .starts_with("the policy engine could not start: "),
        "{error}"
    );
}
