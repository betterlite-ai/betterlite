use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use betterlite_auth::key_context::view::token_view;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::session_token_codec::record::SessionRecord;
use betterlite_bedrock::guardrail_hooks::chunks::StreamChunk;
use betterlite_bedrock::guardrail_hooks::response::chat_chunk;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_guardrails::cato::error::ModelStreamError;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::detect_vendor_error::DetectVendorError;
use betterlite_guardrails::noma_lifecycle::error::NomaLifecycleError;
use betterlite_guardrails::noma_lifecycle::hooks::{
    PostCallHookInput, RequestHookInput, async_moderation_hook, async_post_call_success_hook,
    async_pre_call_hook,
};
use betterlite_guardrails::noma_lifecycle::initializer::{
    BuildContext, GuardrailRequest, build_legacy_guardrail,
};
use betterlite_guardrails::noma_lifecycle::stream_error::NomaStreamError;
use betterlite_guardrails::noma_lifecycle::streaming::{
    self, AssembledStream, StreamAssembly, StreamHookRequest,
};
use betterlite_guardrails::noma_lifecycle::{NomaCallback, NomaGuardrail, RequestData};
use betterlite_guardrails::noma_scan_policy::error::NomaError;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{base_builder, policy_builder};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::collected_assembly::{CollectedAssemblyError, assemble_collected};
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_streaming::streamed_response_assembly::response::{ChatResponse, Response};
use indexmap::IndexMap;
use thiserror::Error;
use tokio::sync::mpsc;

use super::super::scan_vendors::convert;
use super::super::stream::VendorStream;
use super::super::vendor_hook::{HookFuture, SharedEnvironment, VendorHook};
use super::super::{live::LiveGuardrail, ports::ClassPorts};
use super::{
    MOD, POST, PRE, STREAM, collect_json, forward_json, hook_identity, hook_moderation,
    hook_post_success, hook_pre_call, hook_streaming_iterator,
};

type BuildResult = Result<LiveGuardrail, ClassBuildError>;

struct NomaHook {
    guard: Arc<NomaGuardrail>,
    counter: CollectedCounter,
}

impl VendorHook for NomaHook {
    hook_identity!("NomaGuardrail", PRE | MOD | POST | STREAM);
    hook_pre_call!(this, key, data, call_type, {
        let user_auth = auth_fields(key);
        let suppressed = BTreeSet::new();
        async_pre_call_hook(
            &this.guard,
            RequestHookInput {
                user_auth: &user_auth,
                data,
                call_type,
                suppressed: &suppressed,
            },
        )
        .await
        .map_err(noma_failure)?;
        Ok(())
    });
    hook_moderation!(this, key, data, call_type, {
        let user_auth = key.map(auth_fields).unwrap_or_default();
        let suppressed = BTreeSet::new();
        async_moderation_hook(
            &this.guard,
            RequestHookInput {
                user_auth: &user_auth,
                data,
                call_type,
                suppressed: &suppressed,
            },
        )
        .await
        .map_err(noma_failure)?;
        Ok(())
    });
    hook_post_success!(this, key, data, response, {
        let user_auth = key.map(auth_fields).unwrap_or_default();
        let suppressed = BTreeSet::new();
        async_post_call_success_hook(
            &this.guard,
            PostCallHookInput {
                user_auth: &user_auth,
                data,
                response,
                suppressed: &suppressed,
            },
        )
        .await
        .map_err(noma_failure)?;
        Ok(None)
    });
    hook_streaming_iterator!(this, stream, {
        let VendorStream {
            key,
            data,
            mut input,
            output,
        } = stream;
        let chunks = collect_json(&mut input).await;
        let capacity = chunks.len().saturating_add(1);
        let (response_tx, response_rx) =
            mpsc::channel::<Result<GuardrailValue, ModelStreamError>>(capacity);
        for chunk in chunks {
            drop(response_tx.send(Ok(chunk)).await);
        }
        drop(response_tx);
        let seconds = (this.guard.policy.now)()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let now = i64::try_from(seconds).unwrap_or(i64::MAX);
        let assembly = NomaAssembly {
            counter: this.counter.clone(),
            now,
        };
        let request = StreamHookRequest {
            user_auth: key,
            data,
        };
        // ast-grep-ignore: no-long-names
        let hook = streaming::async_post_call_streaming_iterator_hook;
        let returned = hook(&this.guard, request, response_rx, &assembly).await;
        match returned {
            Ok(values) => forward_json(&output, values).await,
            Err(error) => return Err(noma_stream_failure(error)),
        }
        Ok(None)
    });
}

pub(crate) fn build(ports: &ClassPorts, args: &LitellmParams, base: &GuardrailBase) -> BuildResult {
    let name = base.settings.guardrail_name.as_deref().unwrap_or_default();
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let client_builder = policy_builder(
        base_builder(),
        &ports.client.policy,
        TransportLimits::DEFAULT,
    );
    let context = BuildContext {
        env: &environment,
        client_builder,
        tasks: ports.client.tracker.clone(),
        strict_modes: ports.strict_modes,
    };
    let request = GuardrailRequest {
        params: args,
        guardrail_name: name,
    };
    let callback = build_legacy_guardrail(request, context).map_err(DetectVendorError::from)?;
    let NomaCallback::Legacy(guard) = callback else {
        return Err(ClassBuildError::from(DetectVendorError::Unsupported {
            vendor: "noma",
            reason: "the Noma initializer built a NomaV2 guardrail".to_owned(),
        }));
    };
    Ok(LiveGuardrail::Vendor(Box::new(NomaHook {
        guard,
        counter: ports.stream_parts.counter.clone(),
    })))
}

fn auth_fields(key: &UserAPIKeyAuth) -> RequestData {
    let record = SessionRecord::from_auth(key);
    let view = token_view(key);
    let mut fields = RequestData::new();
    if let Some(alias) = record.key_alias {
        fields.insert("key_alias".to_owned(), GuardrailValue::Text(alias));
    }
    if let Some(email) = view.user_email {
        fields.insert("user_email".to_owned(), GuardrailValue::Text(email));
    }
    if let Some(user_id) = record.user_id {
        fields.insert("user_id".to_owned(), GuardrailValue::Text(user_id));
    }
    fields
}

#[derive(Debug, Error)]
enum NomaAssemblyError {
    #[error("a streamed chunk could not be converted: {0}")]
    Chunk(String),
    #[error(transparent)]
    Assembly(#[from] CollectedAssemblyError),
    #[error("the assembled response could not be replayed as a chunk")]
    Replay,
}

struct NomaAssembly {
    counter: CollectedCounter,
    now: i64,
}

impl StreamAssembly for NomaAssembly {
    type Error = NomaAssemblyError;

    fn assemble(&self, chunks: &[GuardrailValue]) -> Result<AssembledStream, NomaAssemblyError> {
        let records = chunks
            .iter()
            .map(|chunk| convert::<GuardrailValue, Chunk>(chunk))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| NomaAssemblyError::Chunk(error.to_string()))?;
        let Some(Response::Chat(chat)) = assemble_collected(&records, &self.counter, self.now)?
        else {
            return Ok(AssembledStream::Other);
        };
        let value: GuardrailValue = convert::<ChatResponse, GuardrailValue>(chat.as_ref())
            .map_err(|error| NomaAssemblyError::Chunk(error.to_string()))?;
        Ok(AssembledStream::Model(value))
    }

    fn replay(&self, response: GuardrailValue) -> Result<GuardrailValue, NomaAssemblyError> {
        match chat_chunk(&response) {
            Some(StreamChunk::Json(chunk)) => Ok(chunk),
            Some(StreamChunk::Bytes(_bytes)) | None => Err(NomaAssemblyError::Replay),
        }
    }
}

fn noma_failure(error: NomaLifecycleError) -> GuardrailFailure {
    let status = error.status_code().as_u16();
    if let NomaLifecycleError::Noma(NomaError::Blocked(blocked)) = &error
        && let GuardrailValue::Object(fields) = blocked.detail()
    {
        let detail = fields.into_iter().collect::<IndexMap<_, _>>();
        return GuardrailFailure::HttpObject { status, detail };
    }
    GuardrailFailure::Http {
        status,
        detail: error.to_string(),
    }
}

fn noma_stream_failure(error: NomaStreamError<NomaAssemblyError>) -> GuardrailFailure {
    match error {
        NomaStreamError::Lifecycle(error) => noma_failure(error),
        NomaStreamError::Model { source } => GuardrailFailure::Other(source.to_string()),
        NomaStreamError::Assembly { source } => GuardrailFailure::Other(source.to_string()),
        NomaStreamError::OverBudget { source, .. } => GuardrailFailure::Other(source.to_string()),
    }
}
