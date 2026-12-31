pub mod messages_stream;
pub mod ports;

mod attempt;
mod blocking;
mod calls;
mod messages_executor;
mod messages_input;
mod session;
mod support;

pub(crate) mod tests;

use std::sync::Arc;

use betterlite_models::decisions::Json;

use self::ports::MessagesAttempt;
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::executors::{DuplicateCallType, GenericExecutors};
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::types::AttemptScope;
use crate::router_completion::{CountKind, RouterCompletion};

use self::calls::PlainAttempt;
use self::messages_executor::MessagesExecutor;
use self::ports::{
    EndpointModels, FallbackControls, GenericDeployments, GenericFallbacks, GenericProviders,
    MessagesCall, MessagesEntry, MessagesEntryCall, RefusalChecks,
};

pub const ANTHROPIC_MESSAGES: &str = "anthropic_messages";
pub(crate) const BLOCKING_FUNCTION: &str = "generic_api_call";
pub(crate) const CACHING: &str = "caching";
pub(crate) const CUSTOM_LLM_PROVIDER: &str = "custom_llm_provider";
pub(crate) const ENDPOINT: &str = "endpoint";
pub(crate) const GENERIC_FUNCTION: &str = "_ageneric_api_call_with_fallbacks";
pub(crate) const MESSAGES: &str = "messages";
pub(crate) const METADATA_KEY: &str = "litellm_metadata";
pub(crate) const MID_STREAM_CONTROLS_KEY: &str = "_mid_stream_fallback_controls";
pub(crate) const MODEL: &str = "model";
pub(crate) const ORIGINAL_GENERIC_FUNCTION: &str = "original_generic_function";
pub(crate) const PASSTHROUGH_ON_NO_DEPLOYMENT: &str = "passthrough_on_no_deployment";
pub(crate) const PLAIN_ATTEMPT: &str = "_ageneric_api_call_with_fallbacks_helper";
pub(crate) const MESSAGES_ATTEMPT: &str =
    "_ageneric_api_call_with_fallbacks_anthropic_messages_attempt";
pub(crate) const SESSION: &str = "session";
pub(crate) const SPECIFIC_DEPLOYMENT: &str = "specific_deployment";

// The services a generic call reaches, each one a port because betterlite-sdk cannot depend on betterlite-router.
#[derive(Clone)]
pub struct RouterGenericParts {
    pub completion: RouterCompletion,
    pub fallbacks: Arc<dyn GenericFallbacks>,
    pub deployments: Arc<dyn GenericDeployments>,
    pub providers: Arc<dyn GenericProviders>,
    pub endpoints: Arc<dyn EndpointModels>,
    pub controls: Arc<dyn FallbackControls>,
    pub refusal: Arc<dyn RefusalChecks>,
    pub messages: Arc<dyn MessagesCall>,
    pub entry: Arc<dyn MessagesEntry>,
}

// Router's generic call types: the executors by name, the anthropic_messages entry, and the fallback walk behind it.
pub struct RouterGeneric {
    parts: RouterGenericParts,
    executors: GenericExecutors,
}

impl RouterGeneric {
    // factory_function's executor table for generic call types, with anthropic_messages registered here.
    pub fn new(
        parts: RouterGenericParts,
        executors: Vec<(String, Arc<dyn GenericCallExecutor>)>,
    ) -> Result<Self, DuplicateCallType> {
        let executor: Arc<dyn GenericCallExecutor> = Arc::new(MessagesExecutor {
            messages: Arc::clone(&parts.messages),
        });
        let mut registered = Vec::new();
        registered.push((String::from(ANTHROPIC_MESSAGES), executor));
        registered.extend(executors);
        Ok(Self {
            parts,
            executors: GenericExecutors::new(registered)?,
        })
    }

    // factory_function's async wrapper: the call type picks the entry.
    pub async fn generic_call(
        &self,
        request: GenericRequest,
    ) -> Result<GenericOutcome, GenericError> {
        let GenericRequest {
            call_type,
            args,
            logging,
            caller,
        } = request;
        let scope = AttemptScope { logging, caller };
        self.dispatch_generic_call_type(&call_type, args, &scope)
            .await
    }

    // _dispatch_generic_call_type: anthropic_messages keeps its mid-stream fallback entry; every other type takes the plain walk.
    pub async fn dispatch_generic_call_type(
        &self,
        call_type: &str,
        request: RequestMap,
        scope: &AttemptScope,
    ) -> Result<GenericOutcome, GenericError> {
        let executor = self.executors.executor(call_type)?;
        if call_type == ANTHROPIC_MESSAGES {
            return self.anthropic_messages(request).await;
        }
        let call = GenericRequest {
            call_type: call_type.to_owned(),
            args: request,
            logging: scope.logging.clone(),
            caller: scope.caller.clone(),
        };
        self.generic_call_with_fallbacks(executor, None, call).await
    }

    // Router.anthropic_messages and Router.aanthropic_messages: LiteLLM builds both from one factory call, so one method serves both.
    pub async fn anthropic_messages(
        &self,
        request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let executor = self.executors.executor(ANTHROPIC_MESSAGES)?;
        // the messages route hands the walk no request state yet (B10282)
        let call = MessagesEntryCall {
            router: self,
            executor,
            request: GenericRequest {
                call_type: String::from(ANTHROPIC_MESSAGES),
                args: request,
                logging: None,
                caller: None,
            },
        };
        self.parts.entry.with_streaming_fallbacks(call).await
    }

    // every attempt of the walk, retries and fallback hops included, hands its executor the call's handle and caller
    pub async fn generic_call_with_fallbacks(
        &self,
        executor: Arc<dyn GenericCallExecutor>,
        attempt: Option<Arc<dyn MessagesAttempt>>,
        call: GenericRequest,
    ) -> Result<GenericOutcome, GenericError> {
        let GenericRequest {
            call_type,
            args: mut request,
            logging,
            caller,
        } = call;
        let model = support::text_argument(&request, MODEL)?;
        request.insert(String::from(MODEL), Json::Text(model.clone()));
        request.insert(
            String::from(ORIGINAL_GENERIC_FUNCTION),
            Json::Text(call_type.clone()),
        );
        // async_function_with_fallbacks keeps one compaction state per call, which every retry and fallback hop shares
        let compaction = self.parts.completion.parts.compaction.begin(&call_type);
        let plain = PlainAttempt {
            parts: self.parts.clone(),
            executor,
            call_type,
            compaction,
            scope: AttemptScope {
                logging,
                caller: caller.clone(),
            },
        };
        let walker = calls::attempt_for(plain, attempt, &mut request);
        self.parts
            .fallbacks
            .update(&model, &mut request, METADATA_KEY)
            .map_err(|error| GenericError::from(error.class))?;
        let run = self.parts.completion.fallback_run(request, caller);
        self.parts.fallbacks.run(Box::new(run), walker).await
    }

    pub async fn generic_call_blocking(
        &self,
        call_type: &str,
        executor: Arc<dyn GenericCallExecutor>,
        mut request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let group = support::text_argument(&request, MODEL)?;
        let outcome =
            blocking::blocking_call(&self.parts, call_type, &executor, &group, &mut request).await;
        if let Err(error) = outcome {
            self.parts.completion.record_count(&group, CountKind::Fail);
            return Err(error);
        }
        outcome
    }
}
