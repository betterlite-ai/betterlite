use std::sync::{Arc, Weak};

use async_trait::async_trait;
use betterlite_core::api::batch_provider_list::BatchProviderListInput;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_sdk::call_wrapper::error::field_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_server_management::health_probe_modes::calls::{
    AudioTranscriptionCall, EvaluationCall, HealthProbeReply, ProbeCall,
};
use betterlite_server_management::health_probe_modes::error::HealthProbeError;
use betterlite_server_ops::health_native_backend::seams::{
    BatchProbeCall, EvaluationProbeCall, RerankProbeCall, ResponsesProbeCall, SpeechProbeCall,
    TranscriptionProbeCall, VideoGenerationProbeCall,
};
use secrecy::{ExposeSecret as _, SecretString};

use super::{Unavailable, json_reply, reply, status_failure, unclassified};
use crate::api::batch_list_route::{list_provider, transport::failure_status};
use crate::app::inference::router_calls::{RouterCalls, router_calls};
use crate::state::ServerState;

mod tests;

pub(super) struct SdkProbes(pub(super) Weak<ServerState>);

impl SdkProbes {
    pub(super) fn server(&self) -> Result<Arc<ServerState>, HealthProbeError> {
        self.0
            .upgrade()
            .ok_or_else(|| unclassified(Unavailable("SDK")))
    }
}

fn arguments(name: &str, call: ProbeCall) -> GenericRequest {
    let mut args = call.parameters;
    set_key(&mut args, call.api_key.as_ref());
    GenericRequest {
        call_type: name.to_owned(),
        args,
        logging: call.logging.as_ref().and_then(|log| {
            Some(LoggingHandle {
                state: log.logging_state()?,
                correlation: Arc::default(),
                deferred: Arc::default(),
            })
        }),
        caller: None,
    }
}

fn set_key(args: &mut JsonObject, supplied: Option<&SecretString>) {
    if let Some(key) = supplied {
        args.insert(
            "api_key".to_owned(),
            Json::Text(key.expose_secret().to_owned()),
        );
    }
}

async fn run(
    calls: &RouterCalls,
    request: GenericRequest,
) -> Result<HealthProbeReply, HealthProbeError> {
    let executor = calls
        .call_types
        .executors
        .executor(&request.call_type)
        .map_err(generic_error)?;
    let result = executor.call(request).await.map_err(generic_error)?;
    let response = match result {
        GenericOutcome::Json(body) => json_reply(&body),
        GenericOutcome::Http(outcome) => HealthProbeReply {
            hidden_headers: outcome.headers.into_iter().collect(),
        },
        GenericOutcome::Stream(mut stream) => {
            let hidden = Json::Object(stream.hidden_params());
            stream.close().await;
            reply(Some(&hidden))
        }
        GenericOutcome::Bytes(_) => HealthProbeReply::default(),
    };
    Ok(response)
}

fn generic_error(source: GenericError) -> HealthProbeError {
    HealthProbeError::Backend {
        class: source.class(),
        message: source.to_string(),
        source: Box::new(source),
    }
}

macro_rules! sdk_probe {
    ($port:ident, $method:ident, $name:literal) => {
        #[async_trait]
        impl $port for SdkProbes {
            async fn $method(&self, call: ProbeCall) -> Result<HealthProbeReply, HealthProbeError> {
                let calls = router_calls(&self.server()?).map_err(unclassified)?;
                run(&calls, arguments($name, call)).await
            }
        }
    };
}

sdk_probe!(SpeechProbeCall, speak, "aspeech");
sdk_probe!(RerankProbeCall, rerank, "arerank");
sdk_probe!(ResponsesProbeCall, create, "aresponses");
sdk_probe!(VideoGenerationProbeCall, generate, "avideo_generation");

#[async_trait]
impl TranscriptionProbeCall for SdkProbes {
    async fn transcribe(
        &self,
        call: AudioTranscriptionCall,
    ) -> Result<HealthProbeReply, HealthProbeError> {
        let calls = router_calls(&self.server()?).map_err(unclassified)?;
        let file = ProcessedAudioFile {
            file_content: call.file,
            filename: String::from("audio.wav"),
            content_type: String::from("audio/wav"),
        };
        let upload = calls
            .audio
            .handoff
            .register(Some(file), &call.parameters, call.api_key.clone())
            .map_err(generic_error)?;
        let mut request = arguments(
            "atranscription",
            ProbeCall {
                parameters: call.parameters,
                api_key: call.api_key,
                logging: call.logging,
            },
        );
        request
            .args
            .insert(String::from("file"), Json::Text(upload.id.clone()));
        run(&calls, request).await
    }
}

#[async_trait]
impl EvaluationProbeCall for SdkProbes {
    async fn evaluate(&self, call: EvaluationCall) -> Result<HealthProbeReply, HealthProbeError> {
        let probe = ProbeCall {
            parameters: transcode(&call.params).map_err(unclassified)?,
            api_key: call.params.api_key,
            logging: call.logging,
        };
        let calls = router_calls(&self.server()?).map_err(unclassified)?;
        run(&calls, arguments("asystemone", probe)).await
    }
}

#[async_trait]
impl BatchProbeCall for SdkProbes {
    async fn list_batches(&self, call: ProbeCall) -> Result<HealthProbeReply, HealthProbeError> {
        let request = provider_request(call)?;
        let server = self.server()?;
        Box::pin(list_provider(&server, request))
            .await
            .map_err(|error| status_failure(failure_status(&error).as_u16(), error))?;
        Ok(HealthProbeReply::default())
    }
}

fn provider_request(call: ProbeCall) -> Result<BatchProviderListInput, HealthProbeError> {
    let mut fields = call.parameters;
    let provider = fields
        .shift_remove("custom_llm_provider")
        .ok_or_else(|| unclassified(field_error("custom_llm_provider", "a batch provider")))?;
    let options = [
        "after",
        "limit",
        "api_base",
        "api_version",
        "organization",
        "timeout",
        "request_timeout",
        "max_retries",
        "vertex_project",
        "vertex_location",
        "vertex_credentials",
        "azure_ad_token",
        "tenant_id",
        "client_id",
        "client_secret",
        "azure_scope",
        "azure_username",
        "azure_password",
    ];
    fields.retain(|name, _| options.contains(&name.as_str()));
    fields.insert("provider".to_owned(), provider);
    let mut request: BatchProviderListInput = transcode(&fields).map_err(unclassified)?;
    request.alist_batches = true;
    request.api_key = call.api_key;
    Ok(request)
}
