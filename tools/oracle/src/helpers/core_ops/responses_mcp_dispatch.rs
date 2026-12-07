mod input;
mod support;
mod view;

use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

use self::input::Input;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        support::run(input)
    }
}
