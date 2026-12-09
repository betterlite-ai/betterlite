mod inputs;
mod run;
mod support;

use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

use inputs::Input;
use support::build_runtime;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        build_runtime()?.block_on(run::drive(input))
    }
}
