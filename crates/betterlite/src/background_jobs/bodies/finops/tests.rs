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
    let accepted = Memberships::from_yaml(&settings, true);
    assert_eq!(accepted.vantage_lists(), [event, asynchronous]);
    assert!(accepted.requested);
    settings.max_callbacks = 15;
    let full = Memberships::from_yaml(&settings, true);
    assert_eq!(full.vantage_lists(), [asynchronous]);
    settings.max_callbacks = 0;
    let zero = Memberships::from_yaml(&settings, true);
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
    let slots = Memberships::from_yaml(&settings, true);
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
    let bare = Memberships::from_yaml(&callbacks(14), false);
    let routed = Memberships::from_yaml(&callbacks(14), true);
    assert!(bare.has_room(list));
    assert!(!routed.has_room(list));
}

#[test]
fn router_and_proxy_take_slots() {
    let routed = Memberships::from_yaml(&callbacks(14), true);
    assert!(routed.has_room(CallbackList::Callbacks));
    let capped = Memberships::from_yaml(&callbacks(13), true);
    assert!(!capped.has_room(CallbackList::Callbacks));
    let cost = (
        CallbackList::AsyncSuccessCallback,
        logger_entry("_ProxyDBLogger"),
    );
    let limited = Memberships::from_yaml(&callbacks(1), false);
    assert!(limited.entries.contains(&cost));
    let router_only = Memberships::from_yaml(&callbacks(1), true);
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
    let slots = Memberships::from_yaml(&settings, false);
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
    let slots = Memberships::from_yaml(&settings, true);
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
    let slots = Memberships::from_yaml(&settings, false);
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
