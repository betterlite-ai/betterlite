mod fakes;
mod input;
mod run;
mod wire;

use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

use self::input::Input;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        run::exec(input)
    }
}
