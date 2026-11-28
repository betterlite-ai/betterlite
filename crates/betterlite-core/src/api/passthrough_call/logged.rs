use betterlite_azure::passthrough::config::AzurePassthroughConfig;
use betterlite_azure::passthrough::logging::AzureRelayedLog;
use betterlite_context::resource_config_selection::passthrough::PassthroughConfigTag;
use betterlite_foundry::passthrough::logging::FoundryRelayedLog;
use betterlite_foundry::passthrough::plan::FoundryPassthroughPlan;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::passthrough_logging_state::response::PassThroughResponse;
use betterlite_models::decisions::Json;
use betterlite_openai::gigachat_passthrough::{
    GigachatPassthroughConfig, GigachatPassthroughLogged,
};
use betterlite_openai::nvidia_nim_passthrough::NvidiaNimPassthroughConfig;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::passthrough::transformation::BasePassthroughConfig as _;
use betterlite_openai::passthrough::transformation::types::{
    PassthroughLogging, PassthroughTarget, RelayCallType, RelayedResponse,
};
use serde::Serialize;

use super::config::{PassthroughCallConfig, foundry_plan};
use super::logging::{json, json_object};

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

// base_llm_passthrough_config.logging_non_streaming_response for the tag the call picked
pub(crate) fn logging_non_streaming_response(
    config: &PassthroughCallConfig,
    target: &PassthroughTarget<'_>,
    response: &RelayedResponse<'_>,
    request_data: &Object,
    logging_obj: &mut dyn PassthroughLogging,
) -> Option<SuccessResult> {
    match config.tag {
        PassthroughConfigTag::Azure => {
            azure_full_reply(target, response, request_data, logging_obj)
        }
        PassthroughConfigTag::AzureAI => {
            foundry_full_reply(target, response, request_data, logging_obj)
        }
        PassthroughConfigTag::GigaChat => {
            gigachat_full_reply(target, response, request_data, logging_obj)
        }
        PassthroughConfigTag::NvidiaNim => {
            nvidia_full_reply(target, response, request_data, logging_obj)
        }
        // LiteLLM's VLLM and Watsonx configs define neither hook
        PassthroughConfigTag::VLLM | PassthroughConfigTag::Watsonx => None,
        // B10184 builds Bedrock's logged reply
        PassthroughConfigTag::Bedrock | PassthroughConfigTag::BedrockMantle => None,
    }
}

// Azure's logged chat reply, relay shapes and Responses terminal event
fn azure_full_reply(
    target: &PassthroughTarget<'_>,
    response: &RelayedResponse<'_>,
    request_data: &Object,
    logging_obj: &mut dyn PassthroughLogging,
) -> Option<SuccessResult> {
    let azure: AzurePassthroughConfig = AzurePassthroughConfig::default();
    let mut recorder = Recorder {
        logging: logging_obj,
        call_type: None,
    };
    let logged =
        azure.logging_non_streaming_response(target, response, request_data, &mut recorder)?;
    azure_result(logged, recorder.call_type)
}

// Azure AI: the Azure projection first, then OCR, the Foundry relay shapes and the relayed body
fn foundry_full_reply(
    target: &PassthroughTarget<'_>,
    response: &RelayedResponse<'_>,
    request_data: &Object,
    logging_obj: &mut dyn PassthroughLogging,
) -> Option<SuccessResult> {
    let plan: FoundryPassthroughPlan = foundry_plan(Object::new());
    let mut recorder = Recorder {
        logging: logging_obj,
        call_type: None,
    };
    let logged =
        plan.logging_non_streaming_response(target, response, request_data, &mut recorder)?;
    foundry_result(logged, recorder.call_type)
}

// GigaChat's chat and embedding replies; its chunks need the stream_chunk_builder B10186 ports
fn gigachat_full_reply(
    target: &PassthroughTarget<'_>,
    response: &RelayedResponse<'_>,
    request_data: &Object,
    logging_obj: &mut dyn PassthroughLogging,
) -> Option<SuccessResult> {
    let gigachat: GigachatPassthroughConfig = GigachatPassthroughConfig::default();
    let logged =
        gigachat.logging_non_streaming_response(target, response, request_data, logging_obj)?;
    gigachat_result(logged)
}

// NVIDIA NIM logs every full reply as a StandardPassThroughResponseObject
fn nvidia_full_reply(
    target: &PassthroughTarget<'_>,
    response: &RelayedResponse<'_>,
    request_data: &Object,
    logging_obj: &mut dyn PassthroughLogging,
) -> Option<SuccessResult> {
    let nvidia: NvidiaNimPassthroughConfig = NvidiaNimPassthroughConfig::default();
    let logged =
        nvidia.logging_non_streaming_response(target, response, request_data, logging_obj)?;
    let standard = logged.into_standard_response()?;
    Some(SuccessResult::from(PassThroughResponse::Standard(standard)))
}

// base_llm_passthrough_config.handle_collected_chunks for the tag the call picked
pub(crate) fn handle_collected_chunks(
    config: &PassthroughCallConfig,
    all_chunks: &[String],
    logging_obj: &mut dyn PassthroughLogging,
    target: &PassthroughTarget<'_>,
) -> Option<SuccessResult> {
    match config.tag {
        PassthroughConfigTag::Azure => {
            let azure: AzurePassthroughConfig = AzurePassthroughConfig::default();
            let mut recorder = Recorder {
                logging: logging_obj,
                call_type: None,
            };
            let logged = azure.handle_collected_chunks(all_chunks, &mut recorder, target)?;
            azure_result(logged, recorder.call_type)
        }
        PassthroughConfigTag::AzureAI => {
            let plan: FoundryPassthroughPlan = foundry_plan(Object::new());
            let mut recorder = Recorder {
                logging: logging_obj,
                call_type: None,
            };
            let logged = plan.handle_collected_chunks(all_chunks, &mut recorder, target)?;
            foundry_result(logged, recorder.call_type)
        }
        PassthroughConfigTag::GigaChat => {
            let gigachat: GigachatPassthroughConfig = GigachatPassthroughConfig::default();
            let logged = gigachat.handle_collected_chunks(all_chunks, logging_obj, target)?;
            gigachat_result(logged)
        }
        // NVIDIA NIM and LiteLLM's VLLM and Watsonx configs collect no stream response
        PassthroughConfigTag::NvidiaNim
        | PassthroughConfigTag::VLLM
        | PassthroughConfigTag::Watsonx => None,
        // B10184 builds Bedrock's event stream collector
        PassthroughConfigTag::Bedrock | PassthroughConfigTag::BedrockMantle => None,
    }
}

fn azure_result(
    logged: AzureRelayedLog,
    call_type: Option<RelayCallType>,
) -> Option<SuccessResult> {
    match logged {
        AzureRelayedLog::Chat(body) => Some(SuccessResult::Chat(Json::Object(json_object(&body)))),
        AzureRelayedLog::Relay(body) => Some(relay_result(body, call_type)),
        AzureRelayedLog::Terminal(event) => typed_json(&event).map(SuccessResult::Other),
    }
}

fn foundry_result(
    logged: FoundryRelayedLog,
    call_type: Option<RelayCallType>,
) -> Option<SuccessResult> {
    match logged {
        FoundryRelayedLog::Azure(azure) => azure_result(azure, call_type),
        FoundryRelayedLog::Ocr(response) => typed_json(&response).map(SuccessResult::Other),
        FoundryRelayedLog::Relay(body) => Some(relay_result(body, call_type)),
        FoundryRelayedLog::Standard(object) => {
            Some(SuccessResult::from(PassThroughResponse::Standard(object)))
        }
    }
}

fn gigachat_result(logged: GigachatPassthroughLogged) -> Option<SuccessResult> {
    match logged {
        GigachatPassthroughLogged::Chat(response) => typed_json(&response).map(SuccessResult::Chat),
        GigachatPassthroughLogged::Embedding(response) => {
            typed_json(&response).map(SuccessResult::Embeddings)
        }
        // LiteLLM assembles these with stream_chunk_builder, which B10186 ports
        GigachatPassthroughLogged::Chunks(_) => None,
    }
}

// logged_relay_shape's call type is what makes an embeddings body an EmbeddingResponse
fn relay_result(body: Object, call_type: Option<RelayCallType>) -> SuccessResult {
    let response = Json::Object(json_object(&body));
    if call_type == Some(RelayCallType::Aembedding) {
        SuccessResult::Embeddings(response)
    } else {
        SuccessResult::Other(response)
    }
}

// A typed provider reply becomes the JSON object LiteLLM's dict holds
fn typed_json<T: Serialize>(value: &T) -> Option<Json> {
    serde_json::to_value(value).ok().map(|logged| json(&logged))
}
