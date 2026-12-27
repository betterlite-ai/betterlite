use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::loader::ConfigError;
use betterlite_config::sections::alert_settings::types::{
    AlertType, DEFAULT_ALERT_TYPES, SlackAlertingArgs,
};
use betterlite_config::sections::alert_settings::webhooks::{RawWebhookUrl, WebhookUrl};
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use secrecy::{ExposeSecret as _, SecretString};

use super::support::{FakeDelivery, Fixture, OTHER_WEBHOOK_URL, TEST_THRESHOLD, WEBHOOK_URL};
use crate::alerting::runtime::AlertRuntime;
use crate::alerting::runtime::error::AlertRuntimeError;
use crate::alerting::runtime::options::RuntimeOptions;

#[test]
fn standalone_options_carry_slack_alerting_defaults() {
    let fixture = Fixture::new(&[]);
    let options = RuntimeOptions::standalone(
        Arc::clone(&fixture.environment),
        fixture.client.clone(),
        fixture.clock.handle(),
        fixture.tasks.clone(),
        Arc::clone(&fixture.model_cost),
    );
    let runtime = AlertRuntime::new(options).expect("the standalone runtime assembles");
    let snapshot = runtime.snapshot();
    assert_eq!(snapshot.settings.alerting, Some(Vec::new()));
    assert_eq!(
        snapshot.settings.alerting_threshold_seconds.to_bits(),
        TEST_THRESHOLD.to_bits()
    );
    assert_eq!(snapshot.settings.alert_types, DEFAULT_ALERT_TYPES.to_vec());
    assert_eq!(
        snapshot.settings.alerting_args,
        SlackAlertingArgs::default()
    );
    assert!(snapshot.settings.alert_type_config.is_empty());
    assert!(snapshot.settings.alert_to_webhook_url.is_none());
    assert!(snapshot.settings.default_webhook_url.is_none());
    assert!(snapshot.settings.router.is_none());
}

#[test]
fn a_supplied_cache_is_kept_by_identity() {
    let fixture = Fixture::new(&[]);
    let cache = Arc::new(DualCache::new(
        Arc::new(
            LocalMemoryOps::new(1024, fixture.clock.handle()).expect("the in-memory tier builds"),
        ),
        None,
        DualCacheSettings::from_environment(&BTreeMap::<String, String>::new()),
    ));
    let runtime = fixture.with_options(FakeDelivery::answering(200), |options| {
        options.cache = Some(Arc::clone(&cache));
    });
    assert!(Arc::ptr_eq(&runtime.snapshot().cache, &cache));
}

#[test]
fn a_supplied_client_is_kept_by_identity() {
    let fixture = Fixture::new(&[]);
    let options = RuntimeOptions::standalone(
        Arc::clone(&fixture.environment),
        fixture.client.clone(),
        fixture.clock.handle(),
        fixture.tasks.clone(),
        Arc::clone(&fixture.model_cost),
    );
    let runtime = AlertRuntime::new(options).expect("the standalone runtime assembles");
    let snapshot = runtime.snapshot();
    assert!(Arc::ptr_eq(
        &snapshot.delivery.delivery.client.policy,
        &fixture.client.policy
    ));
}

#[test]
fn a_standalone_cache_reads_its_settings_from_the_environment() {
    let fixture = Fixture::new(&[
        ("DEFAULT_BATCH_SIZE", "7"),
        ("DEFAULT_FLUSH_INTERVAL_SECONDS", "11"),
        ("DEFAULT_MAX_REDIS_BATCH_CACHE_SIZE", "2500"),
    ]);
    let options = RuntimeOptions::standalone(
        Arc::clone(&fixture.environment),
        fixture.client.clone(),
        fixture.clock.handle(),
        fixture.tasks.clone(),
        Arc::clone(&fixture.model_cost),
    );
    let runtime = AlertRuntime::new(options).expect("the standalone runtime assembles");
    let snapshot = runtime.snapshot();
    assert_eq!(snapshot.delivery.queue.settings.batch_size, 7);
    assert_eq!(
        snapshot.delivery.queue.settings.flush_interval,
        Duration::from_secs(11)
    );
    assert_eq!(snapshot.cache.redis_delete_chunk_size, 2500);
}

#[test]
fn construction_starts_no_flush_timer() {
    let fixture = Fixture::new(&[("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600")]);
    let runtime = fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alerting = Some(vec![AlertDestination::Slack]);
        options.alert_to_webhook_url = Some(BTreeMap::from([(
            AlertType::LlmExceptions,
            RawWebhookUrl::Single(WEBHOOK_URL.to_owned()),
        )]));
    });
    assert_eq!(fixture.tasks.len(), 0);
    drop(runtime);
}

#[test]
fn webhook_environment_references_resolve_at_construction() {
    let fixture = Fixture::new(&[
        ("FIRST_HOOK", WEBHOOK_URL),
        ("SECOND_HOOK", OTHER_WEBHOOK_URL),
    ]);
    let runtime = fixture.with_options(FakeDelivery::answering(200), |options| {
        let mut webhooks = BTreeMap::new();
        webhooks.insert(
            AlertType::LlmTooSlow,
            RawWebhookUrl::Single("os.environ/FIRST_HOOK".to_owned()),
        );
        webhooks.insert(
            AlertType::BudgetAlerts,
            RawWebhookUrl::Multiple(vec![
                "os.environ/FIRST_HOOK".to_owned(),
                "os.environ/SECOND_HOOK".to_owned(),
            ]),
        );
        options.alert_to_webhook_url = Some(webhooks);
    });
    let resolved = runtime
        .snapshot()
        .settings
        .alert_to_webhook_url
        .expect("the supplied map resolves");
    let Some(WebhookUrl::Single(single)) = resolved.get(&AlertType::LlmTooSlow) else {
        panic!("the single webhook keeps its string shape");
    };
    assert_eq!(single.expose_secret(), WEBHOOK_URL);
    let Some(WebhookUrl::Multiple(multiple)) = resolved.get(&AlertType::BudgetAlerts) else {
        panic!("the list webhook keeps its list shape");
    };
    let texts: Vec<String> = multiple
        .iter()
        .map(|url| url.expose_secret().to_owned())
        .collect();
    assert_eq!(
        texts,
        vec![WEBHOOK_URL.to_owned(), OTHER_WEBHOOK_URL.to_owned()]
    );
}

#[test]
fn a_missing_webhook_variable_fails_construction() {
    let fixture = Fixture::new(&[]);
    let mut options = fixture.options();
    options.alert_to_webhook_url = Some(BTreeMap::from([(
        AlertType::LlmTooSlow,
        RawWebhookUrl::Single("os.environ/ABSENT_HOOK".to_owned()),
    )]));
    let Err(error) = AlertRuntime::with_delivery(FakeDelivery::answering(200), options) else {
        panic!("construction must not resolve a missing variable");
    };
    let AlertRuntimeError::Config(ConfigError::MissingEnvironment { variable, .. }) = error else {
        panic!("a missing webhook variable is a configuration error");
    };
    assert_eq!(variable, "ABSENT_HOOK");
}

#[test]
fn an_absent_webhook_map_stays_absent_and_an_empty_one_stays_empty() {
    let fixture = Fixture::new(&[]);
    let absent = fixture.runtime(FakeDelivery::answering(200));
    assert!(absent.snapshot().settings.alert_to_webhook_url.is_none());
    let empty = fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alert_to_webhook_url = Some(BTreeMap::new());
    });
    assert!(
        empty
            .snapshot()
            .settings
            .alert_to_webhook_url
            .is_some_and(|webhooks| webhooks.is_empty())
    );
}

#[test]
fn a_supplied_default_webhook_is_kept() {
    let fixture = Fixture::new(&[]);
    let runtime = fixture.with_options(FakeDelivery::answering(200), |options| {
        options.default_webhook_url = Some(WebhookUrl::Single(SecretString::from(WEBHOOK_URL)));
    });
    let Some(WebhookUrl::Single(url)) = runtime.snapshot().settings.default_webhook_url else {
        panic!("the supplied default webhook stays");
    };
    assert_eq!(url.expose_secret(), WEBHOOK_URL);
}
