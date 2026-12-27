pub mod initialize;
mod messages;
mod protect;
mod response;
pub mod wire;

use std::collections::BTreeMap;
use std::time::{Duration, TryFromFloatSecsError};

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::guardrail_identity::config_models::GuardrailConfigModelIdentity;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_env::EnvError;
use reqwest::Client;
use secrecy::SecretString;
use thiserror::Error;

use self::initialize::PromptSecurityArgs;
use crate::generic_guardrail_contracts::{GuardrailInputType, StreamingTransformMode};
use crate::guardrail_base::contract::GuardrailContract;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use crate::guardrail_message_scope::Object;
use crate::hook_registry::{hooks, wire::PROMPT_SECURITY};
use crate::prompt_security_files::error::FileSanitizationError;
use crate::prompt_security_files::{FileSanitizer, FileSanitizerConfig, FileSanitizerSettings};
use crate::unified_dispatch::flags::{STREAMING_TRANSFORM_MODE, transform_mode_value};

#[derive(Debug, Error)]
pub enum SetupError {
    #[error(transparent)]
    Files(#[from] FileSanitizationError),
    #[error(transparent)]
    ToolResults(#[from] EnvError),
    #[error("invalid Prompt Security timeout")]
    Timeout(#[from] TryFromFloatSecsError),
}

pub struct PromptSecurityConfigModel;

impl GuardrailConfigModelIdentity for PromptSecurityConfigModel {
    fn ui_friendly_name() -> &'static str {
        "Prompt Security"
    }
}

#[derive(Default)]
pub struct Options {
    pub user: Option<String>,
    pub system_prompt: Option<String>,
    pub check_tool_results: Option<bool>,
    pub file_sanitization_timeout: Option<Duration>,
}

// Slot translation lives in the server crate, which already depends on guardrails.
pub struct Slots {
    pub read: fn(&Object) -> Vec<&str>,
    pub replace: fn(&Object, &[String]) -> Option<Object>,
}

pub struct PromptSecurity {
    pub files: FileSanitizer,
    pub slots: Slots,
    pub user: Option<String>,
    pub system_prompt: Option<String>,
    pub check_tool_results: bool,
    pub streaming_transform_mode: StreamingTransformMode,
}

pub(crate) fn tool_results_enabled(environment: &dyn EnvironmentLookup) -> Result<bool, EnvError> {
    const NAME: &str = "PROMPT_SECURITY_CHECK_TOOL_RESULTS";
    let Some(value) = environment.lookup(NAME) else {
        return Ok(false);
    };
    Ok(betterlite_env::flag(NAME, &value)?.unwrap_or(false))
}

impl PromptSecurity {
    pub fn new(
        args: &PromptSecurityArgs,
        options: Options,
        environment: &dyn EnvironmentLookup,
        client: Client,
        slots: Slots,
    ) -> Result<Self, SetupError> {
        let variable = |name: &str| environment.lookup(name).filter(|text| !text.is_empty());
        let request_timeout = args
            .timeout
            .map(Duration::try_from_secs_f64)
            .transpose()?
            .unwrap_or(Duration::from_secs(600));
        let settings = FileSanitizerSettings::try_from(FileSanitizerConfig {
            api_key: args.api_key.clone().or_else(|| {
                environment
                    .lookup("PROMPT_SECURITY_API_KEY")
                    .map(SecretString::from)
            }),
            api_base: args
                .api_base
                .clone()
                .or_else(|| variable("PROMPT_SECURITY_API_BASE")),
            request_timeout,
            file_sanitization_timeout: options.file_sanitization_timeout,
            file_sanitization_fail_open: args.file_sanitization_fail_open,
            block_on_file_modify: args.block_on_file_modify,
        })?;
        Ok(Self {
            files: FileSanitizer { settings, client },
            slots,
            user: options.user.or_else(|| variable("PROMPT_SECURITY_USER")),
            system_prompt: options
                .system_prompt
                .or_else(|| variable("PROMPT_SECURITY_SYSTEM_PROMPT")),
            check_tool_results: match options.check_tool_results {
                Some(explicit) => explicit,
                None => tool_results_enabled(environment)?,
            },
            streaming_transform_mode: args
                .streaming_transform_mode
                .unwrap_or(StreamingTransformMode::BlockOnly),
        })
    }
}

fn key_alias_from(data: &Object) -> Option<&str> {
    ["litellm_metadata", "metadata"].iter().find_map(|name| {
        let GuardrailValue::Object(metadata) = data.get(*name)? else {
            return None;
        };
        let GuardrailValue::Text(alias) = metadata.get("user_api_key_alias")? else {
            return None;
        };
        (!alias.is_empty()).then_some(alias.as_str())
    })
}

fn blocked(violations: &[String]) -> GuardrailFailure {
    GuardrailFailure::Http {
        status: 400,
        detail: format!(
            "Blocked by Prompt Security, Violations: {}",
            violations.join(", ")
        ),
    }
}

impl GuardrailContract for PromptSecurity {
    async fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        request_data: &mut Object,
        input_type: GuardrailInputType,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> Result<GuardrailApiInputs, GuardrailFailure> {
        let alias = key_alias_from(request_data);
        tracing::debug!(
            ?input_type,
            texts = inputs.texts.as_ref().map_or(0, Vec::len),
            images = inputs.images.as_ref().map_or(0, Vec::len),
            structured_messages = inputs.structured_messages.as_ref().map_or(0, Vec::len),
            "Prompt Security Guardrail: apply_guardrail"
        );
        match input_type {
            GuardrailInputType::Request => messages::scan(self, inputs, alias).await,
            GuardrailInputType::Response => response::scan(self, inputs, alias).await,
        }
    }

    fn supports_tool_result_scan(&self) -> bool {
        self.check_tool_results
    }

    fn get_supported_event_hooks(&self) -> Option<Vec<GuardrailEventHooks>> {
        Some(hooks::supported_event_hooks(PROMPT_SECURITY).to_vec())
    }

    fn get_config_model(&self) -> Option<GuardrailValue> {
        Some(GuardrailValue::Object(Object::from([
            (
                "model".to_owned(),
                GuardrailValue::Text("PromptSecurityGuardrailConfigModel".to_owned()),
            ),
            (
                "ui_friendly_name".to_owned(),
                GuardrailValue::Text(PromptSecurityConfigModel::ui_friendly_name().to_owned()),
            ),
        ])))
    }

    fn streaming_attributes(&self) -> BTreeMap<String, GuardrailValue> {
        BTreeMap::from([(
            STREAMING_TRANSFORM_MODE.to_owned(),
            transform_mode_value(self.streaming_transform_mode),
        )])
    }
}

#[path = "prompt_security_conversation/tests/apply_dispatch.rs"]
mod apply_dispatch;

#[path = "prompt_security_conversation/tests/build_headers.rs"]
mod build_headers;

#[path = "prompt_security_conversation/tests/config_model.rs"]
mod config_model;

#[path = "prompt_security_conversation/tests/event_hooks.rs"]
mod event_hooks;

#[path = "prompt_security_conversation/tests/extract_texts.rs"]
mod extract_texts;

#[path = "prompt_security_conversation/tests/filter_logging.rs"]
mod filter_logging;

#[path = "prompt_security_conversation/tests/filter_role.rs"]
mod filter_role;

#[path = "prompt_security_conversation/tests/init_config.rs"]
mod init_config;

#[path = "prompt_security_conversation/tests/init_secrets.rs"]
mod init_secrets;

#[path = "prompt_security_conversation/tests/init_tool_results.rs"]
mod init_tool_results;

#[path = "prompt_security_conversation/tests/is_sent_protect.rs"]
mod is_sent_protect;

#[path = "prompt_security_conversation/tests/key_alias.rs"]
mod key_alias;

#[path = "prompt_security_conversation/tests/request_block.rs"]
mod request_block;

#[path = "prompt_security_conversation/tests/request_empty.rs"]
mod request_empty;

#[path = "prompt_security_conversation/tests/request_file.rs"]
mod request_file;

#[path = "prompt_security_conversation/tests/request_modify.rs"]
mod request_modify;

#[path = "prompt_security_conversation/tests/request_no_verdict.rs"]
mod request_no_verdict;

#[path = "prompt_security_conversation/tests/request_protect.rs"]
mod request_protect;

#[path = "prompt_security_conversation/tests/response_block.rs"]
mod response_block;

#[path = "prompt_security_conversation/tests/response_concurrent.rs"]
mod response_concurrent;

#[path = "prompt_security_conversation/tests/response_modify.rs"]
mod response_modify;

#[path = "prompt_security_conversation/tests/response_text.rs"]
mod response_text;

#[path = "prompt_security_conversation/tests/response_verdict.rs"]
mod response_verdict;

#[path = "prompt_security_conversation/tests/structured_rewrite.rs"]
mod structured_rewrite;

#[path = "prompt_security_conversation/tests/support.rs"]
mod support;

#[path = "prompt_security_conversation/tests/supports_scan.rs"]
mod supports_scan;

#[path = "prompt_security_conversation/tests/ui_friendly.rs"]
mod ui_friendly;
