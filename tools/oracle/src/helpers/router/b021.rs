use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

use crate::router_probes::automatic_router_pipeline::{Script, execute};

pub(crate) struct Op;

impl Helper for Op {
    type Input = Script;

    fn run(input: &Self::Input) -> HelperResult {
        let trace = execute(input).or_value_error()?;
        serde_json::to_value(trace).or_value_error()
    }
}
