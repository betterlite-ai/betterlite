use std::collections::BTreeMap;

use betterlite_config::collector::TracebackPolicy;
use rstest::rstest;
use tempfile::TempDir;
use tokio::sync::watch;

use super::port::{CONFIG, port};
use super::support::{RecordingInstaller, database, json_value, write_config};
use crate::config_boot::test_support::capture_logs;
use crate::db_config_overlay::tracebacks::{TRACEBACKS_VARIABLE, follow_tracebacks};

const WARNING: &str = "LITELLM_SUPPRESS_SPEND_LOG_TRACEBACKS is not a bool";

#[rstest]
#[case::true_suppresses(Some("true"), true)]
#[case::on_suppresses(Some("on"), true)]
#[case::false_keeps_them(Some("false"), false)]
#[case::absent_keeps_them(None, false)]
fn follow_tracebacks_sends_what_the_map_gives(#[case] value: Option<&str>, #[case] suppress: bool) {
    let sender = watch::Sender::new(TracebackPolicy {
        suppress: !suppress,
    });
    let mut receiver = sender.subscribe();
    let environment: BTreeMap<String, String> = value
        .map(|text| (TRACEBACKS_VARIABLE.to_owned(), text.to_owned()))
        .into_iter()
        .collect();
    follow_tracebacks(&sender, &environment);
    assert!(receiver.has_changed().unwrap());
    assert_eq!(receiver.borrow_and_update().suppress, suppress);
}

// str_to_bool reads "maybe" as False, so the tracebacks stay on and the warning names the variable
#[test]
fn follow_tracebacks_warns_on_an_unparsed_value() {
    let (logs, _guard) = capture_logs();
    let sender = watch::Sender::new(TracebackPolicy { suppress: true });
    let mut receiver = sender.subscribe();
    let environment = BTreeMap::from([(TRACEBACKS_VARIABLE.to_owned(), "maybe".to_owned())]);
    follow_tracebacks(&sender, &environment);
    assert!(receiver.has_changed().unwrap());
    assert!(!receiver.borrow_and_update().suppress);
    assert!(logs.contents().contains(WARNING));
}

#[rstest]
#[case::true_suppresses("true", true)]
#[case::false_keeps_them("false", false)]
#[tokio::test]
async fn follow_tracebacks_after_an_overlay_reload(#[case] stored: &str, #[case] suppress: bool) {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), CONFIG);
    let variables = json_value(&format!(r#"{{"{TRACEBACKS_VARIABLE}": "{stored}"}}"#));
    let rows = database(&[("environment_variables", variables)]);
    let served = port(&path, Some(rows), RecordingInstaller::default());
    served.tracebacks.send_replace(TracebackPolicy {
        suppress: !suppress,
    });
    let mut receiver = served.tracebacks.subscribe();
    served.overlay.reload_config().await.unwrap();
    assert!(receiver.has_changed().unwrap());
    assert_eq!(receiver.borrow_and_update().suppress, suppress);
}
