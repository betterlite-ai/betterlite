use std::collections::BTreeMap;

use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::chat_choices::endpoint;
use betterlite_openai::chat_content::{ChatContent, Mode, RefuseDownloads};
use betterlite_openai::compatible_wire::{EndpointType, header_map, validate_environment};
use betterlite_openai::hosted_vllm;
use betterlite_openai::local_servers::{docker_model_runner, oobabooga};
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers as OpenAiHeaders};
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::message_content::Message;
use http::header::ACCEPT;
use http::{HeaderMap, HeaderValue, Method};
use secrecy::SecretString;
use url::Url;

use crate::operation::{ChatOperation, OperationError};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest};
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::call::CompletionCall;
use crate::self_hosted_dispatch::chat::{complete_lemonade, dispatch as dispatch_arm};
use crate::self_hosted_dispatch::context::{
    DispatchContext, DispatchSettings, first_nonempty, first_secret,
};
use crate::self_hosted_dispatch::handler::{ChatCompletionHandler, HandlerError};
use crate::self_hosted_dispatch::logging;
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;
use crate::transform_retry::TransformRetry;

use super::params;
use super::{
    call_logging, dispatch_error, failure, flatten_extra, missing_base, raised,
    sensitive_credentials, unavailable,
};

// The values the member's arm resolved, whether B8157's dispatch or _complete_custom_openai's chain
struct Resolved {
    api_base: Option<String>,
    api_key: Option<SecretString>,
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
    let usage = params::StreamUsage {
        stream: prepare.stream,
        always_include: prepare.runtime.always_include_stream_usage,
    };
    let optional = params::chat_options(
        member,
        operation,
        prepare.deployment,
        prepare.catalog,
        usage,
    )?;
    let messages: Vec<Message> =
        logging::convert(&operation.request.messages).map_err(dispatch_error)?;
    let litellm_params = Object::new();
    let context = DispatchContext {
        acompletion: true,
        // the adapter reads only the Deployment's own value; an empty base is None
        api_base: Some(prepare.deployment.api_base.as_str()).filter(|base| !base.is_empty()),
        api_key: prepare.deployment.api_key.as_ref(),
        custom_llm_provider: member.slug(),
        headers: None,
        litellm_params: &litellm_params,
        messages: &messages,
        model: &prepare.deployment.model,
        optional_params: &optional,
        stream: prepare.stream.then_some(true),
        timeout: Some(prepare.deployment.timeout),
        settings: DispatchSettings::from(&prepare.runtime.settings),
    };
    let resolved = prepare.resolve(&context)?;
    let (url, headers) = prepare.wire(&resolved)?;
    assemble(prepare, operation, &resolved.optional_params, &url, headers)
}

// The four native members' resolved call, with the base, key and headers B8157's arms settle, for B10234's own transforms.
pub(crate) fn native_call(
    member: SelfHosted,
    operation: &ChatOperation,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    runtime: &SelfHostedRuntime,
    stream: bool,
) -> Result<CompletionCall, OperationError> {
    let usage = params::StreamUsage {
        stream,
        always_include: runtime.always_include_stream_usage,
    };
    let optional = params::chat_options(member, operation, deployment, catalog, usage)?;
    let messages: Vec<Message> =
        logging::convert(&operation.request.messages).map_err(dispatch_error)?;
    let litellm_params = Object::new();
    let context = DispatchContext {
        acompletion: true,
        api_base: Some(deployment.api_base.as_str()).filter(|base| !base.is_empty()),
        api_key: deployment.api_key.as_ref(),
        custom_llm_provider: member.slug(),
        headers: None,
        litellm_params: &litellm_params,
        messages: &messages,
        model: &deployment.model,
        optional_params: &optional,
        stream: stream.then_some(true),
        timeout: Some(deployment.timeout),
        settings: DispatchSettings::from(&runtime.settings),
    };
    let prepare = ChatPrepare {
        member,
        deployment,
        catalog,
        runtime,
        stream,
    };
    prepare
        .arm_call(&context)?
        .ok_or_else(|| unavailable(member))
}

// The call's body, URL and headers assembled into the request the executor sends or streams.
fn assemble(
    prepare: &ChatPrepare<'_>,
    operation: &ChatOperation,
    optional_params: &Object,
    url: &str,
    headers: HeaderMap,
) -> Result<PreparedRequest, OperationError> {
    let body = prepare.body(operation, optional_params)?;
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
    // The key and base chains run once, in B8157's arms; the four custom_openai members take _complete_custom_openai's chain.
    fn resolve(&self, context: &DispatchContext<'_>) -> Result<Resolved, OperationError> {
        if let Some(call) = self.arm_call(context)? {
            return Ok(Resolved {
                api_base: call.api_base,
                api_key: call.api_key,
                optional_params: call.optional_params,
            });
        }
        let settings = DispatchSettings::from(&self.runtime.settings);
        Ok(Resolved {
            api_base: first_nonempty([context.api_base, settings.api_base]),
            api_key: first_secret([context.api_key, settings.api_key]),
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

    fn body(&self, operation: &ChatOperation, optional: &Object) -> Result<Object, OperationError> {
        if self.member == SelfHosted::Oobabooga {
            return oobabooga::completion_body(
                &self.deployment.model,
                &operation.request.messages,
                optional,
                &RefuseDownloads,
            )
            .map_err(|error| raised(None, error.to_string()));
        }
        let messages = self.transform_messages(operation)?;
        let environment = BTreeMap::new();
        let mut body = ChatContent {
            model: &self.deployment.model,
            messages: &messages,
            optional_params: optional,
            provider: Some(self.member.slug()),
            api_base: None,
            global_api_base: None,
            openai_system_messages_first: false,
            environment: &environment,
            downloads: &RefuseDownloads,
        }
        .transform(Mode::Sync)
        .map_err(|error| raised(Some(error.status_code()), error.to_string()))?
        .to_body()
        .map_err(|error| raised(Some(error.status_code()), error.to_string()))?;
        flatten_extra(&mut body)?;
        Ok(body)
    }

    // hosted_vllm and docker_model_runner override _transform_messages; the other members use the request's own list
    fn transform_messages(
        &self,
        operation: &ChatOperation,
    ) -> Result<Vec<ChatMessage>, OperationError> {
        if self.member == SelfHosted::HostedVllm {
            return hosted_vllm::chat::messages::transform_messages(
                &self.deployment.model,
                &operation.request.messages,
                &RefuseDownloads,
            )
            .map_err(|error| raised(None, error.to_string()));
        }
        if self.member == SelfHosted::DockerModelRunner {
            return docker_model_runner::transform_messages(
                &self.deployment.model,
                &operation.request.messages,
                &RefuseDownloads,
            )
            .map_err(|error| raised(None, error.to_string()));
        }
        Ok(operation.request.messages.clone())
    }

    fn wire(&self, resolved: &Resolved) -> Result<(String, HeaderMap), OperationError> {
        let member = self.member;
        if member == SelfHosted::Oobabooga {
            let url =
                oobabooga::completion_url(&self.deployment.model, resolved.api_base.as_deref())
                    .map_err(|error| raised(Some(error.status_code), error.message))?;
            let headers = oobabooga::validate_environment(resolved.api_key.as_ref());
            return Ok((url, self.headers(&headers)?));
        }
        if member == SelfHosted::Lemonade {
            let (url, headers) = validate_environment(
                resolved.api_key.as_ref(),
                resolved.api_base.as_deref(),
                EndpointType::ChatCompletions,
                None,
                false,
            )
            .map_err(|error| raised(Some(error.status_code), error.message))?;
            return Ok((url, self.headers(&headers)?));
        }
        let base = resolved.api_base.as_deref();
        if base.is_none()
            && (member == SelfHosted::HostedVllm
                || member == SelfHosted::LmStudio
                || member == SelfHosted::Xinference)
        {
            return Err(missing_base(member));
        }
        let url = if member == SelfHosted::DockerModelRunner {
            docker_model_runner::complete_url(base)
        } else {
            endpoint::complete_url(base)
        };
        let headers =
            endpoint::validate_environment(resolved.api_key.as_ref(), &OpenAiHeaders::new());
        Ok((url, self.headers(&headers)?))
    }

    fn headers(&self, headers: &OpenAiHeaders) -> Result<HeaderMap, OperationError> {
        let mut map = sensitive_credentials(
            header_map(headers).map_err(|error| raised(None, error.to_string()))?,
        );
        if self.stream {
            map.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        }
        Ok(map)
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
