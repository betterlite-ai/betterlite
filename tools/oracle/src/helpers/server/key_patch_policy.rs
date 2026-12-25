mod answer;
#[path = "key_patch_policy/fixtures/grants.rs"]
mod grants;
#[path = "key_patch_policy/fixtures/script.rs"]
mod script;
mod types;

use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use tokio::runtime::Builder;

use self::types::Input;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        runtime.block_on(answer::answer(input))
    }
}
