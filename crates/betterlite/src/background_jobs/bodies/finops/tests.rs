#![cfg(test)]

mod admission;
mod engines;
mod loggers;
mod startup;
mod support;

use std::collections::BTreeMap;

use betterlite_config::sections::Section as _;
use betterlite_config::sections::callback_settings::Raw;
use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_server_spend::finops::vantage::store::VantageCallbackList;
use rstest::rstest;

use super::{ExportCallbacks, vantage_lists};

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
    let source = format!("litellm_settings:\n  {key}: [vantage, vantage]");
    let (raw, _) = Raw::parse(&source).unwrap();
    let settings = raw.convert(&BTreeMap::new()).unwrap();
    assert_eq!(vantage_lists(&settings), [event, asynchronous]);
}

#[test]
fn yaml_overlapping_lists() {
    let source = "litellm_settings:
  callbacks: [vantage, vantage]
  success_callback: [vantage]
  failure_callback: [focus]";
    let (raw, _) = Raw::parse(source).unwrap();
    let settings = raw.convert(&BTreeMap::new()).unwrap();
    assert_eq!(
        vantage_lists(&settings),
        [
            VantageCallbackList::Callbacks,
            VantageCallbackList::Success,
            VantageCallbackList::AsyncSuccess,
            VantageCallbackList::Failure,
            VantageCallbackList::AsyncFailure,
        ]
    );
}
