use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;

use betterlite_context::agentic_followup_kwargs::{
    AgenticFollowupInput, AgenticKwargValue, build_agentic_followup_kwargs,
};
use betterlite_context::agentic_loop_plan::JsonMap;
use betterlite_models::decisions::Json;
use serde_json::Number;
use serde_json::value::to_raw_value;

use super::super::error::ChatCallError;
use super::super::settings::AgenticSettings;
use super::super::{
    AGENTIC_LOOP_DEPTH_KEY, AGENTIC_LOOP_FINGERPRINTS_KEY, MAX_AGENTIC_LOOPS_KEY, MESSAGES_KEY,
    MODEL_KEY,
};

const INJECTED_KEYS: [&str; 3] = [
    AGENTIC_LOOP_DEPTH_KEY,
    AGENTIC_LOOP_FINGERPRINTS_KEY,
    MAX_AGENTIC_LOOPS_KEY,
];

pub(crate) struct KwargsProjection<'call> {
    pub request_kwargs: &'call JsonMap,
    pub patch_kwargs: &'call JsonMap,
    pub params: &'call JsonMap,
    pub settings: &'call AgenticSettings,
    pub fingerprint: &'call str,
}

// B4110 picks the surviving keys and the loop counters, and the request's and the patch's raw values fill them in
pub(crate) fn projected_kwargs<Source>(
    input: &KwargsProjection<'_>,
) -> Result<JsonMap, ChatCallError<Source>>
where
    Source: Error + 'static,
{
    let request_params = request_param_names(input.params);
    let request_values = key_values(input.request_kwargs);
    let patch_values = key_values(input.patch_kwargs);
    let projection = build_agentic_followup_kwargs(&AgenticFollowupInput {
        request_kwargs: &request_values,
        patch_kwargs: &patch_values,
        request_params: &request_params,
        depth: input.settings.depth,
        max_loops: input.settings.max_loops,
        fingerprints: &input.settings.fingerprints,
        fingerprint: input.fingerprint,
    })?;
    let mut kwargs = JsonMap::new();
    for (key, value) in input.request_kwargs.iter().chain(input.patch_kwargs) {
        if projection.as_ref().contains_key(key) {
            kwargs.insert(key.clone(), value.clone());
        }
    }
    for (key, value) in projection.as_ref() {
        if INJECTED_KEYS.contains(&key.as_str()) {
            kwargs.insert(key.clone(), to_raw_value(&kwarg_json(value))?);
        }
    }
    Ok(kwargs)
}

fn request_param_names(params: &JsonMap) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = params.keys().cloned().collect();
    names.insert(MODEL_KEY.to_owned());
    names.insert(MESSAGES_KEY.to_owned());
    names
}

// a follow-up drops other interceptors' markers and the loop's private call plumbing; each loop names its own lists
pub(crate) fn filtered_kwargs(source: &JsonMap, prefixes: &[&str], names: &[&str]) -> JsonMap {
    source
        .iter()
        .filter(|(key, _)| {
            !prefixes.iter().any(|prefix| key.starts_with(prefix)) && !names.contains(&key.as_str())
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

// B4110's value type has no float variant, so it picks the keys, their precedence and the injected counters, and this module copies each surviving raw value
fn key_values(kwargs: &JsonMap) -> BTreeMap<String, AgenticKwargValue> {
    kwargs
        .keys()
        .map(|key| (key.clone(), AgenticKwargValue::Null))
        .collect()
}

fn kwarg_json(value: &AgenticKwargValue) -> Json {
    match value {
        AgenticKwargValue::Null => Json::Null,
        AgenticKwargValue::Boolean(flag) => Json::Bool(*flag),
        AgenticKwargValue::Integer(integer) => Json::Number(Number::from(*integer)),
        AgenticKwargValue::Text(text) => Json::Text(text.clone()),
        AgenticKwargValue::Array(items) => Json::List(items.iter().map(kwarg_json).collect()),
        AgenticKwargValue::Object(entries) => Json::Object(
            entries
                .iter()
                .map(|(key, inner)| (key.clone(), kwarg_json(inner)))
                .collect(),
        ),
    }
}
