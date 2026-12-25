use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
#[path = "b828/fixtures/input.rs"]
mod input;
#[path = "b828/fixtures/output.rs"]
mod output;
pub(crate) struct Op;
impl Helper for Op {
    type Input = input::Input;
    fn run(input: &Self::Input) -> HelperResult {
        output::answer(input)
    }
}
