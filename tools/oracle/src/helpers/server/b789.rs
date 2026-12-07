use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

#[path = "b789/fixtures/session_case.rs"]
mod session_case;
#[path = "b789/fixtures/state.rs"]
mod state;

pub(crate) struct Op;

impl Helper for Op {
    type Input = session_case::Input;

    fn run(input: &Self::Input) -> HelperResult {
        session_case::execute(input)
    }
}
