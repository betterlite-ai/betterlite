use std::fmt::Display;
use std::sync::{Arc, Mutex};

use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::user_bulk_create::fixtures::types::Input;
use betterlite_server_management::user_bulk_create::fixtures::world::{State, World};
use tokio::runtime::Builder;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let world = World {
            input: input.clone(),
            state: Arc::new(Mutex::new(State::default())),
            database: None,
        };
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(runtime_error)?;
        let answer = runtime.block_on(world.run()).map_err(runtime_error)?;
        serde_json::to_value(answer).or_value_error()
    }
}

fn runtime_error<E>(error: E) -> Box<HelperError>
where
    E: Display,
{
    Box::new(HelperError {
        class: "RuntimeError".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}
