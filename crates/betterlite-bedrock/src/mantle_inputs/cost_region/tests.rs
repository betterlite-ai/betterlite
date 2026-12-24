#![cfg(test)]

use betterlite_core::cost::recording::MantleRegionResolver as _;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use super::MantleRegions;
use crate::mantle_inputs::records::MantleGlobals;

fn params(pairs: &[(&str, Json)]) -> IndexMap<String, Json> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

#[test]
fn a_mantle_api_base_host_names_its_region() {
    let globals = MantleGlobals::default();
    let regions = MantleRegions { globals: &globals };
    let litellm_params = params(&[(
        "api_base",
        text("https://bedrock-mantle.eu-west-1.api.aws/v1"),
    )]);
    assert_eq!(regions.region(&litellm_params).unwrap(), "eu-west-1");
}

#[test]
fn the_call_region_name_wins_over_the_api_base() {
    let globals = MantleGlobals::default();
    let regions = MantleRegions { globals: &globals };
    let litellm_params = params(&[
        ("aws_region_name", text("ap-south-1")),
        (
            "api_base",
            text("https://bedrock-mantle.eu-west-1.api.aws/v1"),
        ),
    ]);
    assert_eq!(regions.region(&litellm_params).unwrap(), "ap-south-1");
}

#[rstest]
#[case::absent(Vec::new())]
#[case::not_text(vec![("aws_region_name", Json::Bool(true)), ("api_base", Json::Null)])]
fn without_call_values_the_globals_name_the_region(#[case] pairs: Vec<(&str, Json)>) {
    let globals = MantleGlobals {
        mantle_api_key: None,
        mantle_api_base: None,
        mantle_region: None,
        aws_bearer_token: None,
        aws_region_name: Some("us-west-2".to_owned()),
        aws_region: None,
    };
    let regions = MantleRegions { globals: &globals };
    assert_eq!(regions.region(&params(&pairs)).unwrap(), "us-west-2");
}
