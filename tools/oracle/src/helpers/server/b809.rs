use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

#[path = "b809/fixtures/input.rs"]
mod input;
#[path = "b809/fixtures/output.rs"]
mod output;

use self::input::Input;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        output::answer(input)
    }
}
