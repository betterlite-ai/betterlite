use crate::api::batch_list_route::{BatchListRouteState, list};
use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::Request;
use axum::response::Response;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_error::parse::extract_facts;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_wrapper::error::field_error;
use betterlite_server_management::health_probe_modes::calls::{HealthProbeReply, ProbeCall};
use betterlite_server_ops::health_native_backend::seams::BatchProbeCall;
use std::sync::{Arc, Weak};
use url::form_urlencoded::Serializer;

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
    BatchProbeCall, EvaluationProbeCall, RerankProbeCall, ResponsesProbeCall, SpeechProbeCall,
    TranscriptionProbeCall, VideoGenerationProbeCall,
};
use secrecy::ExposeSecret as _;

use super::{Unavailable, json_reply, reply, status_failure, unclassified};
use crate::app::inference::router_calls::{RouterCalls, router_calls};
use crate::state::ServerState;

mod tests;

pub(super) struct SdkProbes(pub(super) Weak<ServerState>);

impl SdkProbes {
    fn server(&self) -> Result<Arc<ServerState>, HealthProbeError> {
        self.0
            .upgrade()
            .ok_or_else(|| unclassified(Unavailable("SDK")))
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
        let parameters = transcode(&call.params).map_err(unclassified)?;
        let request = arguments(
            "asystemone",
            ProbeCall {
                parameters,
                api_key: call.params.api_key,
                logging: call.logging,
            },
        );
        let calls = router_calls(&self.server()?).map_err(unclassified)?;
        run(&calls, request).await
    }
}

#[async_trait]
impl BatchProbeCall for SdkProbes {
    async fn list_batches(&self, call: ProbeCall) -> Result<HealthProbeReply, HealthProbeError> {
        let server = self.server()?;
        let request = provider_request(call)?;
        // A request without an AuthContext bypasses the managed page and team credentials.
        let response = Box::pin(list(
            State(Arc::new(BatchListRouteState::new(&server))),
            request,
        ))
        .await;
        if response.status().is_success() {
            Ok(HealthProbeReply::default())
        } else {
            Err(provider_failure(response).await)
        }
    }
}

fn provider_request(mut call: ProbeCall) -> Result<Request<Body>, HealthProbeError> {
    let fields = &mut call.parameters;
    let provider = text(fields, "custom_llm_provider")
        .ok_or_else(|| unclassified(field_error("custom_llm_provider", "a batch provider")))?;
    let mut query = Serializer::new(String::new());
    query.append_pair("provider", provider);
    if let Some(after) = text(fields, "after") {
        query.append_pair("after", after);
    }
    if let Some(Json::Number(limit)) = fields.get("limit") {
        query.append_pair("limit", &limit.to_string());
    }
    let uri = format!("/v1/batches?{}", query.finish());
    let forwarded = [
        "api_base",
        "organization",
        "vertex_project",
        "vertex_location",
        "vertex_credentials",
    ];
    fields.retain(|name, _| forwarded.contains(&name.as_str()));
    if let Some(key) = call.api_key {
        fields.insert(
            "api_key".to_owned(),
            Json::Text(key.expose_secret().to_owned()),
        );
    }
    let body = serde_json::to_vec(fields).map_err(unclassified)?;
    Request::get(uri)
        .body(Body::from(body))
        .map_err(unclassified)
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct BatchFailure(String);

async fn provider_failure(response: Response) -> HealthProbeError {
    let status = response.status();
    let body = to_bytes(response.into_body(), ApiLimits::default().max_json_bytes).await;
    let facts = extract_facts(body.as_deref().unwrap_or_default(), Some(status.as_u16()));
    let message = facts
        .message
        .unwrap_or_else(|| format!("batch listing failed ({status})"));
    status_failure(status.as_u16(), BatchFailure(message))
}
