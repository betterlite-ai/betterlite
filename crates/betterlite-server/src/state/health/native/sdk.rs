use std::sync::{Arc, Weak};

use async_trait::async_trait;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_server_management::health_probe_modes::calls::{
    AudioTranscriptionCall, EvaluationCall, HealthProbeReply, ProbeCall,
};
use betterlite_server_management::health_probe_modes::error::HealthProbeError;
use betterlite_server_ops::health_native_backend::seams::{
    EvaluationProbeCall, RerankProbeCall, ResponsesProbeCall, SpeechProbeCall,
    TranscriptionProbeCall, VideoGenerationProbeCall,
};
use secrecy::ExposeSecret as _;

use super::{Unavailable, json_reply, reply, unclassified};
use crate::app::inference::router_calls::{RouterCalls, router_calls};
use crate::state::ServerState;

pub(super) struct SdkProbes(pub(super) Weak<ServerState>);

impl SdkProbes {
    fn calls(&self) -> Result<RouterCalls, HealthProbeError> {
        let state = self
            .0
            .upgrade()
            .ok_or_else(|| unclassified(Unavailable("SDK")))?;
        router_calls(&state).map_err(unclassified)
    }

    async fn probe(
        &self,
        name: &str,
        call: ProbeCall,
    ) -> Result<HealthProbeReply, HealthProbeError> {
        let request = arguments(name, call);
        let calls = self.calls()?;
        run(&calls, request).await
    }
}

fn arguments(name: &str, call: ProbeCall) -> GenericRequest {
    let mut args = call.parameters;
    if let Some(key) = call.api_key {
        args.insert(
            String::from("api_key"),
            Json::Text(key.expose_secret().to_owned()),
        );
    }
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

#[async_trait]
impl SpeechProbeCall for SdkProbes {
    async fn speak(&self, call: ProbeCall) -> Result<HealthProbeReply, HealthProbeError> {
        self.probe("aspeech", call).await
    }
}

#[async_trait]
impl TranscriptionProbeCall for SdkProbes {
    async fn transcribe(
        &self,
        call: AudioTranscriptionCall,
    ) -> Result<HealthProbeReply, HealthProbeError> {
        let calls = self.calls()?;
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
impl RerankProbeCall for SdkProbes {
    async fn rerank(&self, call: ProbeCall) -> Result<HealthProbeReply, HealthProbeError> {
        self.probe("arerank", call).await
    }
}

#[async_trait]
impl ResponsesProbeCall for SdkProbes {
    async fn create(&self, call: ProbeCall) -> Result<HealthProbeReply, HealthProbeError> {
        self.probe("aresponses", call).await
    }
}

#[async_trait]
impl VideoGenerationProbeCall for SdkProbes {
    async fn generate(&self, call: ProbeCall) -> Result<HealthProbeReply, HealthProbeError> {
        self.probe("avideo_generation", call).await
    }
}

#[async_trait]
impl EvaluationProbeCall for SdkProbes {
    async fn evaluate(&self, call: EvaluationCall) -> Result<HealthProbeReply, HealthProbeError> {
        let parameters = transcode(&call.params).map_err(unclassified)?;
        self.probe(
            "asystemone",
            ProbeCall {
                parameters,
                api_key: call.params.api_key,
                logging: call.logging,
            },
        )
        .await
    }
}
