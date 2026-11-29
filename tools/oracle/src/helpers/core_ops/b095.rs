use std::collections::BTreeMap;
use std::future::{Future, ready};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::api::skills::hook::SkillsInjectionHook;
use betterlite_core::api::skills::hook::settings::{
    DEFAULT_MAX_ITERATIONS, DEFAULT_SANDBOX_TIMEOUT, HookSettings,
};
use betterlite_core::api::skills::wiring::lookup::{SkillLookup, SkillRow};
use betterlite_core::api::skills::wiring::pre_call::PreCallHook as _;
use betterlite_core::api::skills::wiring::request::{
    SKILLS_STATE_KEY, skills_state_fields, stored_skills_state,
};
use betterlite_core::routes::CallType;
use betterlite_db::managed_resource_rows::skills::SkillTable;
use betterlite_openai::openai_base_config::Object;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::runtime::Builder;

const LITELLM_METADATA_KEY: &str = "litellm_metadata";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    call_type: CallType,
    data: Object,
    #[serde(default)]
    skills: BTreeMap<String, SkillSpec>,
}

// One row per scripted skill, in the shape B858 stores and LiteLLM answers from fetch_skill_from_db
#[derive(Debug, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum SkillSpec {
    Found { row: Box<SkillTable> },
    Missing,
    Error { message: String },
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct LookupFailure {
    message: String,
}

struct ScriptedLookup<'input> {
    skills: &'input BTreeMap<String, SkillSpec>,
}

impl SkillLookup for ScriptedLookup<'_> {
    type Error = LookupFailure;

    fn fetch_skill(
        &self,
        skill_id: &str,
        _principal: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Option<SkillRow>, LookupFailure>> + Send {
        let outcome = match self.skills.get(skill_id) {
            Some(SkillSpec::Found { row }) => Ok(Some(row.as_ref().clone())),
            Some(SkillSpec::Error { message }) => Err(LookupFailure {
                message: message.clone(),
            }),
            Some(SkillSpec::Missing) | None => Ok(None),
        };
        ready(outcome)
    }
}

// async_pre_call_hook only touches the request for these three call types
const fn processes_skills(call_type: CallType) -> bool {
    matches!(
        call_type,
        CallType::Completion | CallType::Acompletion | CallType::AnthropicMessages
    )
}

// LiteLLM writes the files and the flag into litellm_metadata, so the answer puts the state back there
fn published(mut data: Object) -> Object {
    let state = stored_skills_state(&data);
    data.remove(SKILLS_STATE_KEY);
    if state.skill_files.is_empty() {
        return data;
    }
    let mut metadata = match data.remove(LITELLM_METADATA_KEY) {
        Some(Value::Object(metadata)) => metadata,
        Some(
            Value::Bool(_) | Value::Null | Value::Number(_) | Value::String(_) | Value::Array(_),
        )
        | None => Map::new(),
    };
    for (key, value) in skills_state_fields(&state) {
        metadata.insert(key, value);
    }
    data.insert(LITELLM_METADATA_KEY.to_owned(), Value::Object(metadata));
    data
}

fn invalid_input(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: "InvalidInput".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let lookup = ScriptedLookup {
            skills: &input.skills,
        };
        let principal = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
            .map_err(|error| invalid_input(error.to_string()))?;
        let mut data = input.data.clone();
        let hook = SkillsInjectionHook {
            prompt_handler: (),
            executor: (),
            settings: HookSettings {
                max_iterations: DEFAULT_MAX_ITERATIONS,
                sandbox_timeout: DEFAULT_SANDBOX_TIMEOUT,
            },
        };
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|error| invalid_input(error.to_string()))?;
        runtime
            .block_on(hook.pre_call(&principal, &mut data, input.call_type, &lookup))
            .map_err(|error| invalid_input(error.to_string()))?;
        let answered = if processes_skills(input.call_type) {
            published(data)
        } else {
            data
        };
        Ok(Value::Object(answered))
    }
}
