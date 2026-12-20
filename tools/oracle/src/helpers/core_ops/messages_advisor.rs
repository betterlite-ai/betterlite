use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::tls::Verification;
use betterlite_core::api::messages_advisor::handler::AdvisorOrchestrationHandler;
use betterlite_core::api::messages_advisor::settings::{AdvisorFlag, AdvisorSettings};
use betterlite_core::api::messages_advisor::sub_call::{
    AdvisorRequestIds, AdvisorSubCall, AdvisorSubCalls,
};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_execute::seams::{
    InterceptorRequest, MessagesInterceptor,
};
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Builder;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    settings: Settings,
    call: Call,
    executor: Vec<Json>,
    advisor: Vec<Json>,
}

// A bool on the wire; the newtype keeps struct_excessive_bools off the case input.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(transparent)]
struct Flag(bool);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    allow_client_side_credentials: bool,
    user_url_validation: bool,
    tls_verification_disabled: Flag,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    model: String,
    messages: Vec<Json>,
    #[serde(default)]
    tools: Option<Vec<Json>>,
    #[serde(default)]
    stream: bool,
    max_tokens: i64,
    #[serde(default)]
    custom_llm_provider: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    api_base: Option<String>,
    #[serde(default)]
    metadata: Option<Json>,
    #[serde(default)]
    kwargs: IndexMap<String, Json>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        if input.call.stream {
            return Err(invalid(
                "stream advisor requests are covered by the Rust behavior tests",
            ));
        }
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|source| invalid(&source.to_string()))?;
        let script = Arc::new(Script {
            executor: Mutex::new(VecDeque::from(input.executor.clone())),
            advisor: Mutex::new(VecDeque::from(input.advisor.clone())),
            calls: Mutex::new(Vec::new()),
        });
        let settings = AdvisorSettings {
            allow_client_side_credentials: input.settings.allow_client_side_credentials,
            tls_verification_disabled: AdvisorFlag(input.settings.tls_verification_disabled.0),
            user_url_validation: input.settings.user_url_validation,
        };
        let ids: AdvisorRequestIds = Arc::new(|| "generated-parent".to_owned());
        let validator = UrlValidator::new(SystemResolver, &[], &Verification::Enabled);
        let transports = Arc::clone(&script);
        let url_validation = Arc::new(validator);
        let handler = AdvisorOrchestrationHandler {
            settings,
            transports,
            ids,
            url_validation,
        };
        let api_key = input.call.api_key.clone().map(SecretString::from);
        let request = sub_call_request(input, api_key.as_ref());
        outcome(
            runtime.block_on(MessagesInterceptor::handle(&handler, &request)),
            &script,
        )
    }
}

fn sub_call_request<'call>(
    input: &'call Input,
    api_key: Option<&'call SecretString>,
) -> InterceptorRequest<'call> {
    InterceptorRequest {
        model: &input.call.model,
        messages: &input.call.messages,
        tools: input.call.tools.as_deref(),
        stream: input.call.stream,
        max_tokens: input.call.max_tokens,
        custom_llm_provider: input.call.custom_llm_provider.as_deref(),
        api_key,
        api_base: input.call.api_base.as_deref(),
        metadata: input.call.metadata.as_ref(),
        stop_sequences: None,
        system: None,
        temperature: None,
        thinking: None,
        tool_choice: None,
        top_k: None,
        top_p: None,
        kwargs: &input.call.kwargs,
    }
}

fn outcome(
    result: Result<MessagesEntryResult, MessagesExecuteError>,
    script: &Script,
) -> HelperResult {
    match result {
        Ok(MessagesEntryResult::Response(response)) => {
            let calls = script
                .calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            Ok(json!({ "outcome": response, "calls": calls }))
        }
        Ok(MessagesEntryResult::Stream(_)) => Err(invalid(
            "a stream result is not part of the helper protocol",
        )),
        Ok(MessagesEntryResult::None) => Err(invalid(
            "the advisor handler declined a request it was asked to handle",
        )),
        Err(MessagesExecuteError::Raised(exception)) => Err(Box::new(HelperError {
            class: exception.class,
            status: exception.status,
            error_type: Some(None),
            param: Some(None),
            code: Some(None),
            message: exception.message,
        })),
        Err(other) => Err(invalid(&other.to_string())),
    }
}

struct Script {
    executor: Mutex<VecDeque<Json>>,
    advisor: Mutex<VecDeque<Json>>,
    calls: Mutex<Vec<Value>>,
}

#[async_trait]
impl AdvisorSubCalls for Script {
    fn serves(&self, _model: &str) -> bool {
        false
    }

    async fn executor(&self, call: AdvisorSubCall<'_>) -> Result<Json, MessagesExecuteError> {
        self.record("executor", &call);
        pop(&self.executor)
    }

    async fn routed(&self, call: AdvisorSubCall<'_>) -> Result<Json, MessagesExecuteError> {
        self.record("advisor_routed", &call);
        pop(&self.advisor)
    }

    async fn direct(&self, call: AdvisorSubCall<'_>) -> Result<Json, MessagesExecuteError> {
        self.record("advisor", &call);
        pop(&self.advisor)
    }
}

impl Script {
    fn record(&self, role: &str, call: &AdvisorSubCall<'_>) {
        let view = json!({
            "role": role,
            "model": call.model,
            "messages": call.messages,
            "tools": call.tools,
            "stream": call.stream,
            "max_tokens": call.max_tokens,
            "custom_llm_provider": call.custom_llm_provider,
            "api_key": call.api_key.map(|secret| secret.expose_secret().to_owned()),
            "api_base": call.api_base,
            "metadata": call.metadata,
            "kwargs": call.kwargs,
        });
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(view);
    }
}

fn pop(queue: &Mutex<VecDeque<Json>>) -> Result<Json, MessagesExecuteError> {
    let mut answers = queue.lock().unwrap_or_else(PoisonError::into_inner);
    answers.pop_front().ok_or_else(|| {
        MessagesExecuteError::Raised(Box::new(RaisedException {
            class: "ScriptExhausted".to_owned(),
            message: "the script ran out of answers".to_owned(),
            status: None,
            kind: None,
            param: None,
            code: None,
        }))
    })
}

fn invalid(message: &str) -> Box<HelperError> {
    Box::new(HelperError {
        class: "InvalidInput".to_owned(),
        status: None,
        error_type: Some(None),
        param: Some(None),
        code: Some(None),
        message: message.to_owned(),
    })
}
