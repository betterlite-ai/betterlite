use super::bedrock_convert::{convert, failed, guardrail_to_hook};
use super::bedrock_runtime::ProductionHookRuntime;
use super::scan_cache::{SCAN_CACHE_TTL_SECONDS, UsageScanCache};
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::credentials::CredentialSource;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::credentials::error::CredentialError;
use betterlite_bedrock::guardrail_hooks::{
    errors::HookFailure,
    runtime::{ScanCall, ScanSource},
};
use betterlite_bedrock_guardrails::bedrock_post::GuardrailTransport;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::bedrock_apply::make_bedrock_api_request;
use betterlite_guardrails::bedrock_checks::request::ChecksScan;
use betterlite_guardrails::bedrock_incremental_guardrail::batch::{
    BatchInvocation, apply_guardrail as apply_batch,
};
use betterlite_guardrails::bedrock_message_selection::wire::{
    Message as WireMessage, ModelResponse,
};
use betterlite_guardrails::bedrock_records::Source;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::{
    failure::GuardrailFailure,
    inputs::{GuardrailApiInputs, GuardrailLogTarget},
};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use futures_util::FutureExt as _;
use std::future::Future;
use std::sync::Arc;
// the chain's and the client's futures are boxed so the generic Bedrock call stays under the layout query depth limit
struct BoxedCredentials<'chain> {
    chain: &'chain AwsCredentialChain,
}
impl CredentialSource for BoxedCredentials<'_> {
    fn resolve(
        &self,
        settings: AwsSettings,
        region: String,
    ) -> impl Future<Output = Result<Credentials, CredentialError>> + Send {
        CredentialSource::resolve(self.chain, settings, region).boxed()
    }
}
struct BoxedTransport<'client> {
    client: &'client ProxiedClient,
}
impl GuardrailTransport for BoxedTransport<'_> {
    fn send(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        GuardrailTransport::send(self.client, request).boxed()
    }
}
pub(super) async fn apply_batch_guardrail(
    runtime: &ProductionHookRuntime,
    inputs: GuardrailApiInputs,
    data: &mut Object,
    input_type: GuardrailInputType,
    log: Option<&mut GuardrailLogTarget>,
) -> Result<GuardrailApiInputs, GuardrailFailure> {
    let environment =
        runtime
            .aws_environment(data)
            .await
            .map_err(|error| GuardrailFailure::Http {
                status: 500,
                detail: error.to_string(),
            })?;
    let cache = UsageScanCache {
        cache: Arc::clone(&runtime.usage_cache),
    };
    let snapshot = runtime.model_cost.load();
    let mut invocation = BatchInvocation {
        api: runtime.invocation(data, log, &environment, &snapshot),
        cache: &cache,
        cache_ttl_seconds: SCAN_CACHE_TTL_SECONDS,
        tool_results_only: false,
    };
    Box::pin(apply_batch(
        &mut invocation,
        inputs,
        input_type,
        &BoxedCredentials {
            chain: &runtime.aws,
        },
        &BoxedTransport {
            client: &runtime.client,
        },
    ))
    .await
}
pub(super) async fn scan_call(
    runtime: &ProductionHookRuntime,
    call: ScanCall<'_>,
) -> Result<GuardrailValue, HookFailure> {
    let wire_messages = call
        .messages
        .map(|items| {
            convert::<Vec<WireMessage>, _>(items)
                .ok_or_else(|| failed("the Bedrock scan messages could not be encoded"))
        })
        .transpose()?;
    let wire_response = call
        .response
        .map(|items| {
            convert::<ModelResponse, _>(items)
                .ok_or_else(|| failed("the Bedrock scan response could not be decoded"))
        })
        .transpose()?;
    let scan = ChecksScan {
        source: match call.source {
            ScanSource::Input => Source::Input,
            ScanSource::Output => Source::Output,
        },
        messages: wire_messages.as_deref(),
        response: wire_response.as_ref(),
        logging_event_type: Some(call.event),
    };
    send_scan(runtime, call.request_data, scan).await
}
async fn send_scan(
    runtime: &ProductionHookRuntime,
    request_data: &mut Object,
    scan: ChecksScan<'_>,
) -> Result<GuardrailValue, HookFailure> {
    let environment = runtime
        .aws_environment(request_data)
        .await
        .map_err(|error| failed(&error.to_string()))?;
    let snapshot = runtime.model_cost.load();
    let mut invocation = runtime.invocation(request_data, None, &environment, &snapshot);
    let scanned = Box::pin(make_bedrock_api_request(
        &mut invocation,
        scan,
        &BoxedCredentials {
            chain: &runtime.aws,
        },
        &BoxedTransport {
            client: &runtime.client,
        },
    ))
    .await
    .map_err(guardrail_to_hook)?;
    convert(&scanned).ok_or_else(|| failed("the Bedrock guardrail response could not be encoded"))
}
