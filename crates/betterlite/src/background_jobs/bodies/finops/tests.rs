#![cfg(test)]

mod engines;
mod loggers;
mod support;

use std::collections::BTreeMap;

use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_server_spend::finops::vantage::store::VantageCallbackList;
use rstest::rstest;

use super::{ExportCallbacks, Memberships, logger_entry};
use crate::deployment_sync::callbacks::{CallbackEntry, CallbackList};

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

// proxy_server.py:5337-5339 and utils.py:607-617 pair each requested event with its async list.
#[rstest]
#[case::success(
    "success_callback",
    VantageCallbackList::Success,
    VantageCallbackList::AsyncSuccess
)]
#[case::failure(
    "failure_callback",
    VantageCallbackList::Failure,
    VantageCallbackList::AsyncFailure
)]
fn event_specific_lists(
    #[case] key: &str,
    #[case] event: VantageCallbackList,
    #[case] asynchronous: VantageCallbackList,
) {
    let mut settings = SettingsStore::from(Section::LitellmSettings);
    let entries = JsonValue::Array(vec![JsonValue::Null, JsonValue::from("vantage")]);
    settings.load_yaml(BTreeMap::from([(key.to_owned(), entries)]));
    // The router and the thirteen proxy loggers are already present when the name expands.
    let callbacks = Memberships::from_yaml(16, &settings, true);
    assert_eq!(callbacks.vantage_lists(), [event, asynchronous]);
    assert!(callbacks.requested);
    let full = Memberships::from_yaml(15, &settings, true);
    assert_eq!(full.vantage_lists(), [asynchronous]);
    let zero = Memberships::from_yaml(0, &settings, true);
    assert!(zero.vantage_lists().is_empty());
    assert!(!zero.requested);
}

#[test]
fn both_event_names_convert() {
    let mut settings = SettingsStore::from(Section::LitellmSettings);
    let names = JsonValue::from(vec!["vantage", "vantage"]);
    settings.load_yaml(BTreeMap::from([
        ("success_callback".to_owned(), names.clone()),
        ("failure_callback".to_owned(), names),
    ]));
    let slots = Memberships::from_yaml(16, &settings, true);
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

#[test]
fn router_and_proxy_take_slots() {
    let settings = SettingsStore::from(Section::LitellmSettings);
    let bare = Memberships::from_yaml(14, &settings, false);
    let routed = Memberships::from_yaml(14, &settings, true);
    for list in [
        CallbackList::SuccessCallback,
        CallbackList::FailureCallback,
        CallbackList::AsyncSuccessCallback,
        CallbackList::AsyncFailureCallback,
    ] {
        assert!(bare.has_room(list));
        assert!(!routed.has_room(list));
    }
    assert!(routed.has_room(CallbackList::Callbacks));
    let capped = Memberships::from_yaml(13, &settings, true);
    assert!(!capped.has_room(CallbackList::Callbacks));
    let cost = logger_entry("_ProxyDBLogger");
    let limited = Memberships::from_yaml(1, &settings, false);
    assert!(
        limited
            .entries
            .contains(&(CallbackList::AsyncSuccessCallback, cost))
    );
}

#[test]
fn rejected_name_never_expands() {
    let mut settings = SettingsStore::from(Section::LitellmSettings);
    let names = JsonValue::from(vec!["plain", "vantage"]);
    settings.load_yaml(BTreeMap::from([("success_callback".to_owned(), names)]));
    let slots = Memberships::from_yaml(1, &settings, true);
    assert!(slots.vantage_lists().is_empty());
    assert!(!slots.requested);
    assert!(slots.entries.contains(&(
        CallbackList::SuccessCallback,
        CallbackEntry::Name("plain".to_owned())
    )));
}

#[test]
fn yaml_overlapping_lists() {
    let mut settings = SettingsStore::from(Section::LitellmSettings);
    settings.load_yaml(BTreeMap::from([
        (
            "callbacks".to_owned(),
            JsonValue::from(vec!["vantage", "vantage"]),
        ),
        (
            "success_callback".to_owned(),
            JsonValue::from(vec!["vantage"]),
        ),
        (
            "failure_callback".to_owned(),
            JsonValue::from(vec!["focus"]),
        ),
    ]));
    let slots = Memberships::from_yaml(15, &settings, false);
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
