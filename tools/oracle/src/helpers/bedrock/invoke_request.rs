use std::fmt::Display;

use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

mod constructors;
mod fixture;
mod input;
mod stubs;
mod tests;
mod transform;

pub(crate) struct Op;

impl Helper for Op {
    type Input = input::Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            input::Input::Transform(case) => transform::transform_case(case),
            input::Input::Constructors(case) => constructors::constructors_case(case),
        }
    }
}

pub(super) fn failure<E>(error: E) -> Box<HelperError>
where
    E: Display,
{
    Box::new(HelperError {
        class: "BedrockInvokeRequest".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}
