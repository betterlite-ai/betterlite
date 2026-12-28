use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::SystemTime;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_records::invocation::{
    GuardrailHookName, GuardrailInvocation,
};
use betterlite_guardrails::guardrail_records::record::GuardrailSpanSink;
use betterlite_guardrails::model_armor::config::ModelArmorGuardrail;
use betterlite_guardrails::model_armor::hooks::error_handling::HookError;
use betterlite_guardrails::model_armor::hooks::{HookContext, ModelArmorHooks};
use betterlite_guardrails::model_armor::transport::ModelArmorTransport;

use super::call_response;
use super::stream_flow;
use super::tokens::VertexArmorTokens;
use super::tokens::error::ArmorTokenError;
use crate::guardrail_dispatch::stream::VendorStream;
use crate::guardrail_dispatch::vendor_hook::{HookFuture, VendorHook};
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;

pub(super) struct ModelArmorVendor {
    pub(super) guardrail: ModelArmorGuardrail,
    pub(super) transport: ModelArmorTransport<VertexArmorTokens>,
    pub(super) fail_on_error: bool,
    pub(super) skip_unscannable_attachments: bool,
    pub(super) sink: Arc<dyn GuardrailSpanSink + Send + Sync>,
    pub(super) clock: Arc<dyn InvocationClock>,
}

struct HookState {
    invocation: GuardrailInvocation,
    suppressed: BTreeSet<String>,
}

impl HookState {
    fn begin(
        hook: GuardrailHookName,
        data: &Object,
        inputs: Option<&GuardrailApiInputs>,
        now: SystemTime,
    ) -> Result<Self, GuardrailFailure> {
        match GuardrailInvocation::begin(hook, data, inputs, now) {
            Ok(invocation) => Ok(Self {
                invocation,
                suppressed: BTreeSet::new(),
            }),
            Err(error) => Err(GuardrailFailure::Other(error.to_string())),
        }
    }

    fn context<'call>(
        &'call mut self,
        sink: &'call (dyn GuardrailSpanSink + Sync),
        log_target: Option<&'call mut GuardrailLogTarget>,
    ) -> HookContext<'call> {
        HookContext {
            suppressed: &self.suppressed,
            invocation: &mut self.invocation,
            sink,
            log_target,
            model_call_details: None,
        }
    }
}

#[derive(Clone, Copy)]
enum RequestPhase {
    PreCall,
    Moderation,
}

impl RequestPhase {
    const fn hook_name(self) -> GuardrailHookName {
        match self {
            Self::PreCall => GuardrailHookName::PreCall,
            Self::Moderation => GuardrailHookName::Moderation,
        }
    }
}

fn hook_failure(error: HookError<ArmorTokenError>) -> GuardrailFailure {
    match error {
        HookError::Blocked { status, detail } => GuardrailFailure::HttpObject { status, detail },
        other @ (HookError::Api(_)
        | HookError::Transport(_)
        | HookError::Selection(_)
        | HookError::Field(_)
        | HookError::Response(_)
        | HookError::Metadata(_)
        | HookError::Record { .. }
        | HookError::Json { .. }) => GuardrailFailure::Other(other.to_string()),
    }
}

impl ModelArmorVendor {
    fn hooks(&self) -> ModelArmorHooks<'_, VertexArmorTokens> {
        ModelArmorHooks {
            guardrail: &self.guardrail,
            transport: &self.transport,
            fail_on_error: self.fail_on_error,
            skip_unscannable_attachments: self.skip_unscannable_attachments,
            clock: SystemTime::now,
        }
    }

    async fn run_request_hook(
        &self,
        data: &mut Object,
        call_type: &str,
        phase: RequestPhase,
    ) -> Result<(), GuardrailFailure> {
        let mut state = HookState::begin(phase.hook_name(), data, None, self.clock.now())?;
        let mut context = state.context(self.sink.as_ref(), None);
        let hooks = self.hooks();
        let outcome = match phase {
            RequestPhase::PreCall => hooks.pre_call(data, Some(call_type), &mut context).await,
            RequestPhase::Moderation => hooks.moderation(data, Some(call_type), &mut context).await,
        };
        outcome.map_err(hook_failure)
    }
}

macro_rules! forward_request_hook {
    ($name:ident, $key:ty, $output:ty, $phase:expr, $result:expr) => {
        fn $name<'call>(
            &'call self,
            _key: $key,
            data: &'call mut Object,
            call_type: &'call str,
        ) -> HookFuture<'call, $output> {
            Box::pin(async move {
                self.run_request_hook(data, call_type, $phase).await?;
                $result(data)
            })
        }
    };
}

impl VendorHook for ModelArmorVendor {
    fn class_name(&self) -> &'static str {
        "ModelArmorGuardrail"
    }

    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            apply_guardrail: true,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: true,
                moderation: true,
            },
            post_call: PostCallHooks {
                success: true,
                failure: false,
            },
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

    forward_request_hook!(
        pre_call,
        &'call UserAPIKeyAuth,
        PreCallOutcome,
        RequestPhase::PreCall,
        |data: &mut Object| -> Result<PreCallOutcome, GuardrailFailure> {
            Ok(PreCallOutcome::Data(data.clone()))
        }
    );
    forward_request_hook!(
        moderation,
        Option<&'call UserAPIKeyAuth>,
        (),
        RequestPhase::Moderation,
        |_data: &mut Object| -> Result<(), GuardrailFailure> { Ok(()) }
    );

    fn post_call_success<'call>(
        &'call self,
        _key: Option<&'call UserAPIKeyAuth>,
        data: &'call mut Object,
        response: &'call mut GuardrailValue,
    ) -> HookFuture<'call, Option<GuardrailValue>> {
        Box::pin(async move {
            let mut call = call_response::parse(response);
            let mut state = HookState::begin(
                GuardrailHookName::PostCallSuccess,
                data,
                None,
                self.clock.now(),
            )?;
            let mut context = state.context(self.sink.as_ref(), None);
            self.hooks()
                .post_call_success(data, &mut call, &mut context)
                .await
                .map_err(hook_failure)?;
            call_response::write_back(response, &call);
            Ok(Some(response.clone()))
        })
    }

    fn streaming_iterator<'call>(
        &'call self,
        stream: VendorStream<'call>,
    ) -> HookFuture<'call, Option<VendorStream<'call>>> {
        Box::pin(async move {
            let VendorStream {
                key: _key,
                data,
                input,
                output,
            } = stream;
            if !stream_flow::selected(&self.guardrail, data)? {
                stream_flow::relay(input, output).await;
                return Ok(None);
            }
            let chunks = stream_flow::collect(input).await;
            let result = stream_flow::run(self, data, chunks).await?;
            stream_flow::send(result, output).await;
            Ok(None)
        })
    }

    fn apply_guardrail<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        input_type: GuardrailInputType,
        log: Option<&'call mut GuardrailLogTarget>,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        Box::pin(async move {
            let mut state = HookState::begin(
                GuardrailHookName::ApplyGuardrail,
                data,
                Some(&inputs),
                self.clock.now(),
            )?;
            let mut context = state.context(self.sink.as_ref(), log);
            self.hooks()
                .apply_guardrail(inputs, data, input_type, &mut context)
                .await
                .map_err(hook_failure)
        })
    }
}
