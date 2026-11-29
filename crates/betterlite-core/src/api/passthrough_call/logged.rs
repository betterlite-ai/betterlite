use betterlite_azure::passthrough::chat_reply::OpenAiChatReplyProjection;
use betterlite_azure::passthrough::config::AzurePassthroughConfig;
use betterlite_azure::passthrough::logging::AzureRelayedLog;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::resource_config_selection::passthrough::PassthroughConfigTag;
use betterlite_foundry::passthrough::plan::FoundryPassthroughPlan;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::passthrough_logging_state::response::PassThroughResponse;
use betterlite_models::decisions::Json;
use betterlite_openai::gigachat_passthrough::{
    GigachatPassthroughConfig, GigachatPassthroughLogged,
};
use betterlite_openai::nvidia_nim_passthrough::NvidiaNimPassthroughConfig;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::passthrough::transformation::BasePassthroughConfig;
use betterlite_openai::passthrough::transformation::types::{
    PassthroughLogging, PassthroughTarget, RelayCallType, RelayedReply, RelayedResponse,
};

use crate::openai_streaming_assembly::collected::{CollectedChatAssembly, logged_stream_body};

use super::aws::{AwsFlavor, AwsReply};
use super::config::{PassthroughCallConfig, foundry_plan};
use super::logging::{json, json_object};

mod collected;
mod foundry;

pub(crate) use collected::handle_collected_chunks;
use foundry::foundry_result;

// The provider hooks name the call type through the logging object, so the relay arm reads the last one
struct Recorder<'logging> {
    logging: &'logging mut dyn PassthroughLogging,
    call_type: Option<RelayCallType>,
}

impl PassthroughLogging for Recorder<'_> {
    fn set_call_type(&mut self, call_type: RelayCallType) {
        self.call_type = Some(call_type);
        self.logging.set_call_type(call_type);
    }
}

// The provider hook a caller asks for, and the reply input it reads
#[derive(Clone, Copy)]
enum Ask<'data> {
    Full(&'data RelayedResponse<'data>, &'data Object),
    Chunks(&'data [String]),
}

// Ask one provider config for the reply it logs, and the call type its hook named
fn hook<C>(
    config: &C,
    ask: Ask<'_>,
    target: &PassthroughTarget<'_>,
    logging_obj: &mut dyn PassthroughLogging,
) -> Option<(C::Logged, Option<RelayCallType>)>
where
    C: BasePassthroughConfig,
{
    let mut recorder = Recorder {
        logging: logging_obj,
        call_type: None,
    };
    let logged = match ask {
        Ask::Full(response, request_data) => {
            config.logging_non_streaming_response(target, response, request_data, &mut recorder)?
        }
        Ask::Chunks(all_chunks) => {
            config.handle_collected_chunks(all_chunks, &mut recorder, target)?
        }
    };
    Some((logged, recorder.call_type))
}

// The collected assembly over the call's counter, shared by the Azure and Azure AI logging configs.
fn collected_assembly(config: &PassthroughCallConfig) -> CollectedChatAssembly {
    CollectedChatAssembly {
        counter: config.ports.counter.clone(),
    }
}

// The call's logging state as the Azure config reads it: model_call_details carries the body update_environment_variables recorded.
fn azure_model_call_details(config: &PassthroughCallConfig) -> Object {
    let body = JsonValue::Object((*config.request_data).clone());
    let mut details = Object::new();
    details.insert("request_data".to_owned(), body);
    details
}

// The Azure logging config: an Azure chat reply goes through the OpenAI projection and its stream through the collected assembly.
fn azure_logging_config(
    config: &PassthroughCallConfig,
) -> AzurePassthroughConfig<OpenAiChatReplyProjection, CollectedChatAssembly> {
    AzurePassthroughConfig {
        api_base_env: None,
        api_key_env: None,
        model_call_details: Some(azure_model_call_details(config)),
        chat_reply: OpenAiChatReplyProjection,
        chat_stream: collected_assembly(config),
    }
}

// The Azure AI plan the azure_ai tag logs through.
fn foundry_logging_plan(
    config: &PassthroughCallConfig,
) -> FoundryPassthroughPlan<OpenAiChatReplyProjection, CollectedChatAssembly> {
    let mut plan = foundry_plan(
        Object::new(),
        OpenAiChatReplyProjection,
        collected_assembly(config),
    );
    plan.azure.model_call_details = Some(azure_model_call_details(config));
    plan
}

// The reply a Bedrock or Bedrock Mantle call logs: the ported hook reads the flavor, the target and the response with its headers.
const fn aws_reply<'reply>(
    flavor: AwsFlavor,
    target: &'reply PassthroughTarget<'reply>,
    reply: RelayedReply<'reply>,
    request_data: &'reply Object,
) -> AwsReply<'reply> {
    AwsReply {
        flavor,
        target,
        response: reply.response,
        headers: reply.headers,
        request_data,
    }
}

// base_llm_passthrough_config.logging_non_streaming_response for the tag the call picked
pub(crate) fn logging_non_streaming_response(
    config: &PassthroughCallConfig,
    target: &PassthroughTarget<'_>,
    reply: RelayedReply<'_>,
    request_data: &Object,
    logging_obj: &mut dyn PassthroughLogging,
) -> Option<SuccessResult> {
    let response = reply.response;
    let ask = Ask::Full(response, request_data);
    match config.tag {
        PassthroughConfigTag::Azure => {
            let azure = azure_logging_config(config);
            let (logged, named) = hook(&azure, ask, target, logging_obj)?;
            azure_result(logged, named)
        }
        PassthroughConfigTag::AzureAI => {
            let plan = foundry_logging_plan(config);
            let (logged, named) = hook(&plan, ask, target, logging_obj)?;
            foundry_result(logged, named)
        }
        PassthroughConfigTag::GigaChat => {
            let gigachat = GigachatPassthroughConfig::default();
            let (logged, _) = hook(&gigachat, ask, target, logging_obj)?;
            gigachat_result(logged)
        }
        PassthroughConfigTag::NvidiaNim => {
            let nvidia = NvidiaNimPassthroughConfig::default();
            let (logged, _) = hook(&nvidia, ask, target, logging_obj)?;
            let standard = logged.into_standard_response()?;
            Some(SuccessResult::from(PassThroughResponse::Standard(standard)))
        }
        // LiteLLM's VLLM and Watsonx configs define neither hook
        PassthroughConfigTag::VLLM | PassthroughConfigTag::Watsonx => None,
        // the Bedrock configs answer through the AWS port's reply transform, a ModelResponse the call logs as a chat reply
        PassthroughConfigTag::Bedrock => {
            let aws = aws_reply(AwsFlavor::Bedrock, target, reply, request_data);
            config.bedrock_logged(aws, logging_obj)
        }
        PassthroughConfigTag::BedrockMantle => {
            let aws = aws_reply(AwsFlavor::Mantle, target, reply, request_data);
            config.bedrock_logged(aws, logging_obj)
        }
    }
}
impl PassthroughCallConfig {
    // The AWS port's reply transform answers the ModelResponse a Bedrock or Bedrock Mantle call logs
    fn bedrock_logged(
        &self,
        reply: AwsReply<'_>,
        logging_obj: &mut dyn PassthroughLogging,
    ) -> Option<SuccessResult> {
        self.ports
            .aws
            .logged_reply(reply, logging_obj)
            .map(SuccessResult::Chat)
    }
}

fn azure_result(
    logged: AzureRelayedLog,
    call_type: Option<RelayCallType>,
) -> Option<SuccessResult> {
    match logged {
        AzureRelayedLog::Chat(body) => Some(SuccessResult::Chat(Json::Object(json_object(&body)))),
        AzureRelayedLog::Relay(body) => Some(relay_result(&body, call_type)),
        AzureRelayedLog::Terminal(event) => serde_json::to_value(&event)
            .ok()
            .map(|value| json(&value))
            .map(SuccessResult::Other),
    }
}

fn gigachat_result(logged: GigachatPassthroughLogged) -> Option<SuccessResult> {
    match logged {
        GigachatPassthroughLogged::Chat(response) => serde_json::to_value(&response)
            .ok()
            .map(|value| json(&value))
            .map(SuccessResult::Chat),
        GigachatPassthroughLogged::Embedding(response) => serde_json::to_value(&response)
            .ok()
            .map(|value| json(&value))
            .map(SuccessResult::Embeddings),
        GigachatPassthroughLogged::Streamed(response) => {
            let body = logged_stream_body(&response)?;
            Some(SuccessResult::Chat(Json::Object(json_object(&body))))
        }
    }
}

fn relay_result(body: &Object, call_type: Option<RelayCallType>) -> SuccessResult {
    let response = Json::Object(json_object(body));
    if call_type == Some(RelayCallType::Aembedding) {
        SuccessResult::Embeddings(response)
    } else {
        SuccessResult::Other(response)
    }
}
