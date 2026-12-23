use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;

use crate::generic_guardrail_contracts::StreamingTransformMode;
use crate::guardrail_translation::StreamingScanKey;

pub const STREAMING_SAMPLING_RATE: &str = "streaming_sampling_rate";
pub const STREAMING_END_OF_STREAM_ONLY: &str = "streaming_end_of_stream_only";
pub const STREAMING_TRANSFORM_MODE: &str = "streaming_transform_mode";
// ast-grep-ignore: no-long-names
pub const STREAMING_BUFFER_UNTIL_MODERATED: &str = "streaming_buffer_until_moderated";
// ast-grep-ignore: no-long-names
pub const STREAMING_BUFFER_RELEASE_ON_SCAN: &str = "streaming_buffer_release_on_scan";

// the guardrail attribute carries the mode's snake_case name, as LiteLLM stores it
#[must_use]
pub fn transform_mode_value(mode: StreamingTransformMode) -> GuardrailValue {
    match mode {
        StreamingTransformMode::BlockOnly => GuardrailValue::Text("block_only".to_owned()),
        StreamingTransformMode::IncrementalDiff => {
            GuardrailValue::Text("incremental_diff".to_owned())
        }
    }
}

// later source wins, and a present key with a null value still wins, like dict.get(name, previous)
#[must_use]
pub fn resolve_streaming_flag(
    attribute: Option<&GuardrailValue>,
    guardrail_config: Option<&BTreeMap<String, GuardrailValue>>,
    optional_params: &BTreeMap<String, GuardrailValue>,
    name: &str,
    default: &GuardrailValue,
) -> GuardrailValue {
    let sources = [
        attribute,
        guardrail_config.and_then(|config| config.get(name)),
        optional_params.get(name),
    ];
    let mut resolved = default.clone();
    for source in sources.into_iter().flatten() {
        resolved = source.clone();
    }
    resolved
}

#[must_use]
pub fn is_redundant_scan(
    scan_key: Option<&StreamingScanKey>,
    last_scan_key: Option<&StreamingScanKey>,
) -> bool {
    let Some(given) = scan_key else {
        return false;
    };
    last_scan_key == Some(given) || given.has_nothing_to_scan()
}
