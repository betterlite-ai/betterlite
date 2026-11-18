use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::scim_directory_reads::filter::parse_scim_eq_filter;
use serde::{Deserialize, Serialize};

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    filter: String,
}

#[derive(Serialize)]
struct Answer<'parsed> {
    attribute: &'parsed str,
    value: &'parsed str,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let parsed = parse_scim_eq_filter(&input.filter);
        let answer = parsed.as_ref().map(|parsed| Answer {
            attribute: parsed.attribute.as_str(),
            value: parsed.value.as_str(),
        });
        serde_json::to_value(answer).or_value_error()
    }
}
