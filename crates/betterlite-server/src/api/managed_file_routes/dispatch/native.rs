use std::sync::Arc;
use std::time::SystemTime;

use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_provider_write::ConfigDelete;
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::xai_mistral::dispatch::{self, Action, Request, Result as NativeResult};
use betterlite_core::xai_mistral::native::Reply;
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::files::error::StatusError;
use betterlite_openai::files::records::FileDeleted;
use uuid::Uuid;

use super::{
    Failure, FileProviderConfig, Providers, ServerState, envelope, refused, status_error_envelope,
};

pub(super) async fn delete(
    server: &ServerState,
    call: ConfigDelete<'_, Providers<'_>>,
) -> Result<FileDeleted, Failure> {
    let target = deployment(&call)?;
    let limits = ApiLimits::default();
    let request = Request {
        call_id: Uuid::new_v4().to_string(),
        model_id: target.model_id.clone(),
        config: Some(server.config.clone()),
        client: Some(server.shared.client.clone()),
        limits: Some(WireDecodeLimits {
            max_json_bytes: limits.max_json_bytes,
            max_items: limits.max_items,
            max_event_bytes: limits.max_event_bytes,
        }),
        normalizer: None,
        action: Action::Delete(call.file_id.to_owned()),
    };
    let executor = Dispatch::new(vec![target], Arc::new(NoRules), Arc::new(TracingCallLog));
    let context = CallContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::new_v4,
        privacy: true,
        deadline: None,
    });
    let NativeResult::Files(response) = dispatch::execute(&executor, request, &context)
        .await
        .map_err(|error| refused(500, &error))?
    else {
        return Err(refused(500, &"Expected a file response"));
    };
    if let Reply::Bytes(bytes) = response.body {
        let detail = StatusError::from_response(response.status, &bytes);
        return Err(envelope(status_error_envelope(&detail)));
    }
    let Reply::Deleted(result) = response.body else {
        return Err(refused(500, &"Expected a file deletion result"));
    };
    Ok(result)
}

// B036 dispatches by deployment. Only the already authorized file credentials may supply this target.
pub(super) fn deployment(
    call: &ConfigDelete<'_, Providers<'_>>,
) -> Result<ChatDeployment, Failure> {
    let provider = if call.config == FileProviderConfig::Xai {
        "xai"
    } else {
        "mistral"
    };
    let timeout = match call.timeout {
        FineTuningTimeout::Seconds(value) => Some(value),
        FineTuningTimeout::Structured(values) => values.read,
    };
    let entry = ModelDeployment {
        model_name: provider.to_owned(),
        model_info: ModelInfo::default(),
        litellm_params: LiteLlmParams {
            model: Some(format!("{provider}/files")),
            api_base: call.params.api_base.map(str::to_owned),
            api_key: call.params.api_key.cloned(),
            api_version: None,
            timeout,
            stream_timeout: None,
            ssl_verify: None,
            max_retries: None,
            rpm: None,
            tpm: None,
            weight: None,
        },
    };
    ChatDeployment::resolve(&entry, &OpenAiDefaults::default())
        .map_err(|error| refused(500, &error))
}
