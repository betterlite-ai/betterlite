mod answer;
mod types;

use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

use self::types::Input;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        answer::answer(input)
    }
}
