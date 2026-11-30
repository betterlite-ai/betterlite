#![expect(
    clippy::disallowed_types,
    reason = "The request map and its tools are opaque JSON the pre-call edits in place without modelling every provider field"
)]

use std::future::Future;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_openai::openai_base_config::Object;
use betterlite_prompts::arguments::json::{Json, Object as PromptObject};
use indexmap::IndexMap;
use serde_json::Value;
use tracing::{debug, warn};

use super::error::PreCallError;
use super::lookup::{SkillLookup, SkillRow};
use super::request::{SKILLS_STATE_KEY, store_skills_state};
use crate::api::skills::continuation::request::RequestMetadata;
use crate::api::skills::hook::SkillsInjectionHook;
use crate::api::skills::hook::execution::SkillFiles;
use crate::api::skills::hook::settings::LITELLM_SKILL_ID_PREFIX;
use crate::routes::CallType;
use crate::skills::content::files::extract_all_files;
// ast-grep-ignore: no-long-names
use crate::skills::content::inject::inject_skill_content_to_messages;
use crate::skills::content::prompt::extract_skill_content;
// ast-grep-ignore: no-long-names
use crate::skills::content::tools::convert_skill_to_anthropic_tool;
// ast-grep-ignore: no-long-names
use crate::skills::content::tools::get_litellm_code_execution_tool_anthropic;

const CONTAINER_KEY: &str = "container";
const SKILLS_KEY: &str = "skills";
const SKILL_ID_KEY: &str = "skill_id";
const TOOLS_KEY: &str = "tools";
const SYSTEM_KEY: &str = "system";
const MESSAGES_KEY: &str = "messages";

struct SkillOutputs {
    tools: Vec<Value>,
    contents: Vec<String>,
    files: IndexMap<String, SkillFiles>,
    modules: usize,
}

// hook.rs holds the type's one inherent impl, so async_pre_call_hook and _fetch_skill_from_db are trait methods
pub trait PreCallHook {
    fn pre_call<Lookup>(
        &self,
        principal: &UserAPIKeyAuth,
        data: &mut Object,
        call_type: CallType,
        lookup: &Lookup,
    ) -> impl Future<Output = Result<(), PreCallError>> + Send
    where
        Lookup: SkillLookup + Sync;

    fn fetch_skill_from_db<Lookup>(
        &self,
        skill_id: &str,
        principal: &UserAPIKeyAuth,
        lookup: &Lookup,
    ) -> impl Future<Output = Option<SkillRow>> + Send
    where
        Lookup: SkillLookup + Sync;
}

impl<PromptHandler: Sync, Sandbox: Sync> PreCallHook
    for SkillsInjectionHook<PromptHandler, Sandbox>
{
    async fn pre_call<Lookup>(
        &self,
        principal: &UserAPIKeyAuth,
        data: &mut Object,
        call_type: CallType,
        lookup: &Lookup,
    ) -> Result<(), PreCallError>
    where
        Lookup: SkillLookup + Sync,
    {
        if !matches!(
            call_type,
            CallType::Completion | CallType::Acompletion | CallType::AnthropicMessages
        ) {
            return Ok(());
        }
        let use_anthropic_format = call_type == CallType::AnthropicMessages;
        data.remove(SKILLS_STATE_KEY);
        let Some(entries) = skill_entries(data) else {
            return Ok(());
        };
        debug!("SkillsInjectionHook: Processing {} skills", entries.len());
        let rows = skill_rows(self, principal, &entries, lookup).await;
        if rows.is_empty() {
            return Ok(());
        }
        process_for_messages_api(data, &rows, use_anthropic_format)
    }

    // _fetch_skill_from_db: a failed read is a warning and None, and the caller then logs not-found too
    async fn fetch_skill_from_db<Lookup>(
        &self,
        skill_id: &str,
        principal: &UserAPIKeyAuth,
        lookup: &Lookup,
    ) -> Option<SkillRow>
    where
        Lookup: SkillLookup + Sync,
    {
        match lookup.fetch_skill(skill_id, principal).await {
            Ok(row) => row,
            Err(error) => {
                warn!("SkillsInjectionHook: Error fetching skill {skill_id}: {error}");
                None
            }
        }
    }
}

async fn skill_rows<PromptHandler, Sandbox, Lookup>(
    hook: &SkillsInjectionHook<PromptHandler, Sandbox>,
    principal: &UserAPIKeyAuth,
    entries: &[Value],
    lookup: &Lookup,
) -> Vec<SkillRow>
where
    PromptHandler: Sync,
    Sandbox: Sync,
    Lookup: SkillLookup + Sync,
{
    let mut rows: Vec<SkillRow> = Vec::new();
    for skill in entries {
        let Some(fields) = skill.as_object() else {
            continue;
        };
        let skill_id = fields
            .get(SKILL_ID_KEY)
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !skill_id.starts_with(LITELLM_SKILL_ID_PREFIX) {
            continue;
        }
        if let Some(row) = hook.fetch_skill_from_db(skill_id, principal, lookup).await {
            rows.push(row);
        } else {
            warn!("SkillsInjectionHook: Skill '{skill_id}' not found in LiteLLM DB");
        }
    }
    rows
}

// The container names the skills: a missing, non-object or skill-less one leaves the hook nothing to do
fn skill_entries(data: &Object) -> Option<Vec<Value>> {
    let container = data.get(CONTAINER_KEY).and_then(Value::as_object)?;
    let skills = container.get(SKILLS_KEY).and_then(Value::as_array)?;
    if skills.is_empty() {
        return None;
    }
    Some(skills.clone())
}

// _process_for_messages_api: every accepted call type gets Anthropic-shaped tools, chat ones included
fn process_for_messages_api(
    data: &mut Object,
    rows: &[SkillRow],
    use_anthropic_format: bool,
) -> Result<(), PreCallError> {
    let outputs = skill_outputs(data, rows)?;
    data.insert(TOOLS_KEY.to_owned(), Value::Array(outputs.tools));
    inject_contents(data, &outputs.contents, use_anthropic_format)?;
    if !outputs.files.is_empty() {
        let state = RequestMetadata {
            code_execution_enabled: true,
            skill_files: outputs.files,
        };
        store_skills_state(data, &state);
    }
    data.remove(CONTAINER_KEY);
    debug!(
        "SkillsInjectionHook: Messages API - converted {} skills to Anthropic tools, injected {} skill contents, added litellm_code_execution tool with {} modules",
        rows.len(),
        outputs.contents.len(),
        outputs.modules
    );
    Ok(())
}

fn skill_outputs(data: &Object, rows: &[SkillRow]) -> Result<SkillOutputs, PreCallError> {
    let mut tools = tools_array(data)?;
    let mut contents: Vec<String> = Vec::new();
    let mut files: IndexMap<String, SkillFiles> = IndexMap::new();
    let mut modules: usize = 0;
    for row in rows {
        // ast-grep-ignore: no-long-names
        let tool = convert_skill_to_anthropic_tool(row);
        tools.push(serde_json::to_value(tool)?);
        if let Some(text) = extract_skill_content(row).filter(|text| !text.is_empty()) {
            contents.push(text);
        }
        let skill_files = extract_all_files(row);
        if skill_files.is_empty() {
            continue;
        }
        modules = modules.saturating_add(
            skill_files
                .keys()
                .filter(|path| {
                    path.rsplit_once('.')
                        .is_some_and(|(_, suffix)| suffix == "py")
                })
                .count(),
        );
        files.insert(row.skill_id.clone(), skill_files);
    }
    if !files.is_empty() {
        // ast-grep-ignore: no-long-names
        let code_tool = get_litellm_code_execution_tool_anthropic();
        tools.push(serde_json::to_value(code_tool)?);
    }
    Ok(SkillOutputs {
        tools,
        contents,
        files,
        modules,
    })
}

fn tools_array(data: &Object) -> Result<Vec<Value>, PreCallError> {
    match data.get(TOOLS_KEY) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(tools)) => Ok(tools.clone()),
        Some(Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Object(_)) => {
            Err(PreCallError::ToolsNotList)
        }
    }
}

// B1504's injection takes the typed JSON object, so only the key it rewrites crosses over
fn inject_contents(
    data: &mut Object,
    contents: &[String],
    use_anthropic_format: bool,
) -> Result<(), PreCallError> {
    let key = if use_anthropic_format {
        SYSTEM_KEY
    } else {
        MESSAGES_KEY
    };
    let mut section = PromptObject::new();
    if let Some(value) = data.get(key) {
        let converted = serde_json::from_value::<Json>(value.clone())?;
        section.insert(key.to_owned(), converted);
    }
    // ast-grep-ignore: no-long-names
    inject_skill_content_to_messages(&mut section, contents, use_anthropic_format)?;
    if let Some(value) = section.get(key) {
        data.insert(key.to_owned(), serde_json::to_value(value)?);
    }
    Ok(())
}
