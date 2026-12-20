use betterlite_oracle_helper_api::entry_point::EntryPoint;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(crate) text: String,
    pub(crate) steps: Vec<EntryPoint>,
}
