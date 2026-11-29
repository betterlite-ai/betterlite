#![expect(
    clippy::disallowed_types,
    reason = "The request map is opaque JSON the hook annotates without modelling every provider field"
)]

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_openai::openai_base_config::Object;
use indexmap::IndexMap;
use serde_json::{Map, Value};

use crate::api::skills::continuation::request::{RequestMetadata, SkillsRequestData};
use crate::api::skills::hook::execution::SkillFiles;

pub const SKILLS_STATE_KEY: &str = "_litellm_skills_state";
pub const CODE_EXECUTION_ENABLED_KEY: &str = "_litellm_code_execution_enabled";
pub const SKILL_FILES_KEY: &str = "_skill_files";

const MODEL_KEY: &str = "model";
const MESSAGES_KEY: &str = "messages";
const TOOLS_KEY: &str = "tools";
const MAX_TOKENS_KEY: &str = "max_tokens";

#[must_use]
pub fn skills_request_data(request: &Object, skills: RequestMetadata) -> SkillsRequestData {
    SkillsRequestData {
        model: request
            .get(MODEL_KEY)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        messages: array_field(request, MESSAGES_KEY),
        tools: array_field(request, TOOLS_KEY),
        max_tokens: request.get(MAX_TOKENS_KEY).and_then(Value::as_u64),
        skills,
    }
}

pub(crate) fn store_skills_state(request: &mut Object, skills: &RequestMetadata) {
    if skills.skill_files.is_empty() {
        request.remove(SKILLS_STATE_KEY);
        return;
    }
    request.insert(
        SKILLS_STATE_KEY.to_owned(),
        Value::Object(skills_state_fields(skills)),
    );
}

// The state's JSON form, the shape the oracle answers where LiteLLM leaves it in litellm_metadata
#[must_use]
pub fn skills_state_fields(skills: &RequestMetadata) -> Map<String, Value> {
    let mut state = Map::new();
    state.insert(
        CODE_EXECUTION_ENABLED_KEY.to_owned(),
        Value::Bool(skills.code_execution_enabled),
    );
    state.insert(
        SKILL_FILES_KEY.to_owned(),
        Value::Object(files_json(&skills.skill_files)),
    );
    state
}

// A forged or damaged state decodes to the default, so the post-call never runs on a client's flag
#[must_use]
pub fn stored_skills_state(request: &Object) -> RequestMetadata {
    let Some(state) = request.get(SKILLS_STATE_KEY).and_then(Value::as_object) else {
        return RequestMetadata::default();
    };
    let code_execution_enabled = state
        .get(CODE_EXECUTION_ENABLED_KEY)
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let skill_files = state
        .get(SKILL_FILES_KEY)
        .and_then(Value::as_object)
        .map_or_else(IndexMap::new, decoded_files);
    RequestMetadata {
        code_execution_enabled,
        skill_files,
    }
}

fn array_field(request: &Object, key: &str) -> Vec<Value> {
    request
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn files_json(files: &IndexMap<String, SkillFiles>) -> Map<String, Value> {
    let mut encoded_files = Map::new();
    for (skill_id, paths) in files {
        let mut encoded_paths = Map::new();
        for (path, bytes) in paths {
            encoded_paths.insert(path.clone(), Value::String(STANDARD.encode(bytes)));
        }
        encoded_files.insert(skill_id.clone(), Value::Object(encoded_paths));
    }
    encoded_files
}

fn decoded_files(files: &Map<String, Value>) -> IndexMap<String, SkillFiles> {
    files
        .iter()
        .filter_map(|(skill_id, value)| {
            let Value::Object(paths) = value else {
                return None;
            };
            let decoded = paths
                .iter()
                .filter_map(|(path, text)| {
                    let Value::String(encoded) = text else {
                        return None;
                    };
                    let bytes = STANDARD.decode(encoded).ok()?;
                    Some((path.clone(), bytes))
                })
                .collect::<SkillFiles>();
            Some((skill_id.clone(), decoded))
        })
        .collect()
}
