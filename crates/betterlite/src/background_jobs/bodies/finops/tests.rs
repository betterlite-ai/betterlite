#![cfg(test)]

mod engines;
mod loggers;
mod support;

use std::collections::BTreeMap;

use betterlite_config::sections::Section as _;
use betterlite_config::sections::callback_settings::{Raw, Settings};
use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_server_spend::finops::vantage::store::VantageCallbackList;
use rstest::rstest;

use super::{ExportCallbacks, Memberships, logger_entry};
use crate::deployment_sync::callbacks::{CallbackEntry, CallbackList, PendingLoggers};

impl From<Vec<String>> for ExportCallbacks {
    fn from(names: Vec<String>) -> Self {
        let mut settings = SettingsStore::from(Section::LitellmSettings);
        settings.load_yaml(BTreeMap::from([(
            "callbacks".to_owned(),
            JsonValue::from(names),
        )]));
        Self::resolve(&settings)
    }
}

fn callbacks(limit: usize) -> Settings {
    Settings {
        callbacks: Vec::new(),
        success_callback: Vec::new(),
        failure_callback: Vec::new(),
        callback_settings: BTreeMap::new(),
        max_callbacks: limit,
    }
}

// proxy_server.py:5337-5339 and utils.py:607-617 pair each requested event with its async list.
#[rstest]
#[case::success(true, VantageCallbackList::Success, VantageCallbackList::AsyncSuccess)]
#[case::failure(false, VantageCallbackList::Failure, VantageCallbackList::AsyncFailure)]
fn event_specific_lists(
    #[case] success: bool,
    #[case] event: VantageCallbackList,
    #[case] asynchronous: VantageCallbackList,
) {
    let mut settings = callbacks(16);
    let names = if success {
        &mut settings.success_callback
    } else {
        &mut settings.failure_callback
    };
    names.push("vantage".to_owned());
    // The router and the thirteen proxy loggers are already present when the name expands.
    let accepted = Memberships::from_yaml(&settings, Some(&[]));
    assert_eq!(accepted.vantage_lists(), [event, asynchronous]);
    assert!(accepted.requested);
    settings.max_callbacks = 15;
    let full = Memberships::from_yaml(&settings, Some(&[]));
    assert_eq!(full.vantage_lists(), [asynchronous]);
    settings.max_callbacks = 0;
    let zero = Memberships::from_yaml(&settings, Some(&[]));
    assert!(zero.vantage_lists().is_empty());
    assert!(!zero.requested);
}

#[test]
fn both_event_names_convert() {
    let mut settings = callbacks(16);
    settings.success_callback = vec!["vantage".to_owned(), "vantage".to_owned()];
    settings
        .failure_callback
        .clone_from(&settings.success_callback);
    let slots = Memberships::from_yaml(&settings, Some(&[]));
    assert_eq!(
        slots.vantage_lists(),
        [
            VantageCallbackList::Success,
            VantageCallbackList::AsyncSuccess,
            VantageCallbackList::Failure,
            VantageCallbackList::AsyncFailure,
        ]
    );
    assert!(
        slots
            .entries
            .iter()
            .all(|(_, item)| !matches!(item, CallbackEntry::Name(_)))
    );
}

#[rstest]
#[case::success(CallbackList::SuccessCallback)]
#[case::failure(CallbackList::FailureCallback)]
#[case::async_success(CallbackList::AsyncSuccessCallback)]
#[case::async_failure(CallbackList::AsyncFailureCallback)]
fn router_fills_last_event_slot(#[case] list: CallbackList) {
    let bare = Memberships::from_yaml(&callbacks(14), None);
    let routed = Memberships::from_yaml(&callbacks(14), Some(&[]));
    assert!(bare.has_room(list));
    assert!(!routed.has_room(list));
}

#[test]
fn router_and_proxy_take_slots() {
    let routed = Memberships::from_yaml(&callbacks(14), Some(&[]));
    assert!(routed.has_room(CallbackList::Callbacks));
    let capped = Memberships::from_yaml(&callbacks(13), Some(&[]));
    assert!(!capped.has_room(CallbackList::Callbacks));
    let cost = (
        CallbackList::AsyncSuccessCallback,
        logger_entry("_ProxyDBLogger"),
    );
    let limited = Memberships::from_yaml(&callbacks(1), None);
    assert!(limited.entries.contains(&cost));
    let router_only = Memberships::from_yaml(&callbacks(1), Some(&[]));
    assert!(!router_only.entries.contains(&cost));
}

#[rstest]
#[case::general("callbacks", true)]
#[case::event("success_callback", false)]
fn generic_takes_its_own_slot(#[case] key: &str, #[case] general: bool) {
    let source = format!(
        "callback_settings:
  vantage:
    callback_type: generic_api
    endpoint: http://127.0.0.1:1/events
    headers: {{}}
litellm_settings:
  {key}: [vantage]"
    );
    let (raw, _) = Raw::parse(&source).unwrap();
    let settings = raw.convert(&BTreeMap::new()).unwrap();
    let slots = Memberships::from_yaml(&settings, None);
    assert!(!slots.requested);
    assert!(slots.vantage_lists().is_empty());
    let generic = logger_entry("generic_api/vantage");
    assert!(
        slots
            .entries
            .contains(&(CallbackList::SuccessCallback, generic.clone()))
    );
    assert_eq!(
        slots
            .entries
            .contains(&(CallbackList::AsyncSuccessCallback, generic.clone())),
        general
    );
    assert_eq!(
        slots.entries.contains(&(CallbackList::Callbacks, generic)),
        general
    );
}

#[test]
fn async_names_stay_unexpanded() {
    let mut settings = callbacks(100);
    settings.success_callback = vec!["openmeter".to_owned(), "dynamodb".to_owned()];
    settings.failure_callback = vec!["openmeter".to_owned()];
    let lists = Memberships::from_yaml(&settings, Some(&[]));
    let strings: Vec<_> = lists
        .entries
        .iter()
        .filter_map(|(list, entry)| match entry {
            CallbackEntry::Name(name) => Some((*list, name.as_str())),
            CallbackEntry::Logger(_) => None,
        })
        .collect();
    assert_eq!(
        strings,
        [
            (CallbackList::AsyncSuccessCallback, "openmeter"),
            (CallbackList::AsyncSuccessCallback, "dynamodb"),
        ]
    );
    assert!(
        lists
            .entries
            .contains(&(CallbackList::FailureCallback, logger_entry("openmeter")))
    );
    assert!(
        !lists
            .entries
            .contains(&(CallbackList::SuccessCallback, logger_entry("openmeter")))
    );
}

#[rstest]
#[case::same("", true)]
#[case::headers("headers: {X-Token: different}", true)]
#[case::event_types("event_types: [llm_api_success]", true)]
#[case::delay("retry_delay: 2.5", true)]
#[case::format_default("log_format: json_array", true)]
#[case::format("log_format: single", false)]
#[case::retries("max_retries: 1", false)]
#[case::timeout("timeout: 3", false)]
#[case::fractional_timeout("timeout: 2.5", true)]
#[case::float_timeout("timeout: 3.0", true)]
#[case::endpoint("endpoint: http://127.0.0.1:2", false)]
fn aliases_share_event_slots(#[case] field: &str, #[case] same: bool) {
    let mut extra = BTreeMap::from([("headers", "{}"), ("endpoint", "http://127.0.0.1:1")]);
    if let Some((key, value)) = field.split_once(": ") {
        extra.insert(key, value);
    }
    let fields = extra
        .iter()
        .map(|(key, value)| format!("    {key}: {value}"))
        .collect::<Vec<_>>()
        .join("\n");
    let source = format!(
        "callback_settings:
  west:
    callback_type: generic_api
    endpoint: http://127.0.0.1:1
    headers: {{}}
  east:
    callback_type: generic_api
{fields}
litellm_settings:
  callbacks: [west, east]"
    );
    let (raw, _) = Raw::parse(&source).unwrap();
    let env = BTreeMap::from([("LITELLM_MAX_CALLBACKS".to_owned(), "16".to_owned())]);
    let settings = raw.convert(&env).unwrap();
    let slots = Memberships::from_yaml(&settings, Some(&[]));
    assert_eq!(
        slots
            .entries
            .iter()
            .filter(|(list, _)| *list == CallbackList::Callbacks)
            .count(),
        15
    );
    assert_eq!(slots.has_room(CallbackList::SuccessCallback), same);
    assert_eq!(slots.has_room(CallbackList::AsyncSuccessCallback), same);
}

#[test]
fn pending_slots_are_independent() {
    let focus = logger_entry("focus");
    let other = logger_entry("mavvrik");
    let slots = PendingLoggers::default();
    let present = (CallbackList::SuccessCallback, focus.clone());
    let keep = [
        (CallbackList::AsyncSuccessCallback, focus.clone()),
        (CallbackList::SuccessCallback, other),
    ];
    let mut after = vec![present.clone()];
    after.extend_from_slice(&keep);
    slots.record(&after, &[]);
    assert_eq!(slots.merged(vec![present]), after);
    slots.remove(CallbackList::SuccessCallback, &focus);
    assert_eq!(slots.merged(Vec::new()), keep);
}

#[test]
fn rejected_name_never_expands() {
    let mut settings = callbacks(1);
    settings.success_callback = vec!["plain".to_owned(), "vantage".to_owned()];
    let slots = Memberships::from_yaml(&settings, Some(&[]));
    assert!(slots.vantage_lists().is_empty());
    assert!(!slots.requested);
    assert!(slots.entries.contains(&(
        CallbackList::SuccessCallback,
        CallbackEntry::Name("plain".to_owned())
    )));
}

#[test]
fn yaml_overlapping_lists() {
    let mut settings = callbacks(15);
    settings.callbacks = vec!["vantage".to_owned(), "vantage".to_owned()];
    settings.success_callback = vec!["vantage".to_owned()];
    settings.failure_callback = vec!["focus".to_owned()];
    let slots = Memberships::from_yaml(&settings, None);
    assert_eq!(
        slots.vantage_lists(),
        [
            VantageCallbackList::Callbacks,
            VantageCallbackList::Success,
            VantageCallbackList::AsyncSuccess,
            VantageCallbackList::Failure,
            VantageCallbackList::AsyncFailure,
        ]
    );
    assert!(slots.has_room(CallbackList::Callbacks));
    assert!(slots.entries.contains(&(
        CallbackList::SuccessCallback,
        CallbackEntry::Name("vantage".to_owned())
    )));
    assert!(
        !slots
            .entries
            .contains(&(CallbackList::FailureCallback, logger_entry("focus")))
    );
    assert!(
        slots
            .entries
            .contains(&(CallbackList::AsyncFailureCallback, logger_entry("focus")))
    );
    assert!(!slots.entries.contains(&(
        CallbackList::FailureCallback,
        CallbackEntry::Name("focus".to_owned())
    )));
}
