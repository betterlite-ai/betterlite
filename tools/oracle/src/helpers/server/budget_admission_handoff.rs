mod fixtures;
mod tests;

use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde_json::{Value, json};

use self::fixtures::{Input, answer};

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let mut answers = Vec::new();
        for call in &input.calls {
            answers.push(match answer(call) {
                Ok(value) => json!({"ok": true, "value": value}),
                Err(_failure) => json!({"ok": false}),
            });
        }
        Ok(Value::Array(answers))
    }
}
