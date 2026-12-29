#![cfg(test)]

mod engines;
mod loggers;
mod support;

use std::collections::BTreeMap;

use betterlite_config::sections::settings::{DbRow, JsonValue, Section, SettingsStore};
use betterlite_server_spend::finops::vantage::store::VantageCallbackList;
use rstest::rstest;

use super::ExportCallbacks;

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
    settings.apply_db_row(
        DbRow::LitellmSettings,
        BTreeMap::from([(key.to_owned(), entries)]),
    );
    let callbacks = ExportCallbacks::resolve(&settings);
    assert_eq!(callbacks.vantage, [event, asynchronous]);
}
