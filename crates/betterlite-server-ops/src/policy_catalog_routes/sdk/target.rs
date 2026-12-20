use std::sync::Arc;

use betterlite_core::dispatch::{Dispatch, NoRules, log::TracingCallLog};
use betterlite_core::operation::chat::ChatCall;
use betterlite_openai::chat::MockSettings;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_sdk::completion_call::bridge_facts::ModelBridgeFacts;
use betterlite_sdk::completion_call::ports::{NoFoundryRules, NoMcpLoop};
use betterlite_sdk::completion_call::target::CompletionTarget;
use betterlite_sdk::completion_request::args::CompletionSettings;
use betterlite_sdk::completion_request::ports::CompletionPorts;

use super::SdkSuggestModel;
use super::ports::{Deadline, Runtime};

pub struct TargetSpec<'call> {
    pub metadata: &'call SdkSuggestModel,
    pub deployment: ChatDeployment,
    pub bridge: &'call ModelBridgeFacts<'call, NoFoundryRules>,
    pub calls: Arc<dyn ChatCall>,
    pub deadline: &'call Deadline,
    pub stream_bytes: usize,
}

pub fn build(spec: TargetSpec<'_>) -> Result<CompletionTarget<'_>, RedactionError> {
    let TargetSpec {
        metadata,
        deployment,
        bridge,
        calls,
        deadline,
        stream_bytes,
    } = spec;
    let runtime = metadata.runtime.as_ref();
    Ok(CompletionTarget {
        settings: CompletionSettings::default(),
        ports: CompletionPorts {
            model_metadata: metadata,
            prompt: runtime,
            bridge,
            pricing: runtime,
            logging: runtime,
            timeout: deadline,
        },
        dispatch: Arc::new(Dispatch::new(
            vec![deployment],
            Arc::new(NoRules),
            Arc::new(TracingCallLog),
        )),
        calls,
        mock: MockSettings::default(),
        ids: Arc::<Runtime>::clone(&metadata.runtime),
        clock: Arc::<Runtime>::clone(&metadata.runtime),
        redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
        mcp: &NoMcpLoop,
        sleeper: runtime,
        stream_bytes,
    })
}
