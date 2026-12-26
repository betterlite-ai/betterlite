use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_ops::json_merge_patch::apply_json_merge_patch;
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) struct Op;

// The case names the depths, so the deep patch is built here rather than in the case file's YAML.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    depths: Vec<u32>,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let mut results = Vec::with_capacity(input.depths.len());
        for depth in &input.depths {
            let mut patch = json!(1_u32);
            for _ in 0..*depth {
                patch = json!({"a": patch});
            }
            let error = match apply_json_merge_patch(&Value::Null, &patch) {
                Ok(_merged) => Value::Null,
                Err(error) => Value::String(error.to_string()),
            };
            results.push(json!({"depth": depth, "error": error}));
        }
        Ok(json!({"results": results}))
    }
}
