use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigError;
use betterlite_config::sections::alert_settings::types::{
    AlertType, AlertTypeConfig, DEFAULT_ALERT_TYPES,
};
use betterlite_config::sections::alert_settings::webhooks::{RawWebhookUrl, WebhookUrl};
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use secrecy::ExposeSecret as _;

use super::support::{FakeDelivery, Fixture, OTHER_WEBHOOK_URL, WEBHOOK_URL, args, update_from};
use crate::alerting::runtime::AlertRuntime;
use crate::alerting::runtime::error::AlertRuntimeError;
use crate::alerting::runtime::update::RuntimeUpdate;
use crate::proxy_router::handle::RouterHandle;
use crate::router_views::RouterViews;

fn webhook_urls(runtime: &AlertRuntime<FakeDelivery>, alert_type: AlertType) -> Vec<String> {
    let snapshot = runtime.snapshot();
    let Some(webhooks) = snapshot.settings.alert_to_webhook_url else {
        panic!("the runtime holds a webhook map");
    };
    let Some(webhook) = webhooks.get(&alert_type) else {
        panic!("the alert type holds a webhook");
    };
    match webhook {
        WebhookUrl::Single(url) => vec![url.expose_secret().to_owned()],
        WebhookUrl::Multiple(urls) => urls
            .iter()
            .map(|url| url.expose_secret().to_owned())
            .collect(),
    }
}

fn single_url(runtime: &AlertRuntime<FakeDelivery>, alert_type: AlertType) -> String {
    let urls = webhook_urls(runtime, alert_type);
    assert_eq!(urls.len(), 1, "the alert type holds one webhook");
    urls.into_iter()
        .next()
        .expect("the alert type holds one webhook")
}

fn webhook_count(runtime: &AlertRuntime<FakeDelivery>) -> usize {
    runtime
        .snapshot()
        .settings
        .alert_to_webhook_url
        .map_or(0, |webhooks| webhooks.len())
}

#[test]
fn omitted_fields_keep_the_constructed_values() {
    let fixture = Fixture::new(&[("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600")]);
    let runtime = fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alerting = Some(vec![AlertDestination::Slack]);
        options.alerting_threshold_seconds = 42.0;
        options.alerting_args = args(111, true);
        options.alert_type_config = BTreeMap::from([(
            AlertType::LlmTooSlow,
            AlertTypeConfig {
                digest: true,
                digest_interval: 60,
            },
        )]);
    });
    runtime
        .update_values(update_from("{}"))
        .expect("an empty update keeps every value");
    let snapshot = runtime.snapshot();
    assert_eq!(
        snapshot.settings.alerting,
        Some(vec![AlertDestination::Slack])
    );
    assert!(snapshot.settings.alerting_threshold_seconds.to_bits() == 42.0_f64.to_bits());
    assert_eq!(snapshot.settings.alert_types, DEFAULT_ALERT_TYPES.to_vec());
    assert_eq!(snapshot.settings.alerting_args, args(111, true));
    assert_eq!(
        snapshot
            .settings
            .alert_type_config
            .get(&AlertType::LlmTooSlow),
        Some(&AlertTypeConfig {
            digest: true,
            digest_interval: 60,
        })
    );
    assert!(snapshot.settings.alert_to_webhook_url.is_none());
    assert!(
        snapshot
            .delivery
            .digests
            .digest_enabled(AlertType::LlmTooSlow)
    );
    assert_eq!(fixture.tasks.len(), 0);
}

#[test]
fn provided_destinations_replace_the_list() {
    let fixture = Fixture::new(&[("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600")]);
    let runtime = fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alerting = Some(vec![AlertDestination::Slack]);
    });
    runtime
        .update_values(update_from(r#"{"alerting": ["ms_teams"]}"#))
        .expect("the destinations replace");
    assert_eq!(
        runtime.snapshot().settings.alerting,
        Some(vec![AlertDestination::MsTeams])
    );
    assert_eq!(fixture.tasks.len(), 1);
}

#[test]
fn empty_destinations_clear_the_list_and_request_a_flush() {
    let fixture = Fixture::new(&[("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600")]);
    let runtime = fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alerting = Some(vec![AlertDestination::Slack]);
    });
    runtime
        .update_values(update_from(r#"{"alerting": []}"#))
        .expect("the destinations clear");
    assert_eq!(runtime.snapshot().settings.alerting, Some(Vec::new()));
    assert_eq!(fixture.tasks.len(), 1);
}

#[test]
fn empty_alert_types_clear_the_list_without_a_flush() {
    let fixture = Fixture::new(&[]);
    let runtime = fixture.runtime(FakeDelivery::answering(200));
    runtime
        .update_values(update_from(r#"{"alert_types": []}"#))
        .expect("the alert types clear");
    assert!(runtime.snapshot().settings.alert_types.is_empty());
    assert_eq!(fixture.tasks.len(), 0);
}

#[test]
fn a_new_threshold_replaces_the_old_one() {
    let fixture = Fixture::new(&[]);
    let runtime = fixture.runtime(FakeDelivery::answering(200));
    runtime
        .update_values(update_from(r#"{"alerting_threshold_seconds": 12.5}"#))
        .expect("the threshold replaces");
    assert!(
        runtime
            .snapshot()
            .settings
            .alerting_threshold_seconds
            .to_bits()
            == 12.5_f64.to_bits()
    );
    assert_eq!(fixture.tasks.len(), 0);
}

#[test]
fn args_replace_every_member_with_defaults_for_omitted_ones() {
    let fixture = Fixture::new(&[
        ("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600"),
        ("SLACK_DAILY_REPORT_FREQUENCY", "99"),
    ]);
    let runtime = fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alerting_args = args(111, true);
    });
    runtime
        .update_values(update_from(
            r#"{"alerting_args": {"budget_alert_ttl": 222}}"#,
        ))
        .expect("the args replace");
    let mut expected = args(222, false);
    expected.daily_report_frequency = 99;
    assert_eq!(runtime.snapshot().settings.alerting_args, expected);
    assert_eq!(fixture.tasks.len(), 1);
}

#[test]
fn digest_config_merges_by_key_and_replaces_a_supplied_key() {
    let fixture = Fixture::new(&[]);
    let runtime = fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alert_type_config = BTreeMap::from([(
            AlertType::LlmTooSlow,
            AlertTypeConfig {
                digest: true,
                digest_interval: 60,
            },
        )]);
    });
    runtime
        .update_values(update_from(
            r#"{"alert_type_config": {"budget_alerts": {"digest": true, "digest_interval": 20}, "llm_too_slow": {"digest": false}}}"#,
        ))
        .expect("the digest configuration merges");
    let snapshot = runtime.snapshot();
    assert_eq!(
        snapshot
            .settings
            .alert_type_config
            .get(&AlertType::LlmTooSlow),
        Some(&AlertTypeConfig {
            digest: false,
            digest_interval: 86_400,
        })
    );
    assert_eq!(
        snapshot
            .settings
            .alert_type_config
            .get(&AlertType::BudgetAlerts),
        Some(&AlertTypeConfig {
            digest: true,
            digest_interval: 20,
        })
    );
    assert_eq!(snapshot.settings.alert_type_config.len(), 2);
    assert!(
        snapshot
            .delivery
            .digests
            .digest_enabled(AlertType::BudgetAlerts)
    );
    assert!(
        !snapshot
            .delivery
            .digests
            .digest_enabled(AlertType::LlmTooSlow)
    );
    assert_eq!(fixture.tasks.len(), 0);
}

#[test]
fn webhook_maps_merge_by_key_and_keep_string_versus_list() {
    let fixture = Fixture::new(&[]);
    let runtime = fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alert_to_webhook_url = Some(BTreeMap::from([
            (
                AlertType::LlmTooSlow,
                RawWebhookUrl::Single(WEBHOOK_URL.to_owned()),
            ),
            (
                AlertType::BudgetAlerts,
                RawWebhookUrl::Multiple(vec![WEBHOOK_URL.to_owned(), OTHER_WEBHOOK_URL.to_owned()]),
            ),
        ]));
    });
    runtime
        .update_values(update_from(
            r#"{"alert_to_webhook_url": {"budget_alerts": "http://webhook.test/new", "llm_exceptions": ["http://webhook.test/a", "http://webhook.test/b"]}}"#,
        ))
        .expect("the webhook map merges");
    assert_eq!(single_url(&runtime, AlertType::LlmTooSlow), WEBHOOK_URL);
    assert_eq!(
        single_url(&runtime, AlertType::BudgetAlerts),
        "http://webhook.test/new"
    );
    assert_eq!(
        webhook_urls(&runtime, AlertType::LlmExceptions),
        vec![
            "http://webhook.test/a".to_owned(),
            "http://webhook.test/b".to_owned()
        ]
    );
    assert_eq!(webhook_count(&runtime), 3);
}

#[test]
fn an_empty_webhook_map_keeps_the_existing_entries() {
    let fixture = Fixture::new(&[]);
    let runtime = fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alert_to_webhook_url = Some(BTreeMap::from([(
            AlertType::LlmTooSlow,
            RawWebhookUrl::Single(WEBHOOK_URL.to_owned()),
        )]));
    });
    runtime
        .update_values(update_from(r#"{"alert_to_webhook_url": {}}"#))
        .expect("an empty map updates nothing");
    assert_eq!(single_url(&runtime, AlertType::LlmTooSlow), WEBHOOK_URL);
    assert_eq!(webhook_count(&runtime), 1);
}

#[test]
fn an_empty_webhook_map_turns_an_absent_map_into_an_empty_one() {
    let fixture = Fixture::new(&[]);
    let runtime = fixture.runtime(FakeDelivery::answering(200));
    runtime
        .update_values(update_from(r#"{"alert_to_webhook_url": {}}"#))
        .expect("an empty map is still a supplied map");
    assert!(
        runtime
            .snapshot()
            .settings
            .alert_to_webhook_url
            .is_some_and(|webhooks| webhooks.is_empty())
    );
}

#[test]
fn webhook_environment_references_resolve_on_update() {
    let fixture = Fixture::new(&[("HOOK", WEBHOOK_URL)]);
    let runtime = fixture.runtime(FakeDelivery::answering(200));
    runtime
        .update_values(update_from(
            r#"{"alert_to_webhook_url": {"llm_too_slow": "os.environ/HOOK"}}"#,
        ))
        .expect("the reference resolves");
    assert_eq!(single_url(&runtime, AlertType::LlmTooSlow), WEBHOOK_URL);
}

#[test]
fn a_missing_webhook_variable_leaves_the_map_unchanged() {
    let fixture = Fixture::new(&[]);
    let runtime = fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alert_to_webhook_url = Some(BTreeMap::from([(
            AlertType::LlmExceptions,
            RawWebhookUrl::Single(WEBHOOK_URL.to_owned()),
        )]));
    });
    let result = runtime.update_values(update_from(
        r#"{"alert_to_webhook_url": {"llm_exceptions": "os.environ/ABSENT"}}"#,
    ));
    let Err(error) = result else {
        panic!("a missing webhook variable fails the update");
    };
    let AlertRuntimeError::Config(ConfigError::MissingEnvironment { variable, .. }) = error else {
        panic!("a missing webhook variable is a configuration error");
    };
    assert_eq!(variable, "ABSENT");
    assert_eq!(single_url(&runtime, AlertType::LlmExceptions), WEBHOOK_URL);
    assert_eq!(webhook_count(&runtime), 1);
}

#[test]
fn a_failed_webhook_update_keeps_the_earlier_changes_and_flush_requests() {
    let fixture = Fixture::new(&[("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600")]);
    let runtime = fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alerting = Some(vec![AlertDestination::Slack]);
        options.alerting_args = args(111, false);
        options.alert_to_webhook_url = Some(BTreeMap::from([(
            AlertType::LlmExceptions,
            RawWebhookUrl::Single(WEBHOOK_URL.to_owned()),
        )]));
    });
    let result = runtime.update_values(update_from(
        r#"{"alerting": [], "alerting_threshold_seconds": 5.0, "alert_types": ["llm_too_slow"], "alerting_args": {"budget_alert_ttl": 222, "log_to_console": true}, "alert_type_config": {"budget_alerts": {"digest": true}}, "alert_to_webhook_url": {"llm_exceptions": "os.environ/ABSENT"}}"#,
    ));
    let Err(error) = result else {
        panic!("the missing webhook variable fails the update");
    };
    assert!(matches!(
        error,
        AlertRuntimeError::Config(ConfigError::MissingEnvironment { .. })
    ));
    let snapshot = runtime.snapshot();
    assert_eq!(snapshot.settings.alerting, Some(Vec::new()));
    assert!(snapshot.settings.alerting_threshold_seconds.to_bits() == 5.0_f64.to_bits());
    assert_eq!(snapshot.settings.alert_types, vec![AlertType::LlmTooSlow]);
    assert_eq!(snapshot.settings.alerting_args.budget_alert_ttl, 222);
    assert!(snapshot.settings.alerting_args.log_to_console);
    assert_eq!(
        snapshot
            .settings
            .alert_type_config
            .get(&AlertType::BudgetAlerts),
        Some(&AlertTypeConfig {
            digest: true,
            digest_interval: 86_400,
        })
    );
    assert!(
        snapshot
            .delivery
            .digests
            .digest_enabled(AlertType::BudgetAlerts)
    );
    assert_eq!(single_url(&runtime, AlertType::LlmExceptions), WEBHOOK_URL);
    assert_eq!(fixture.tasks.len(), 1);
}

#[test]
fn a_supplied_router_replaces_the_stored_handle() {
    let fixture = Fixture::new(&[]);
    let runtime = fixture.runtime(FakeDelivery::answering(200));
    let views = Arc::new(RouterViews {
        handle: Arc::new(RouterHandle::new(None)),
    });
    let update = RuntimeUpdate {
        alerting: None,
        alerting_threshold_seconds: None,
        alert_types: None,
        alerting_args: None,
        alert_type_config: None,
        alert_to_webhook_url: None,
        router: Some(Arc::clone(&views)),
    };
    runtime
        .update_values(update)
        .expect("the router handle updates");
    let stored = runtime
        .snapshot()
        .settings
        .router
        .expect("the supplied router is stored");
    assert!(Arc::ptr_eq(&stored, &views));
}

#[test]
fn a_failed_args_update_keeps_the_old_args_and_the_earlier_flush_request() {
    let fixture = Fixture::new(&[("DEFAULT_FLUSH_INTERVAL_SECONDS", "3600")]);
    let runtime = fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alerting = Some(vec![AlertDestination::Slack]);
        options.alerting_args = args(111, true);
    });
    let result = runtime.update_values(update_from(
        r#"{"alerting": [], "alerting_args": {"user_spend_check_interval": 1}}"#,
    ));
    let Err(error) = result else {
        panic!("an out-of-range args field fails the update");
    };
    let AlertRuntimeError::Config(ConfigError::InvalidScalar { path, .. }) = error else {
        panic!("an out-of-range args field is an invalid scalar");
    };
    assert_eq!(
        path,
        "general_settings.alerting_args.user_spend_check_interval"
    );
    let snapshot = runtime.snapshot();
    assert_eq!(snapshot.settings.alerting, Some(Vec::new()));
    assert_eq!(snapshot.settings.alerting_args, args(111, true));
    assert_eq!(fixture.tasks.len(), 1);
}
