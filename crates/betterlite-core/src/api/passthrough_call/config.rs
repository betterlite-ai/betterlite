use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_azure::passthrough::config::AzurePassthroughConfig;
use betterlite_azure::passthrough::logging::{NoChatReplyProjection, NoChatStreamAssembly};
use betterlite_config::sections::Section as _;
use betterlite_config::sections::azure_provider_globals;
use betterlite_context::resource_config_selection::passthrough::PassthroughConfigTag;
use betterlite_foundry::passthrough::plan::FoundryPassthroughPlan;
use betterlite_http::interactions::base::{ErrorClasses, ResponseHeaders};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_openai::error::{ProviderError, ProviderErrorParts};
use betterlite_openai::gigachat_passthrough::GigachatPassthroughConfig;
use betterlite_openai::hosted_vllm::passthrough::VllmPassthroughConfig;
use betterlite_openai::nvidia_nim_passthrough::NvidiaNimPassthroughConfig;
use betterlite_openai::openai_base_config::{Headers, Object};
use betterlite_openai::passthrough::transformation::types::{
    PassthroughError, PassthroughLogging, PassthroughSigning, PassthroughTarget,
    PassthroughUrlRequest, RelayedReply, RelayedResponse,
};
use betterlite_openai::passthrough::transformation::{
    BasePassthroughConfig, PassthroughStreamCollector, raw_bytes_collector,
};
use betterlite_openai::watsonx_auth::environment::WatsonxEnvironment;
use betterlite_openai::watsonx_passthrough::WatsonxPassthroughConfig;
use thiserror::Error;
use url::Url;

use super::aws::AwsFlavor;
use super::logged;
use super::ports::PassthroughPorts;
use super::success::PortStreamCollector;
use super::urls;

// LiteLLM's ValueError and provider exception text, kept apart so _handle_error can read the status
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error(transparent)]
    Passthrough(#[from] PassthroughError),
    #[error("{message}")]
    Message { status: u16, message: String },
    #[error("{message}")]
    ValueError { message: String },
    #[error("{}", .0.message)]
    Provider(Box<ProviderError>),
}

impl From<ProviderError> for ConfigError {
    fn from(error: ProviderError) -> Self {
        Self::Provider(Box::new(error))
    }
}

// a provider error with a status keeps it, and one without stays a ValueError, as LiteLLM's _handle_error reads them
pub(crate) const fn status_error(status: Option<u16>, message: String) -> ConfigError {
    match status {
        Some(code) => ConfigError::Message {
            status: code,
            message,
        },
        None => ConfigError::ValueError { message },
    }
}

// The error a step of the call raises before the send; _handle_error reads its status and text
pub(crate) struct FaultDetail {
    pub status: u16,
    pub synthesized: bool,
    pub message: String,
}

pub(crate) enum Fault {
    Failure(Box<FaultDetail>),
    Send(Box<TransportError>),
}

impl From<ConfigError> for Fault {
    fn from(error: ConfigError) -> Self {
        match error {
            ConfigError::Message { status, message } => Self::Failure(Box::new(FaultDetail {
                status,
                synthesized: false,
                message,
            })),
            ConfigError::ValueError { message } => Self::Failure(Box::new(FaultDetail {
                status: 500,
                synthesized: true,
                message,
            })),
            ConfigError::Passthrough(source) => Self::Failure(Box::new(FaultDetail {
                status: 500,
                synthesized: true,
                message: source.to_string(),
            })),
            ConfigError::Provider(provider) => Self::Failure(Box::new(FaultDetail {
                status: provider.status_code,
                synthesized: provider.status_code_is_synthesized,
                message: provider.message,
            })),
        }
    }
}

// The eight configs LiteLLM's pass-through factory returns, chosen by B5360's tag; the Arcs keep the caller's map, its ports and its body alive for the relay
pub struct PassthroughCallConfig {
    pub tag: PassthroughConfigTag,
    pub environment: Arc<BTreeMap<String, String>>,
    pub ports: PassthroughPorts,
    // update_environment_variables(request_data=...) leaves the body in model_call_details, and Azure's stream assembly counts its messages
    pub request_data: Arc<Object>,
}

// B10044's reader of the AZURE_* variables, shared by the Azure URL arm and its key branch
pub(crate) struct AzureGlobals {
    pub(crate) config: AzurePassthroughConfig,
    pub(crate) environment: azure_provider_globals::Environment,
}

pub(crate) fn azure_globals(
    environment: &BTreeMap<String, String>,
) -> Result<AzureGlobals, ConfigError> {
    let settings = azure_provider_globals::Raw::default()
        .convert(environment)
        .map_err(|error| ConfigError::ValueError {
            message: error.to_string(),
        })?;
    let config = AzurePassthroughConfig {
        api_base_env: settings.environment.api_base.clone(),
        api_key_env: settings.environment.api_key.clone(),
        model_call_details: None,
        chat_reply: NoChatReplyProjection,
        chat_stream: NoChatStreamAssembly,
    };
    Ok(AzureGlobals {
        config,
        environment: settings.environment,
    })
}

// the Foundry plan the azure_ai tag reads; get_llm_provider already applied AZURE_AI_API_BASE and AZURE_AI_API_KEY, so its env fields stay empty
pub(crate) fn foundry_plan<Reply, Stream>(
    litellm_params: Object,
    chat_reply: Reply,
    chat_stream: Stream,
) -> FoundryPassthroughPlan<Reply, Stream> {
    FoundryPassthroughPlan {
        global_api_base: None,
        global_api_key: None,
        azure: AzurePassthroughConfig {
            api_base_env: None,
            api_key_env: None,
            model_call_details: None,
            chat_reply,
            chat_stream,
        },
        ocr: None,
        litellm_params,
    }
}

impl BasePassthroughConfig for PassthroughCallConfig {
    type Error = ConfigError;
    type Logged = SuccessResult;

    // is_streaming_request reads the request data alone, so the VLLM config's environment stays unread
    fn is_streaming_request(&self, endpoint: &str, request_data: &Object) -> bool {
        match self.tag {
            PassthroughConfigTag::VLLM => {
                let vllm = VllmPassthroughConfig {
                    environment: &*self.environment,
                };
                vllm.is_streaming_request(endpoint, request_data)
            }
            PassthroughConfigTag::Bedrock | PassthroughConfigTag::BedrockMantle => {
                endpoint.contains("stream")
            }
            PassthroughConfigTag::Azure => {
                let config: AzurePassthroughConfig = AzurePassthroughConfig::default();
                config.is_streaming_request(endpoint, request_data)
            }
            PassthroughConfigTag::AzureAI => {
                let plan: FoundryPassthroughPlan =
                    foundry_plan(Object::new(), NoChatReplyProjection, NoChatStreamAssembly);
                plan.is_streaming_request(endpoint, request_data)
            }
            PassthroughConfigTag::GigaChat => {
                let config: GigachatPassthroughConfig = GigachatPassthroughConfig::default();
                config.is_streaming_request(endpoint, request_data)
            }
            PassthroughConfigTag::Watsonx => {
                let environment = WatsonxEnvironment::default();
                let config = WatsonxPassthroughConfig {
                    environment: &environment,
                };
                config.is_streaming_request(endpoint, request_data)
            }
            PassthroughConfigTag::NvidiaNim => {
                let config: NvidiaNimPassthroughConfig = NvidiaNimPassthroughConfig::default();
                config.is_streaming_request(endpoint, request_data)
            }
        }
    }

    fn get_complete_url(
        &self,
        request: &PassthroughUrlRequest<'_>,
    ) -> Result<(Url, String), Self::Error> {
        urls::complete_url(self, request)
    }

    // send.rs signs the two AWS tags through the port; every other config leaves the headers as sent
    fn sign_request(
        &self,
        headers: Headers,
        _context: &PassthroughSigning<'_>,
    ) -> Result<(Headers, Option<Vec<u8>>), Self::Error> {
        Ok((headers, None))
    }

    // normalize_logging_result asks the provider's config for the full reply's logged response
    fn logging_non_streaming_response(
        &self,
        target: &PassthroughTarget<'_>,
        response: &RelayedResponse<'_>,
        request_data: &Object,
        logging_obj: &mut dyn PassthroughLogging,
    ) -> Option<Self::Logged> {
        let reply = RelayedReply {
            response,
            headers: &[],
        };
        logged::logging_non_streaming_response(self, target, reply, request_data, logging_obj)
    }

    // the two Bedrock configs collect their event stream through the AWS port; every other config keeps the raw-bytes collector
    fn create_stream_collector(
        &self,
        target: &PassthroughTarget<'_>,
    ) -> Box<dyn PassthroughStreamCollector<Logged = Self::Logged> + Send + '_>
    where
        Self: Sized + Sync,
    {
        match self.tag {
            PassthroughConfigTag::Bedrock => Box::new(PortStreamCollector {
                inner: self.ports.aws.stream_collector(AwsFlavor::Bedrock, target),
            }),
            PassthroughConfigTag::BedrockMantle => Box::new(PortStreamCollector {
                inner: self.ports.aws.stream_collector(AwsFlavor::Mantle, target),
            }),
            PassthroughConfigTag::VLLM
            | PassthroughConfigTag::Watsonx
            | PassthroughConfigTag::Azure
            | PassthroughConfigTag::AzureAI
            | PassthroughConfigTag::GigaChat
            | PassthroughConfigTag::NvidiaNim => raw_bytes_collector(self, target),
        }
    }

    // RawBytesStreamCollector hands the joined lines here as LiteLLM's collector does
    fn handle_collected_chunks(
        &self,
        all_chunks: &[String],
        logging_obj: &mut dyn PassthroughLogging,
        target: &PassthroughTarget<'_>,
    ) -> Option<Self::Logged> {
        logged::handle_collected_chunks(self, all_chunks, logging_obj, target)
    }
}

// _handle_error maps a status failure to the provider's own error class through this trait
impl ErrorClasses for PassthroughCallConfig {
    type Error = ConfigError;

    fn get_error_class(
        &self,
        message: &str,
        status_code: u16,
        headers: &ResponseHeaders,
    ) -> Self::Error {
        let parts = ProviderErrorParts {
            status_code,
            message: message.to_owned(),
            headers: Some(
                headers
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect(),
            ),
            request: None,
            response: None,
            body: None,
            status_code_is_synthesized: false,
        };
        ConfigError::Provider(Box::new(ProviderError::from(parts)))
    }
}
