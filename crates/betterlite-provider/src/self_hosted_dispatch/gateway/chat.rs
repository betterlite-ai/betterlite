use crate::prepared::TextHeaders;
use crate::prepared::body::headers::{CallerHeaders as _, sources::generated_sources};
use betterlite_openai::request::HeaderEntries;
use std::collections::BTreeMap;

use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::chat_choices::endpoint;
use betterlite_openai::compatible_wire::{EndpointType, validate_environment};
use betterlite_openai::local_servers::{docker_model_runner, oobabooga};
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers as OpenAiHeaders};
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::message_content::Message;
use http::{HeaderMap, Method};
use secrecy::SecretString;
use url::Url;

use crate::operation::{ChatOperation, OperationError};
use crate::prepared::body::headers::{
    HostedAuth as Auth, compatible_headers, merge_header_entries, supplied_error, wire_headers,
};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest};
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::SelfHostedPrepared;
use crate::self_hosted_dispatch::call::CompletionCall;
use crate::self_hosted_dispatch::chat::{complete_lemonade, dispatch as dispatch_arm};
use crate::self_hosted_dispatch::context::{
    DispatchContext, DispatchSettings, first_nonempty, first_secret,
};
use crate::self_hosted_dispatch::handler::{ChatCompletionHandler, HandlerError};
use crate::self_hosted_dispatch::logging;
use crate::self_hosted_dispatch::native::{ChatCall, NativeCall};
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;
use crate::transform_retry::TransformRetry;

use super::params;
use super::{TEXT_COMPLETION_ROUTE, call_logging, dispatch_error, failure, missing_base, raised};

mod body;

// The values the member's arm resolved, whether B8157's dispatch or _complete_custom_openai's chain
struct Resolved {
    api_base: Option<String>,
    api_key: Option<SecretString>,
    headers: Option<BTreeMap<String, String>>,
    optional_params: Object,
}

// One chat prepare's inputs, read by every step below.
pub(super) struct ChatPrepare<'call> {
    pub(super) member: SelfHosted,
    pub(super) deployment: &'call Deployment,
    pub(super) catalog: &'call CatalogCapabilities,
    pub(super) runtime: &'call SelfHostedRuntime,
    pub(super) stream: bool,
}

pub(super) fn prepare(
    prepare: &ChatPrepare<'_>,
    operation: &ChatOperation,
) -> Result<PreparedRequest, OperationError> {
    let member = prepare.member;
    let optional = params::chat_options(
        member,
        operation,
        prepare.deployment,
        prepare.catalog,
        prepare.stream,
    )?;
    let messages: Vec<Message> =
        logging::convert(&operation.request.messages).map_err(dispatch_error)?;
    let request = &operation.request;
    let caller_headers = if member.is_native() {
        request.supplied_headers()
    } else {
        request.caller_headers()
    }
    .map_err(supplied_error)?;
    let resolved = prepare.resolved(&optional, &messages, caller_headers.as_ref())?;
    if member.is_native() {
        return Ok(native_request(prepare, operation, messages, resolved));
    }
    let ordered = request.caller_entries().map_err(supplied_error)?;
    let (url, headers) = prepare.wire(
        resolved.api_base.as_deref(),
        resolved.api_key.as_ref(),
        resolved.headers,
        &ordered,
    )?;
    let mut optional_params = resolved.optional_params;
    if prepare.stream {
        params::custom_openai_stream_options(
            member,
            prepare.deployment,
            &url,
            &mut optional_params,
        )?;
    }
    assemble(prepare, operation, &optional_params, &url, headers)
}

fn native_request(
    prepare: &ChatPrepare<'_>,
    operation: &ChatOperation,
    messages: Vec<Message>,
    resolved: Resolved,
) -> PreparedRequest {
    let mut headers = TextHeaders::current()
        .map(|text| text.sources())
        .unwrap_or_default();
    for (name, value) in generated_sources(resolved.headers.unwrap_or_default()) {
        headers.entry(name).or_insert(value);
    }
    let call = ChatCall {
        member: prepare.member,
        model: prepare.deployment.model.clone(),
        client_model: operation.request.model.clone(),
        stream: prepare.stream,
        api_base: resolved.api_base,
        headers,
        optional_params: resolved.optional_params,
        messages,
        timeout: prepare.deployment.timeout,
        text_completion: operation
            .request
            .passthrough
            .contains_key(TEXT_COMPLETION_ROUTE),
        request: operation.request.clone(),
    };
    PreparedRequest::SelfHosted(SelfHostedPrepared::Native(NativeCall::Chat(Box::new(call))))
}

// The call's body, URL and headers assembled into the request the executor sends or streams.
fn assemble(
    prepare: &ChatPrepare<'_>,
    operation: &ChatOperation,
    optional_params: &Object,
    url: &str,
    headers: HeaderMap,
) -> Result<PreparedRequest, OperationError> {
    let body = body::chat_body(
        prepare.member,
        prepare.deployment,
        operation,
        optional_params,
    )?;
    let prepared = PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url: Url::parse(url)
                .map_err(|source| failure(format!("the {url} is not a URL: {source}")))?,
            headers,
            body: serde_json::to_vec(&body).map_err(|source| OperationError::Encode { source })?,
            deadline: prepare.deployment.timeout,
            body_limit: None,
        },
        retry: TransformRetry::DISABLED,
        client_model: operation.request.model.clone(),
    };
    Ok(if prepare.stream {
        PreparedRequest::Stream(Box::new(prepared))
    } else {
        PreparedRequest::Chat(Box::new(prepared))
    })
}

impl ChatPrepare<'_> {
    fn resolved(
        &self,
        optional: &Object,
        messages: &[Message],
        headers: Option<&OpenAiHeaders>,
    ) -> Result<Resolved, OperationError> {
        let litellm_params = Object::new();
        let context = DispatchContext {
            acompletion: true,
            // the adapter reads only the Deployment's own value; an empty base is None
            api_base: Some(self.deployment.api_base.as_str()).filter(|base| !base.is_empty()),
            api_key: self.deployment.api_key.as_ref(),
            custom_llm_provider: self.member.slug(),
            headers,
            litellm_params: &litellm_params,
            messages,
            model: &self.deployment.model,
            optional_params: optional,
            stream: self.stream.then_some(true),
            timeout: Some(self.deployment.timeout),
            settings: DispatchSettings::from(&self.runtime.settings),
        };
        self.resolve(&context)
    }

    // The key and base chains run once, in B8157's arms; the four custom_openai members take _complete_custom_openai's chain.
    fn resolve(&self, context: &DispatchContext<'_>) -> Result<Resolved, OperationError> {
        if let Some(call) = self.arm_call(context)? {
            return Ok(Resolved {
                api_base: call.api_base,
                api_key: call.api_key,
                headers: call.headers,
                optional_params: call.optional_params,
            });
        }
        let settings = DispatchSettings::from(&self.runtime.settings);
        Ok(Resolved {
            api_base: first_nonempty([context.api_base, settings.api_base]),
            api_key: first_secret([context.api_key, settings.api_key]),
            headers: context.headers.cloned(),
            optional_params: context.optional_params.clone(),
        })
    }

    fn arm_call(
        &self,
        context: &DispatchContext<'_>,
    ) -> Result<Option<CompletionCall>, OperationError> {
        let (mut state, env) = call_logging(self.runtime, &self.deployment.model)?;
        let mut log = LogContext {
            state: &mut state,
            env: &env,
        };
        let capture = Capture;
        let reply = if self.member == SelfHosted::HostedVllm {
            dispatch_arm(ChatConfigTag::HostedVllmChat, context, &capture, &mut log)
        } else if self.member == SelfHosted::Oobabooga {
            dispatch_arm(ChatConfigTag::Oobabooga, context, &capture, &mut log)
        } else if self.member == SelfHosted::Vllm {
            dispatch_arm(ChatConfigTag::Vllm, context, &capture, &mut log)
        } else if self.member == SelfHosted::Lemonade {
            Some(complete_lemonade(context, &capture))
        } else if self.member == SelfHosted::Ollama {
            dispatch_arm(ChatConfigTag::Ollama, context, &capture, &mut log)
        } else if self.member == SelfHosted::OllamaChat {
            dispatch_arm(ChatConfigTag::OllamaChat, context, &capture, &mut log)
        } else if self.member == SelfHosted::Triton {
            dispatch_arm(ChatConfigTag::Triton, context, &capture, &mut log)
        } else if self.member == SelfHosted::Petals {
            dispatch_arm(ChatConfigTag::Petals, context, &capture, &mut log)
        } else {
            return Ok(None);
        };
        reply.map_or_else(
            || Ok(None),
            |result| result.map(Some).map_err(dispatch_error),
        )
    }

    fn compatible_url(&self, base: Option<&str>) -> Result<String, OperationError> {
        if base.is_none()
            && matches!(
                self.member,
                SelfHosted::HostedVllm | SelfHosted::LmStudio | SelfHosted::Xinference
            )
        {
            return Err(missing_base(self.member));
        }
        Ok(if self.member == SelfHosted::DockerModelRunner {
            docker_model_runner::complete_url(base)
        } else {
            endpoint::complete_url(base)
        })
    }

    fn wire(
        &self,
        base: Option<&str>,
        key: Option<&SecretString>,
        supplied: Option<OpenAiHeaders>,
        ordered: &HeaderEntries,
    ) -> Result<(String, HeaderMap), OperationError> {
        if self.member == SelfHosted::Oobabooga {
            let url = oobabooga::completion_url(&self.deployment.model, base)
                .map_err(|error| raised(Some(error.status_code), error.message))?;
            let entries: HeaderEntries = oobabooga::validate_environment(key).into_iter().collect();
            let headers = wire_headers(&Auth::Raw, &entries, self.deployment)?;
            return Ok((url, headers));
        }
        if self.member == SelfHosted::Lemonade {
            let (url, validated) =
                validate_environment(key, base, EndpointType::ChatCompletions, supplied, false)
                    .map_err(|error| raised(Some(error.status_code), error.message))?;
            let entries = merge_header_entries(ordered, &validated);
            let headers = wire_headers(&Auth::Raw, &entries, self.deployment)?;
            return Ok((url, headers));
        }
        let url = self.compatible_url(base)?;
        if matches!(
            self.member,
            SelfHosted::LmStudio
                | SelfHosted::Xinference
                | SelfHosted::Llamafile
                | SelfHosted::DockerModelRunner
        ) {
            let headers = compatible_headers(key, ordered, self.deployment)?;
            return Ok((url, headers));
        }
        let headers = wire_headers(&Auth::Keyed(key), ordered, self.deployment)?;
        Ok((url, headers))
    }
}

// The handler whose complete returns a clone of the call its arm resolved, so B8157's key and base chains run once.
struct Capture;

impl ChatCompletionHandler for Capture {
    type Reply = CompletionCall;

    fn complete(&self, call: &CompletionCall) -> Result<CompletionCall, HandlerError> {
        Ok(call.clone())
    }
}
