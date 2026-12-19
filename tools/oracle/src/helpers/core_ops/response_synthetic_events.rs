use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;
use tokio::runtime::Builder;

mod probes;
mod support;
mod tests;

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    Build { rows: Vec<support::Row> },
    Terminal { rows: Vec<support::Row> },
    Stamp { rows: Vec<support::Row> },
    Copy { rows: Vec<support::Row> },
    Dump { rows: Vec<support::Row> },
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        match input {
            Input::Build { rows } => {
                runtime.block_on(support::rows_answer(rows, support::RowAnswer::Build))
            }
            Input::Terminal { rows } => {
                runtime.block_on(support::rows_answer(rows, support::RowAnswer::Terminal))
            }
            Input::Stamp { rows } => {
                runtime.block_on(support::rows_answer(rows, support::RowAnswer::Stamp))
            }
            Input::Copy { rows } => support::rows_answer_sync(rows, support::copy_answer),
            Input::Dump { rows } => support::rows_answer_sync(rows, support::dump_answer),
        }
    }
}
