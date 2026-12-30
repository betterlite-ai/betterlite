use betterlite_config::sections::ui_session_cleanup::Settings;

use crate::jobs::interval::{Registration, ScheduledJob, SetupError, register};
use crate::key_regenerate::tests::log_capture::capture;
use crate::ui_session_cleanup::registration::CLEANUP_NAMES;

fn cleanup_job(settings: Settings, has_database: bool) -> ScheduledJob {
    ScheduledJob {
        names: &CLEANUP_NAMES,
        enabled: settings.enabled,
        interval_seconds: settings.interval_seconds,
        has_database,
    }
}

fn enabled(interval_seconds: i64) -> Settings {
    Settings {
        enabled: true,
        interval_seconds,
        batch_size: 1000,
    }
}

#[test]
fn registration_disabled_logs_how_to_enable() {
    let (logs, _guard) = capture(tracing::Level::DEBUG);
    let outcome = register(&cleanup_job(Settings::default(), true));
    assert!(matches!(outcome, Registration::Disabled));
    let text = logs.contents();
    assert!(text.contains("expired_ui_session_key_cleanup_enabled: false"));
    assert!(text.contains(
        "Expired UI session key cleanup disabled (set LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_ENABLED=true to enable)"
    ));
}

#[test]
fn registration_without_a_database_warns() {
    let (logs, _guard) = capture(tracing::Level::WARN);
    let outcome = register(&cleanup_job(enabled(86400), false));
    assert!(matches!(outcome, Registration::MissingDatabase));
    assert!(
        logs.contents()
            .contains("Expired UI session key cleanup enabled but prisma_client not available")
    );
}

#[test]
fn registration_with_a_zero_interval_fails_setup() {
    let (logs, _guard) = capture(tracing::Level::WARN);
    let outcome = register(&cleanup_job(enabled(0), true));
    let Registration::Failed(SetupError::Interval { seconds }) = outcome else {
        panic!("a zero interval must fail setup, got another registration");
    };
    assert_eq!(seconds, 0);
    assert!(
        logs.contents()
            .contains("Failed to setup expired UI session key cleanup job")
    );
}

#[test]
fn registration_schedules_with_the_interval() {
    let (logs, _guard) = capture(tracing::Level::DEBUG);
    let outcome = register(&cleanup_job(enabled(3600), true));
    assert!(matches!(outcome, Registration::Ready));
    let text = logs.contents();
    assert!(text.contains("expired_ui_session_key_cleanup_enabled: true"));
    assert!(text.contains(
        "Expired UI session key cleanup background job scheduled every 3600 seconds (LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_ENABLED=true)"
    ));
}
