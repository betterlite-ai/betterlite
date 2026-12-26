use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::stream::VendorStream;
use super::super::vendor_hook::{HookFuture, VendorHook};
use super::bedrock_convert::{chunk_item, hook_to_guardrail, item_chunk};
use super::bedrock_runtime::ProductionHookRuntime;
use super::bedrock_scan::apply_batch_guardrail;
use super::bedrock_stream::{RouteView, request_route_of, streaming_attributes};
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_bedrock::guardrail_hooks::{
    StreamingSettings,
    input::{InputHook, scan_input},
    post_call::post_call_success_hook,
    streaming::{StreamHook, streaming_iterator_hook},
};
use betterlite_bedrock_guardrails::bedrock_transport::{
    BedrockGuardrail, BedrockGuardrailError, BedrockGuardrailInit,
};
use betterlite_bedrock_guardrails::guardrail_checks::ChecksInput;
use betterlite_config::sections::{
    guardrail_identity::item::GuardrailValue,
    guardrail_params::opaque::OpaqueParams,
    guardrail_translation::{
        BedrockGuardrailConfigModel, bedrock_streaming::BedrockGuardrailStreamParams,
    },
};
use betterlite_core::api::messages_agentic_stream::PING_INTERVAL_SECONDS;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::{
    GuardrailBase,
    failure::GuardrailFailure,
    inputs::{GuardrailApiInputs, GuardrailLogTarget},
};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_initializers::bedrock::BedrockArgs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::{
    ClassBuildError, builtin_error::BuiltinBuildError,
};
use futures_util::future::BoxFuture;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
struct BedrockVendor {
    runtime: ProductionHookRuntime,
}
impl BedrockVendor {
    fn streaming_settings(&self) -> StreamingSettings {
        let guardrail = &self.runtime.guardrail;
        let configured = self.runtime.base.settings.guardrail_name.clone();
        let name = configured.unwrap_or_else(|| guardrail.guardrail_provider.to_owned());
        StreamingSettings {
            guardrail_name: name,
            params: BedrockGuardrailStreamParams {
                buffer_until_moderated: guardrail.buffer_until_moderated,
                streaming_sampling_rate: guardrail.streaming_sampling_rate,
                streaming_end_of_stream_only: guardrail.streaming_end_of_stream_only,
                buffer_release_on_scan: guardrail.buffer_release_on_scan,
            },
            mask_response_content: self.runtime.base.settings.mask_response_content,
            keepalive_interval_seconds: Some(PING_INTERVAL_SECONDS),
        }
    }

    async fn scan(
        &self,
        key: Option<&UserAPIKeyAuth>,
        body: &mut Object,
        route_kind: &str,
        which: InputHook,
    ) -> Result<(), GuardrailFailure> {
        let mut runtime = self.runtime.clone();
        runtime.tool_cache = runtime.tool_calls.for_key(key);
        Box::pin(scan_input(&runtime, body, route_kind, which))
            .await
            .map_err(|failure| hook_to_guardrail(failure, &runtime.base, body))
    }

    async fn stream_hook<'call>(
        &self,
        stream: VendorStream<'call>,
    ) -> Result<Option<VendorStream<'call>>, GuardrailFailure> {
        let VendorStream {
            key,
            data,
            mut input,
            output,
        } = stream;
        let mut chunks = Vec::new();
        while let Some(item) = input.recv().await {
            chunks.push(item_chunk(item));
        }
        let settings = self.streaming_settings();
        let route = request_route_of(key).or_else(|| request_route_of(&*data));
        let routes = RouteView(self.runtime.routes.as_ref());
        let hook = StreamHook {
            runtime: &self.runtime,
            settings: &settings,
            routes: &routes,
            request_route: route.as_deref(),
            data: &mut *data,
            chunks,
            started: Instant::now(),
        };
        let streamed = Box::pin(streaming_iterator_hook(hook)).await;
        let yielded =
            streamed.map_err(|failure| hook_to_guardrail(failure, &self.runtime.base, &*data))?;
        for chunk in yielded {
            if output.send(chunk_item(chunk)).await.is_err() {
                break;
            }
        }
        Ok(None)
    }
}
impl VendorHook for BedrockVendor {
    fn class_name(&self) -> &'static str {
        "BedrockGuardrail"
    }
    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            apply_guardrail: true,
            request: RequestHooks {
                pre_call: true,
                moderation: true,
            },
            post_call: PostCallHooks {
                success: true,
                failure: false,
            },
            filter_listed_models: false,
            headers: HeaderHooks {
                response_headers: false,
                accepts_call_info: false,
            },
            streaming: StreamingHooks {
                chunk: false,
                iterator: true,
            },
        }
    }
    fn streaming_attributes(&self) -> BTreeMap<String, GuardrailValue> {
        streaming_attributes(&self.runtime.guardrail)
    }
    fn pre_call<'call>(
        &'call self,
        key: &'call UserAPIKeyAuth,
        data: &'call mut Object,
        call_type: &'call str,
    ) -> BoxFuture<'call, Result<PreCallOutcome, GuardrailFailure>> {
        Box::pin(async move {
            self.scan(Some(key), data, call_type, InputHook::PreCall)
                .await?;
            Ok(PreCallOutcome::Data(data.clone()))
        })
    }
    fn moderation<'call>(
        &'call self,
        key: Option<&'call UserAPIKeyAuth>,
        payload: &'call mut Object,
        kind: &'call str,
    ) -> HookFuture<'call, ()> {
        Box::pin(self.scan(key, payload, kind, InputHook::Moderation))
    }
    fn post_call_success<'call>(
        &'call self,
        _auth: Option<&'call UserAPIKeyAuth>,
        request: &'call mut Object,
        reply: &'call mut GuardrailValue,
    ) -> BoxFuture<'call, Result<Option<GuardrailValue>, GuardrailFailure>> {
        Box::pin(async move {
            Box::pin(post_call_success_hook(&self.runtime, request, reply))
                .await
                .map_err(|failure| hook_to_guardrail(failure, &self.runtime.base, request))
                .map(|()| Some(reply.clone()))
        })
    }
    fn streaming_iterator<'call>(
        &'call self,
        stream: VendorStream<'call>,
    ) -> HookFuture<'call, Option<VendorStream<'call>>> {
        Box::pin(self.stream_hook(stream))
    }
    fn apply_guardrail<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        input_type: GuardrailInputType,
        log: Option<&'call mut GuardrailLogTarget>,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        Box::pin(apply_batch_guardrail(
            &self.runtime,
            inputs,
            data,
            input_type,
            log,
        ))
    }
}

fn guardrail_init(args: &BedrockArgs) -> Result<BedrockGuardrailInit, BuiltinBuildError> {
    let timeout = match args.timeout {
        Some(seconds) => Some(
            Duration::try_from_secs_f64(seconds)
                .map_err(|source| BuiltinBuildError::BedrockTimeout { seconds, source })?,
        ),
        None => None,
    };
    let optional_params = aws_optional_params(&args.config).map_err(BuiltinBuildError::from)?;
    Ok(BedrockGuardrailInit {
        guardrail_identifier: args.config.guardrail_identifier.clone(),
        guardrail_version: args.config.guardrail_version.clone(),
        disable_exception_on_block: args.config.disable_exception_on_block,
        checks: args.config.checks.clone().map(ChecksInput::Model),
        content_filter_threshold: args.config.content_filter_threshold,
        prompt_attack_threshold: args.config.prompt_attack_threshold,
        pii_confidence_threshold: args.config.pii_confidence_threshold,
        chunk_budget_chars: args.config.chunk_budget_chars.0,
        contextual_grounding: args.config.contextual_grounding,
        latest_role_message_only: args.latest_role_message_only,
        mask_request_content: args.mask_request_content,
        mask_response_content: args.mask_response_content,
        buffer_until_moderated: Some(args.streaming.buffer_until_moderated),
        streaming_sampling_rate: Some(args.streaming.streaming_sampling_rate),
        streaming_end_of_stream_only: Some(args.streaming.streaming_end_of_stream_only),
        buffer_release_on_scan: Some(args.streaming.buffer_release_on_scan),
        optional_params,
        timeout,
    })
}
pub(in crate::guardrail_dispatch) fn build(
    ports: &ClassPorts,
    args: &BedrockArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let init = guardrail_init(args)?;
    let guardrail = BedrockGuardrail::__init__(init).map_err(BuiltinBuildError::from)?;
    let runtime = ProductionHookRuntime {
        guardrail,
        base: base.clone(),
        client: ports.client.clone(),
        aws: ports.aws.clone(),
        model_cost: Arc::clone(&ports.model_cost),
        tool_calls: Arc::clone(&ports.tool_calls),
        tool_cache: ports.tool_calls.for_key(None),
        usage_cache: Arc::clone(&ports.usage_cache),
        routes: Arc::clone(&ports.routes),
        clock: Arc::clone(&ports.clock),
        runtime_endpoint: ports.environment.lookup("AWS_BEDROCK_RUNTIME_ENDPOINT"),
        region_name: ports.environment.lookup("AWS_REGION_NAME"),
        region: ports.environment.lookup("AWS_REGION"),
        bearer_token: ports
            .environment
            .lookup("AWS_BEARER_TOKEN_BEDROCK")
            .map(SecretString::from),
        now: SystemTime::now,
    };
    Ok(LiveGuardrail::Vendor(Box::new(BedrockVendor { runtime })))
}
pub(super) fn aws_optional_params(
    config: &BedrockGuardrailConfigModel,
) -> Result<OpaqueParams, BedrockGuardrailError> {
    let encoded = serde_json::to_value(config).map_err(BedrockGuardrailError::Encode)?;
    let fields: BTreeMap<String, GuardrailValue> =
        serde_json::from_value(encoded).map_err(BedrockGuardrailError::Encode)?;
    let aws = fields
        .into_iter()
        .filter(|(key, _value)| key.starts_with("aws_"));
    Ok(OpaqueParams(aws.collect()))
}
