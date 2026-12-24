use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

mod fixtures;

pub(crate) struct Op;

impl Helper for Op {
    type Input = fixtures::input::Input;

    fn run(input: &Self::Input) -> HelperResult {
        fixtures::answer::answer(input)
    }
}
