use betterlite_config::sections::content_filter_records::BlockedWord;
use betterlite_guardrails::blocked_word_lookup::check_blocked_words;
use betterlite_guardrails::content_filter_guard::build::blocked_word_map;
use serde::Deserialize;
use serde_json::{Value, json};

use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    blocked_words: Vec<BlockedWord>,
    text: String,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let table = blocked_word_map(&input.blocked_words, None).or_value_error()?;
        Ok(
            check_blocked_words(&table, &input.text).map_or(Value::Null, |found| {
                json!({
                    "keyword": found.keyword,
                    "action": found.action,
                    "description": found.description,
                })
            }),
        )
    }
}
